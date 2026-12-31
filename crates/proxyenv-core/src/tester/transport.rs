//! Wire protocols (HTTP CONNECT, SOCKS5 RFC1928/1929, TLS, minimal HTTPS GET) with shared deadline + cancel.

use std::io::{self, ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use base64::Engine as _;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore};
use url::{Host, Url};

use super::{
    is_valid_http_status_line, parse_http_status_line, proxy_endpoint, DeadlineCtx, TestError,
    ProxyTestChannel, ProxyTestFailureKind, ProxyTestTarget, TLS_MESSAGE,
};
use crate::config::ProxyConfig;

use ProxyTestFailureKind as K;

const MAX_HEADER_BYTES: usize = 16384;
const CONNECT_FAILED_TUNNEL: &str = "连接失败（HTTP 代理隧道建立失败）";
const HTTP_AUTH_407: &str = "认证失败（代理返回 407，请检查用户名或密码）";
const SOCKS_IO_INTERRUPTED: &str = "协议异常（SOCKS 握手或隧道建立中断）";
const HTTP_INVALID_TARGET_RESPONSE: &str = "目标响应无效或连接提前中断";
const SOCKS_TARGET_READ_INTERRUPTED: &str = "目标异常（读取目标响应中断）";

enum ConnectFailure {
    Aborted(TestError),
    Dns,
    Io,
}

enum StageFailure {
    Test(TestError),
    Io(io::Error),
}

impl From<io::Error> for StageFailure {
    fn from(e: io::Error) -> Self { StageFailure::Io(e) }
}

impl From<TestError> for StageFailure {
    fn from(e: TestError) -> Self { StageFailure::Test(e) }
}

fn stage_fail(kind: K, msg: &str) -> StageFailure {
    StageFailure::Test(TestError::new(kind, msg))
}

pub(super) fn run_http(
    draft: &ProxyConfig,
    safe_proxy_host: &str,
    target: &ProxyTestTarget,
    ctx: &DeadlineCtx<'_>,
) -> Result<(), TestError> {
    let proxy_port: u16 = draft.http_address.port.parse().unwrap_or(0);
    let mut stream = connect_proxy(safe_proxy_host, proxy_port, ctx).map_err(|cf| match cf {
        ConnectFailure::Aborted(e) => e,
        ConnectFailure::Dns => TestError::new(K::ConnectFailed, "连接失败（代理地址 DNS 解析失败）"),
        ConnectFailure::Io => TestError::new(K::ConnectFailed, "连接失败（无法经 HTTP 代理连接目标）"),
    })?;

    // CONNECT host:port HTTP/1.1 + Host header (+ Basic Proxy-Authorization when draft.auth).
    let authority = format!("{}:{}", host_for_authority(&target.target_url), target_port(&target.target_url));
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if draft.auth {
        let token = base64::engine::general_purpose::STANDARD
            .encode(format!("{}:{}", draft.username, draft.password).as_bytes());
        req.push_str(&format!("Proxy-Authorization: Basic {token}\r\n"));
    }
    req.push_str("\r\n");

    write_all(&mut stream, req.as_bytes(), ctx).map_err(|e| {
        ctx.stage_io_error(&e, K::ConnectFailed, CONNECT_FAILED_TUNNEL)
    })?;

    let (hdrs, complete) = read_tcp_headers(&mut stream, ctx).map_err(|e| {
        ctx.stage_io_error(&e, K::ConnectFailed, CONNECT_FAILED_TUNNEL)
    })?;
    if !complete {
        return Err(TestError::new(K::ConnectFailed, CONNECT_FAILED_TUNNEL));
    }
    let Some(code) = parse_http_status_line(&hdrs) else {
        return Err(TestError::new(K::ConnectFailed, CONNECT_FAILED_TUNNEL));
    };
    if code != 200 {
        if code == 407 {
            return Err(TestError::new(K::AuthFailed, HTTP_AUTH_407));
        }
        return Err(TestError::formatted(K::ConnectFailed,
            format!("连接失败（HTTP 代理拒绝建立隧道，状态码 {code}）")));
    }

    let mut conn = tls_handshake(&mut stream, target, ctx)?;
    tls_write_all(&mut conn, &mut stream, https_get_request(&target.target_url).as_bytes(), ctx,
        K::TargetFailed, HTTP_INVALID_TARGET_RESPONSE)?;
    let (hdrs, complete) = tls_read_headers(&mut conn, &mut stream, ctx, K::TargetFailed, HTTP_INVALID_TARGET_RESPONSE)?;
    if !complete {
        return Err(TestError::new(K::TargetFailed, HTTP_INVALID_TARGET_RESPONSE));
    }
    let Some(code) = parse_http_status_line(&hdrs) else {
        return Err(TestError::new(K::TargetFailed, HTTP_INVALID_TARGET_RESPONSE));
    };
    check_expected_code(code, target.expected_status)
}

pub(super) fn run_socks(
    draft: &ProxyConfig,
    safe_proxy_host: &str,
    target: &ProxyTestTarget,
    ctx: &DeadlineCtx<'_>,
) -> Result<(), TestError> {
    let proxy_port: u16 = proxy_endpoint(draft, ProxyTestChannel::Socks).port.parse().unwrap_or(0);
    let mut stream = connect_proxy(safe_proxy_host, proxy_port, ctx).map_err(|cf| match cf {
        ConnectFailure::Aborted(e) => e,
        ConnectFailure::Dns | ConnectFailure::Io => {
            TestError::new(K::ConnectFailed, "连接失败（无法连接 SOCKS 代理服务器）")
        }
    })?;

    let hs = (|| -> Result<(), StageFailure> {
        socks_handshake(&mut stream, draft, ctx)?;
        socks_connect(&mut stream, target, draft.scheme_normalized(), ctx)?;
        Ok(())
    })();
    if let Err(sf) = hs {
        return Err(match sf {
            StageFailure::Test(e) => e,
            StageFailure::Io(io_e) => ctx.stage_io_error(&io_e, K::ProtocolFailed, SOCKS_IO_INTERRUPTED),
        });
    }

    let mut conn = tls_handshake(&mut stream, target, ctx)?;
    tls_write_all(&mut conn, &mut stream, https_get_request(&target.target_url).as_bytes(), ctx,
        K::TargetFailed, SOCKS_TARGET_READ_INTERRUPTED)?;
    let (hdrs, complete) = tls_read_headers(&mut conn, &mut stream, ctx, K::TargetFailed, SOCKS_TARGET_READ_INTERRUPTED)?;
    eval_socks_http_response(&hdrs, complete, target.expected_status)
}

fn eval_socks_http_response(hdrs: &[u8], complete: bool, expected: u16) -> Result<(), TestError> {
    if !complete {
        return Err(TestError::new(K::ProtocolFailed, "协议异常（目标 HTTP 标头不完整，缺少结束空行）"));
    }
    // Strict HTTP/1.x status line syntax (mirrors C# SOCKS raw parser).
    let line_end = hdrs.windows(2).position(|w| w == b"\r\n").unwrap_or(hdrs.len());
    if !is_valid_http_status_line(&hdrs[..line_end]) {
        return Err(TestError::new(K::ProtocolFailed, "协议异常（目标 HTTP/1.x 状态行不合法）"));
    }
    let Some(code) = parse_http_status_line(hdrs) else {
        return Err(TestError::new(K::ProtocolFailed, "协议异常（目标 HTTP/1.x 状态行不合法）"));
    };
    check_expected_code(code, expected)
}

fn socks_handshake(stream: &mut TcpStream, draft: &ProxyConfig, ctx: &DeadlineCtx<'_>) -> Result<(), StageFailure> {
    // Offer exactly the mode matching draft intent so auth expectations are unambiguous.
    let method: u8 = if draft.auth { 0x02 } else { 0x00 };
    write_all(stream, &[0x05, 0x01, method], ctx)?;

    let mut gr = [0u8; 2];
    read_exact(stream, &mut gr, ctx)?;
    if gr[0] != 0x05 {
        return Err(stage_fail(K::ProtocolFailed, "协议异常（SOCKS 版本响应无效）"));
    }
    if gr[1] == 0xFF {
        let msg = if draft.auth {
            "认证失败（SOCKS 代理不接受用户名密码认证方式）"
        } else {
            "认证失败（SOCKS 代理要求认证但未启用认证）"
        };
        return Err(stage_fail(K::AuthFailed, msg));
    }
    if gr[1] != method {
        let msg = if draft.auth {
            "认证失败（SOCKS 代理未按协商使用用户名密码认证）"
        } else {
            "认证失败（SOCKS 代理返回了未提供的认证方法，已拒绝发送凭据）"
        };
        return Err(stage_fail(K::AuthFailed, msg));
    }

    if method == 0x02 {
        let u = draft.username.as_bytes();
        let p = draft.password.as_bytes();
        let mut packet = Vec::with_capacity(3 + u.len() + p.len());
        packet.push(0x01);
        packet.push(u.len() as u8);
        packet.extend_from_slice(u);
        packet.push(p.len() as u8);
        packet.extend_from_slice(p);
        write_all(stream, &packet, ctx)?;

        let mut ar = [0u8; 2];
        read_exact(stream, &mut ar, ctx)?;
        if ar[0] != 0x01 {
            return Err(stage_fail(K::ProtocolFailed, "协议异常（SOCKS 用户名密码认证回复版本无效）"));
        }
        if ar[1] != 0x00 {
            return Err(stage_fail(K::AuthFailed, "认证失败（SOCKS 代理拒绝了用户名或密码）"));
        }
    }
    Ok(())
}

fn socks_connect(stream: &mut TcpStream, target: &ProxyTestTarget, scheme: &str, ctx: &DeadlineCtx<'_>) -> Result<(), StageFailure> {
    let tport = target_port(&target.target_url);
    let mut addr_part: Vec<u8> = Vec::new();

    if scheme.eq_ignore_ascii_case("socks5") {
        // Local resolution: send IP ATYP to proxy; domain is still used for TLS SNI.
        match target.target_url.host() {
            Some(Host::Ipv4(v4)) => {
                addr_part.push(0x01);
                addr_part.extend_from_slice(&v4.octets());
            }
            Some(Host::Ipv6(v6)) => {
                addr_part.push(0x04);
                addr_part.extend_from_slice(&v6.octets());
            }
            Some(Host::Domain(d)) => {
                let ip = resolve_local_ip(d, tport, ctx)?;
                match ip {
                    IpAddr::V4(v4) => {
                        addr_part.push(0x01);
                        addr_part.extend_from_slice(&v4.octets());
                    }
                    IpAddr::V6(v6) => {
                        addr_part.push(0x04);
                        addr_part.extend_from_slice(&v6.octets());
                    }
                }
            }
            None => return Err(stage_fail(K::ConnectFailed, "连接失败（本地解析目标地址失败）")),
        }
    } else {
        // socks5h: domain ATYP 0x03 unless target host is an IP literal.
        match target.target_url.host() {
            Some(Host::Ipv4(v4)) => {
                addr_part.push(0x01);
                addr_part.extend_from_slice(&v4.octets());
            }
            Some(Host::Ipv6(v6)) => {
                addr_part.push(0x04);
                addr_part.extend_from_slice(&v6.octets());
            }
            Some(Host::Domain(d)) => {
                let bytes = d.as_bytes();
                if bytes.is_empty() || bytes.len() > 253 {
                    return Err(stage_fail(K::InvalidConfig, "配置无效（目标域名长度不适用于 SOCKS5h）"));
                }
                addr_part.push(0x03);
                addr_part.push(bytes.len() as u8);
                addr_part.extend_from_slice(bytes);
            }
            None => return Err(stage_fail(K::InvalidConfig, "配置无效（目标域名长度不适用于 SOCKS5h）")),
        }
    }

    let mut req = vec![0x05, 0x01, 0x00];
    req.extend_from_slice(&addr_part);
    req.extend_from_slice(&tport.to_be_bytes());
    write_all(stream, &req, ctx)?;

    let mut head = [0u8; 4];
    read_exact(stream, &mut head, ctx)?;
    if head[0] != 0x05 {
        return Err(stage_fail(K::ProtocolFailed, "协议异常（SOCKS 连接响应版本无效）"));
    }

    match head[3] {
        0x01 => {
            let mut b = [0u8; 4];
            read_exact(stream, &mut b, ctx)?;
        }
        0x04 => {
            let mut b = [0u8; 16];
            read_exact(stream, &mut b, ctx)?;
        }
        0x03 => {
            let mut len_b = [0u8; 1];
            read_exact(stream, &mut len_b, ctx)?;
            let mut dom = vec![0u8; len_b[0] as usize];
            read_exact(stream, &mut dom, ctx)?;
        }
        _ => return Err(stage_fail(K::ProtocolFailed, "协议异常（SOCKS 响应地址类型无效）")),
    }
    let mut port_b = [0u8; 2];
    read_exact(stream, &mut port_b, ctx)?; // BND.PORT

    let rep = head[1];
    if rep == 0x00 {
        return Ok(());
    }
    if rep == 0x07 || rep == 0x08 {
        return Err(stage_fail(K::ProtocolFailed, "协议异常（SOCKS 代理不支持该命令或地址类型）"));
    }
    if rep == 0x02 {
        return Err(stage_fail(K::ConnectFailed, "连接失败（SOCKS 代理规则禁止访问目标）"));
    }
    Err(stage_fail(K::ConnectFailed, "连接失败（SOCKS 代理无法连接目标）"))
}

fn resolve_local_ip(host: &str, port: u16, ctx: &DeadlineCtx<'_>) -> Result<IpAddr, StageFailure> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(ip);
    }
    if let Some(ab) = ctx.check_abort() {
        return Err(StageFailure::Test(ab));
    }
    let resolved: Vec<IpAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|_| stage_fail(K::ConnectFailed, "连接失败（本地解析目标地址失败）"))?
        .map(|sa: SocketAddr| sa.ip())
        .collect();
    if let Some(ip4) = resolved.iter().find(|ip| ip.is_ipv4()) {
        return Ok(*ip4);
    }
    resolved.into_iter().next().ok_or_else(|| stage_fail(K::ConnectFailed, "连接失败（本地解析目标地址无结果）"))
}

fn check_expected_code(code: u16, expected: u16) -> Result<(), TestError> {
    if code == expected {
        return Ok(());
    }
    if code == 407 {
        return Err(TestError::new(K::AuthFailed, HTTP_AUTH_407));
    }
    if (300..400).contains(&code) {
        return Err(TestError::formatted(K::TargetFailed,
            format!("目标返回 HTTP {code} 重定向（非预期 {expected}，未跟随重定向）")));
    }
    Err(TestError::formatted(K::TargetFailed,
        format!("目标响应非预期（HTTP {code}，预期 {expected}）")))
}

fn target_port(url: &Url) -> u16 {
    url.port_or_known_default().unwrap_or(443)
}

fn host_for_authority(url: &Url) -> String {
    match url.host() {
        Some(Host::Ipv4(v4)) => v4.to_string(),
        Some(Host::Ipv6(v6)) => format!("[{v6}]"),
        Some(Host::Domain(d)) => d.to_string(),
        None => String::new(),
    }
}

fn dns_safe_host(url: &Url) -> String {
    match url.host() {
        Some(Host::Ipv4(v4)) => v4.to_string(),
        Some(Host::Ipv6(v6)) => v6.to_string(),
        Some(Host::Domain(d)) => d.to_string(),
        None => String::new(),
    }
}

fn https_get_request(url: &Url) -> String {
    let host = host_for_authority(url);
    let authority = match url.port() {
        Some(p) => format!("{host}:{p}"),
        None => host,
    };
    let path_and_query = match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_string(),
    };
    format!("GET {path_and_query} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n")
}

fn connect_proxy(proxy_host: &str, port: u16, ctx: &DeadlineCtx<'_>) -> Result<TcpStream, ConnectFailure> {
    let host = proxy_host.trim_matches(['[', ']']);
    if let Some(ab) = ctx.check_abort() {
        return Err(ConnectFailure::Aborted(ab));
    }
    let addrs: Vec<SocketAddr> = match host.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => match (host, port).to_socket_addrs() {
            Ok(it) => it.collect(),
            Err(_) => return Err(ConnectFailure::Dns),
        },
    };
    if addrs.is_empty() {
        return Err(ConnectFailure::Dns);
    }

    for addr in &addrs {
        if let Some(ab) = ctx.check_abort() {
            return Err(ConnectFailure::Aborted(ab));
        }
        // Persistent blocking connect on a worker thread: a single TCP SYN sequence survives delayed RST
        // (slicing connect_timeout would restart SYN state each slice and never see delayed refusals).
        // Caller polls every 15ms for prompt cancel/deadline; on drop the worker's result channel closes
        // and the worker drops any late TcpStream immediately.
        let (tx, rx) = std::sync::mpsc::channel::<io::Result<TcpStream>>();
        let target_addr = *addr;
        let spawned = thread::Builder::new().spawn(move || {
            let res = TcpStream::connect(target_addr);
            let _ = tx.send(res);
        });
        if spawned.is_err() {
            return Err(ConnectFailure::Io);
        }
        loop {
            if let Some(ab) = ctx.check_abort() {
                return Err(ConnectFailure::Aborted(ab));
            }
            match rx.recv_timeout(Duration::from_millis(15)) {
                Ok(Ok(s)) => {
                    let _ = s.set_nodelay(true);
                    if s.set_nonblocking(true).is_err() {
                        return Err(ConnectFailure::Io);
                    }
                    return Ok(s);
                }
                Ok(Err(_)) => break, // e.g. ConnectionRefused -> try next resolved address, else ConnectFailed
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Err(ConnectFailure::Io),
            }
        }
    }
    Err(ConnectFailure::Io)
}

fn check_io_alive(ctx: &DeadlineCtx<'_>) -> io::Result<()> {
    if ctx.cancel.is_cancelled() {
        return Err(io::Error::new(ErrorKind::Interrupted, "cancelled"));
    }
    if ctx.remaining().is_none() {
        return Err(io::Error::new(ErrorKind::TimedOut, "deadline exceeded"));
    }
    Ok(())
}

fn write_all(stream: &mut TcpStream, mut buf: &[u8], ctx: &DeadlineCtx<'_>) -> io::Result<()> {
    while !buf.is_empty() {
        check_io_alive(ctx)?;
        match stream.write(buf) {
            Ok(0) => return Err(io::Error::new(ErrorKind::WriteZero, "socket closed")),
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => {
                thread::sleep(Duration::from_millis(4));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn read_exact(stream: &mut TcpStream, mut buf: &mut [u8], ctx: &DeadlineCtx<'_>) -> io::Result<()> {
    while !buf.is_empty() {
        check_io_alive(ctx)?;
        match stream.read(buf) {
            Ok(0) => return Err(io::Error::new(ErrorKind::UnexpectedEof, "unexpected EOF")),
            Ok(n) => buf = &mut buf[n..],
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => {
                thread::sleep(Duration::from_millis(4));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn append_check_complete(buf: &mut Vec<u8>, prev_len: usize, chunk: &[u8]) -> bool {
    buf.extend_from_slice(chunk);
    let start = prev_len.saturating_sub(3);
    buf[start..].windows(4).any(|w| w == b"\r\n\r\n")
}

fn read_tcp_headers(stream: &mut TcpStream, ctx: &DeadlineCtx<'_>) -> io::Result<(Vec<u8>, bool)> {
    let mut headers: Vec<u8> = Vec::with_capacity(512);
    let mut buf = [0u8; 1024];
    while headers.len() < MAX_HEADER_BYTES {
        check_io_alive(ctx)?;
        let max_read = (MAX_HEADER_BYTES - headers.len()).min(buf.len());
        match stream.read(&mut buf[..max_read]) {
            Ok(0) => return Ok((headers, false)),
            Ok(n) => {
                let prev = headers.len();
                if append_check_complete(&mut headers, prev, &buf[..n]) {
                    return Ok((headers, true));
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => {
                thread::sleep(Duration::from_millis(4));
            }
            Err(e) => return Err(e),
        }
    }
    Ok((headers, false))
}

#[allow(deprecated)] // ring provider is explicitly required (rustls default-features = false, features ring/std/tls12)
fn build_client_config(target: &ProxyTestTarget) -> Result<Arc<ClientConfig>, TestError> {
    let mut roots = RootCertStore::empty();
    if let Some(der) = &target.test_only_root_ca_der {
        // CustomRootTrust equivalent: only the fixture CA is trusted (never OS roots + custom override).
        roots
            .add(CertificateDer::from(der.clone()))
            .map_err(|_| TestError::new(K::TlsFailed, TLS_MESSAGE))?;
    } else {
        let native = rustls_native_certs::load_native_certs();
        roots.add_parsable_certificates(native.certs);
        if roots.is_empty() {
            return Err(TestError::new(K::TlsFailed, TLS_MESSAGE));
        }
    }

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| TestError::new(K::TlsFailed, TLS_MESSAGE))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

fn tls_handshake(stream: &mut TcpStream, target: &ProxyTestTarget, ctx: &DeadlineCtx<'_>) -> Result<ClientConnection, TestError> {
    let config = build_client_config(target)?;
    let sni = dns_safe_host(&target.target_url);
    let name = ServerName::try_from(sni).map_err(|_| TestError::new(K::TlsFailed, TLS_MESSAGE))?;
    let mut conn = ClientConnection::new(config, name).map_err(|_| TestError::new(K::TlsFailed, TLS_MESSAGE))?;

    while conn.is_handshaking() {
        if let Some(ab) = ctx.check_abort() {
            return Err(ab);
        }
        match conn.complete_io(stream) {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => {
                if let Some(ab) = ctx.check_abort() {
                    return Err(ab);
                }
                thread::sleep(Duration::from_millis(3));
            }
            Err(_) => {
                if let Some(ab) = ctx.check_abort() {
                    return Err(ab);
                }
                return Err(TestError::new(K::TlsFailed, TLS_MESSAGE));
            }
        }
    }
    Ok(conn)
}

fn tls_flush(conn: &mut ClientConnection, stream: &mut TcpStream, ctx: &DeadlineCtx<'_>,
    fail_kind: K, fail_msg: &str) -> Result<(), TestError> {
    let mut tls = rustls::Stream::new(conn, stream);
    loop {
        if let Some(ab) = ctx.check_abort() {
            return Err(ab);
        }
        match tls.flush() {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => {
                thread::sleep(Duration::from_millis(4));
            }
            Err(e) => return Err(ctx.stage_io_error(&e, fail_kind, fail_msg)),
        }
    }
}

fn tls_write_all(conn: &mut ClientConnection, stream: &mut TcpStream, mut data: &[u8], ctx: &DeadlineCtx<'_>,
    fail_kind: K, fail_msg: &str) -> Result<(), TestError> {
    while !data.is_empty() {
        if let Some(ab) = ctx.check_abort() {
            return Err(ab);
        }
        let n = {
            let mut tls = rustls::Stream::new(conn, stream);
            match tls.write(data) {
                Ok(0) => {
                    return Err(ctx.stage_io_error(&io::Error::new(ErrorKind::WriteZero, "tls write zero"), fail_kind, fail_msg));
                }
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => {
                    thread::sleep(Duration::from_millis(4));
                    continue;
                }
                Err(e) => return Err(ctx.stage_io_error(&e, fail_kind, fail_msg)),
            }
        };
        data = &data[n..];
    }
    tls_flush(conn, stream, ctx, fail_kind, fail_msg)
}

fn tls_read_headers(conn: &mut ClientConnection, stream: &mut TcpStream, ctx: &DeadlineCtx<'_>,
    fail_kind: K, fail_msg: &str) -> Result<(Vec<u8>, bool), TestError> {
    let mut headers: Vec<u8> = Vec::with_capacity(512);
    let mut buf = [0u8; 1024];
    while headers.len() < MAX_HEADER_BYTES {
        if let Some(ab) = ctx.check_abort() {
            return Err(ab);
        }
        let max_read = (MAX_HEADER_BYTES - headers.len()).min(buf.len());
        let res = {
            let mut tls = rustls::Stream::new(conn, stream);
            tls.read(&mut buf[..max_read])
        };
        match res {
            Ok(0) => return Ok((headers, false)),
            Ok(n) => {
                let prev = headers.len();
                if append_check_complete(&mut headers, prev, &buf[..n]) {
                    return Ok((headers, true));
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => {
                thread::sleep(Duration::from_millis(4));
            }
            Err(e) => return Err(ctx.stage_io_error(&e, fail_kind, fail_msg)),
        }
    }
    Ok((headers, false))
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group12_socks_http_response_syntax_and_summaries() {
        // Exact cases from tests/ProxyEnv.Tester.Check.cs group 12.
        let bad: Vec<Vec<u8>> = vec![
            b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n".to_vec(),
            b"HTTP/1.1 204".to_vec(),
            b"204\r\n\r\n".to_vec(),
            b"HTTP/1.1 20 No Content\r\nContent-Length: 0\r\n\r\n".to_vec(),
            b"HTTP/2 204 No Content\r\nContent-Length: 0\r\n\r\n".to_vec(),
            b"HTTP/1.1 204\0 No Content\r\n\r\n".to_vec(),
        ];
        for raw in bad {
            // Simulate fixture/server close after raw bytes: only strings ending in \r\n\r\n are complete headers.
            let complete = raw.windows(4).any(|w| w == b"\r\n\r\n");
            let e = eval_socks_http_response(&raw, complete, 204).unwrap_err();
            assert_eq!(e.kind, K::ProtocolFailed);
            assert!(e.summary.contains("协议异常"), "summary: {}", e.summary);
            if raw == b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n" || raw == b"HTTP/1.1 204" {
                assert_eq!(e.summary, "协议异常（目标 HTTP 标头不完整，缺少结束空行）");
            } else {
                assert_eq!(e.summary, "协议异常（目标 HTTP/1.x 状态行不合法）");
            }
        }

        // Valid controls.
        assert!(eval_socks_http_response(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", true, 204).is_ok());
        assert!(eval_socks_http_response(b"HTTP/1.0 204\r\n\r\n", true, 204).is_ok());

        // Valid syntax, unexpected status -> TargetFailed with exact C# summary.
        let e = eval_socks_http_response(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n", true, 204).unwrap_err();
        assert_eq!(e.kind, K::TargetFailed);
        assert_eq!(e.summary, "目标响应非预期（HTTP 200，预期 204）");

        // Redirect / 407 exact summaries.
        let redir = check_expected_code(302, 204).unwrap_err();
        assert_eq!(redir.kind, K::TargetFailed);
        assert_eq!(redir.summary, "目标返回 HTTP 302 重定向（非预期 204，未跟随重定向）");
        let auth = check_expected_code(407, 204).unwrap_err();
        assert_eq!(auth.kind, K::AuthFailed);
        assert_eq!(auth.summary, "认证失败（代理返回 407，请检查用户名或密码）");
    }

    #[test]
    fn https_get_request_format() {
        let u = Url::parse("https://localhost:12345/generate_204?x=1").unwrap();
        assert_eq!(
            https_get_request(&u),
            "GET /generate_204?x=1 HTTP/1.1\r\nHost: localhost:12345\r\nConnection: close\r\n\r\n"
        );
        let u6 = Url::parse("https://[::1]/generate_204").unwrap();
        assert_eq!(
            https_get_request(&u6),
            "GET /generate_204 HTTP/1.1\r\nHost: [::1]\r\nConnection: close\r\n\r\n"
        );
    }
}
