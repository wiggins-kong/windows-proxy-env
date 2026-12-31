//! Pure-Rust loopback `TcpListener` protocol mocks for `ProxyTester` (millisecond edge cases, zero external network).

#[path = "tester_common.rs"]
mod common;

use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use proxyenv_core::config::Endpoint;
use proxyenv_core::tester::{
    ProxyTestChannel, ProxyTestFailureKind as K, ProxyTester, TestCancellation,
};
use url::Url;

struct MockServer {
    port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<usize>>,
}

fn spawn_mock<F>(expected: usize, handler: F) -> MockServer
where
    F: Fn(TcpStream) + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock listener");
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_t = stop.clone();
    let thread = thread::spawn(move || {
        let mut done = 0usize;
        let deadline = Instant::now() + Duration::from_secs(6);
        while done < expected && !stop_t.load(Ordering::SeqCst) && Instant::now() < deadline {
            match listener.accept() {
                Ok((s, _)) => {
                    // Windows accepted sockets inherit FIONBIO from a nonblocking listener; reset explicitly.
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_read_timeout(Some(Duration::from_millis(1500)));
                    let _ = s.set_write_timeout(Some(Duration::from_millis(1500)));
                    handler(s);
                    done += 1;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(5)),
                Err(_) => thread::sleep(Duration::from_millis(10)),
            }
        }
        done
    });
    MockServer { port, stop, thread: Some(thread) }
}

impl MockServer {
    fn finish(mut self) -> usize {
        self.stop.store(true, Ordering::SeqCst);
        let h = self.thread.take().unwrap();
        let done = h.join().expect("mock thread finished cleanly");
        done
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn read_exact_vec(s: &mut TcpStream, n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    s.read_exact(&mut buf).expect("mock read_exact");
    buf
}

fn read_headers_str(s: &mut TcpStream) -> String {
    let mut buf: Vec<u8> = Vec::new();
    let mut one = [0u8; 1];
    while buf.len() < 16384 {
        match s.read(&mut one) {
            Ok(1) => {
                buf.push(one[0]);
                if buf.len() >= 4 && &buf[buf.len() - 4..] == b"\r\n\r\n" {
                    break;
                }
            }
            _ => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn count_bytes_after_reply(s: &mut TcpStream, window_ms: u64) -> usize {
    s.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_millis(window_ms);
    let mut total = 0usize;
    let mut tmp = [0u8; 1024];
    while Instant::now() < deadline {
        match s.read(&mut tmp) {
            Ok(0) => break, // clean EOF: nothing after reply
            Ok(n) => total += n,
            Err(e) if e.kind() == ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(10)),
            Err(_) => break,
        }
    }
    s.set_nonblocking(false).unwrap();
    total
}

fn dummy_fixture_target(port: u16, timeout_ms: u64) -> proxyenv_core::tester::ProxyTestTarget {
    common::loopback_target("127.0.0.1", port, Some(vec![0x30, 0x00]), timeout_ms)
}

#[test]
fn mock_config_and_policy_validation() {
    let before = common::real_registry_snapshot();

    let mut d = common::http_draft("127.0.0.1", 7890, true, "user", "pass");
    assert_eq!(ProxyTester::enabled_channels(&d), vec![ProxyTestChannel::Http]);
    assert_eq!(ProxyTester::channel_config_valid(&d, ProxyTestChannel::Http), None);
    assert!(ProxyTester::can_run_test(&d));

    d.enabled = false;
    assert!(ProxyTester::enabled_channels(&d).is_empty());
    assert!(!ProxyTester::can_run_test(&d));
    d.enabled = true;

    assert_eq!(
        ProxyTester::channel_config_valid(&common::http_draft("::1", 7890, false, "", ""), ProxyTestChannel::Http),
        Some("地址或端口无效".to_string())
    );
    assert_eq!(
        ProxyTester::channel_config_valid(&common::http_draft("127.0.0.1", 0, false, "", ""), ProxyTestChannel::Http),
        Some("地址或端口无效".to_string())
    );
    let mut d_port_over = common::http_draft("127.0.0.1", 8080, false, "", "");
    d_port_over.http_address = Endpoint::new("127.0.0.1", "65536");
    assert_eq!(
        ProxyTester::channel_config_valid(&d_port_over, ProxyTestChannel::Http),
        Some("地址或端口无效".to_string())
    );

    // Auth length checks (UTF-16 code units like C# string.Length).
    let d_bad_u = common::http_draft("127.0.0.1", 7890, true, "", "p");
    assert_eq!(ProxyTester::channel_config_valid(&d_bad_u, ProxyTestChannel::Http), Some("用户名或密码长度无效".into()));
    let d_long_u = common::http_draft("127.0.0.1", 7890, true, &"u".repeat(257), "p");
    assert_eq!(ProxyTester::channel_config_valid(&d_long_u, ProxyTestChannel::Http), Some("用户名或密码长度无效".into()));
    let d_long_p = common::http_draft("127.0.0.1", 7890, true, "u", &"p".repeat(513));
    assert_eq!(ProxyTester::channel_config_valid(&d_long_p, ProxyTestChannel::Http), Some("用户名或密码长度无效".into()));

    // HTTP Basic allows UTF-8 credentials longer than 255 bytes; SOCKS RFC1929 caps at 255 bytes each.
    let utf8_u = "测".repeat(86); // 86 chars, 258 UTF-8 bytes
    let d_utf8 = common::http_draft("127.0.0.1", 7890, true, &utf8_u, "密".repeat(84).as_str());
    assert_eq!(ProxyTester::channel_config_valid(&d_utf8, ProxyTestChannel::Http), None);

    let mut s_utf8 = common::socks_draft("127.0.0.1", 1080, "socks5h", true, &utf8_u, "");
    assert_eq!(
        ProxyTester::channel_config_valid(&s_utf8, ProxyTestChannel::Socks),
        Some("SOCKS 认证需用户名 1–255 字节、密码 0–255 字节".to_string())
    );
    s_utf8.username = "测".repeat(85); // 255 bytes -> ok
    assert_eq!(ProxyTester::channel_config_valid(&s_utf8, ProxyTestChannel::Socks), None);
    s_utf8.username = "u".to_string();
    s_utf8.password = "密".repeat(86); // 258 bytes > 255
    assert_eq!(
        ProxyTester::channel_config_valid(&s_utf8, ProxyTestChannel::Socks),
        Some("SOCKS 认证需用户名 1–255 字节、密码 0–255 字节".to_string())
    );
    s_utf8.password = "密".repeat(85); // 255 bytes
    assert_eq!(ProxyTester::channel_config_valid(&s_utf8, ProxyTestChannel::Socks), None);

    // Reuse=true makes SOCKS use http_address.
    let mut reuse = common::socks_draft("127.0.0.1", 1080, "socks5h", false, "", "");
    reuse.reuse = true;
    reuse.http_address = Endpoint::new("bad host!", "1080");
    assert_eq!(ProxyTester::channel_config_valid(&reuse, ProxyTestChannel::Socks), Some("地址或端口无效".into()));
    reuse.reuse = false;
    assert_eq!(ProxyTester::channel_config_valid(&reuse, ProxyTestChannel::Socks), None);

    // Policy host resolution.
    let fixture_t = common::loopback_target("127.0.0.1", 443, Some(vec![1]), 5000);
    assert_eq!(ProxyTester::resolve_proxy_host_for_policy(&fixture_t, &Endpoint::new("localhost", "80")), Some("127.0.0.1".into()));
    assert_eq!(ProxyTester::resolve_proxy_host_for_policy(&fixture_t, &Endpoint::new("LOCALHOST", "80")), Some("127.0.0.1".into()));
    assert_eq!(ProxyTester::resolve_proxy_host_for_policy(&fixture_t, &Endpoint::new("::1", "80")), Some("::1".into()));
    assert_eq!(ProxyTester::resolve_proxy_host_for_policy(&fixture_t, &Endpoint::new("127.0.0.2", "80")), Some("127.0.0.2".into()));
    assert_eq!(ProxyTester::resolve_proxy_host_for_policy(&fixture_t, &Endpoint::new("192.168.1.50", "80")), None);
    assert_eq!(ProxyTester::resolve_proxy_host_for_policy(&fixture_t, &Endpoint::new("localhost.evil.invalid", "80")), None);

    let prod_target = proxyenv_core::tester::ProxyTestTarget::production();
    assert_eq!(ProxyTester::resolve_proxy_host_for_policy(&prod_target, &Endpoint::new("192.168.1.50", "8080")), Some("192.168.1.50".into()));
    assert_eq!(ProxyTester::resolve_proxy_host_for_policy(&prod_target, &Endpoint::new("::1", "8080")), Some("[::1]".into()));

    common::assert_real_registry_unchanged(&before);
}

#[test]
fn mock_loopback_policy_blocks_non_loopback_proxy_before_network() {
    let before = common::real_registry_snapshot();

    // Non-loopback proxy policy guard: reject a valid non-loopback TEST-NET IP before any network.
    // Do NOT bind a TcpListener on non-loopback NIC IPs here: binding non-loopback sockets triggers
    // Windows Defender Firewall modal notifications (PickerHost.exe) that block desktop UIA tests.
    let d = common::http_draft("192.0.2.55", 65000, false, "", "");
    let mut d = d;
    d.socks = true;
    d.reuse = false;
    d.socks_address = Endpoint::new("127.0.0.1", "9"); // loopback channel must NOT be policy-blocked
    let target = common::loopback_target("127.0.0.1", 443, Some(vec![1]), 1500);
    let results = ProxyTester::new().run(&d, &target, &TestCancellation::new());
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].channel, ProxyTestChannel::Http);
    assert_eq!(results[0].failure_kind, Some(K::InvalidConfig));
    assert!(results[0].summary.contains("回环代理") && results[0].summary.contains("已阻止"));
    assert_eq!(results[0].latency_ms, 0, "policy rejects locally with zero network round-trip");
    assert!(!results[1].summary.contains("回环代理"), "loopback SOCKS proxy not policy-blocked");
    // Exact localhost maps to 127.0.0.1; non-loopback proxy rejection summary leaks no credentials.
    let mut d_secret = common::http_draft("192.0.2.55", 65000, true, "SecretUser_X", "SecretPass_Y");
    d_secret.http = true;
    let target = dummy_fixture_target(9443, 800);
    let r = ProxyTester::new().run(&d_secret, &target, &TestCancellation::new());
    assert_eq!(r[0].failure_kind, Some(K::InvalidConfig));
    assert!(!r[0].summary.contains("SecretUser_X") && !r[0].summary.contains("SecretPass_Y"));

    common::assert_real_registry_unchanged(&before);
}

#[test]
fn mock_http_connect_failures_and_headers() {
    let before = common::real_registry_snapshot();
    let tester = ProxyTester::new();
    let cancel = TestCancellation::new();

    // 1. Non-200 (502) CONNECT rejection -> ConnectFailed, exact summary, correct CONNECT line & Host header.
    let m = spawn_mock(1, |mut s| {
        let h = read_headers_str(&mut s);
        assert!(h.starts_with("CONNECT 127.0.0.1:443 HTTP/1.1\r\nHost: 127.0.0.1:443\r\n"), "CONNECT line/Host exact: {}", h.lines().next().unwrap_or(""));
        s.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n").unwrap();
    });
    let d = common::http_draft("127.0.0.1", m.port, false, "", "");
    let t = dummy_fixture_target(443, 3000);
    let r = tester.run(&d, &t, &cancel);
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].failure_kind, Some(K::ConnectFailed));
    assert_eq!(r[0].summary, "连接失败（HTTP 代理拒绝建立隧道，状态码 502）");
    assert_eq!(m.finish(), 1);
    // Re-check request content on a second run via channel.

    let seen = Arc::new(Mutex::new(String::new()));
    let seen_c = seen.clone();
    let m2 = spawn_mock(1, move |mut s| {
        let h = read_headers_str(&mut s);
        *seen_c.lock().unwrap_or_else(|e| e.into_inner()) = h;
        s.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n").unwrap();
    });
    let d2 = common::http_draft("127.0.0.1", m2.port, false, "retained_u", "retained_p");
    let r2 = tester.run(&d2, &t, &cancel);
    assert_eq!(r2[0].failure_kind, Some(K::AuthFailed));
    assert_eq!(r2[0].summary, "认证失败（代理返回 407，请检查用户名或密码）");
    m2.finish();
    {
        let h = seen.lock().unwrap_or_else(|e| e.into_inner());
        assert!(h.starts_with("CONNECT 127.0.0.1:443 HTTP/1.1\r\nHost: 127.0.0.1:443\r\n"));
        assert!(!h.to_ascii_lowercase().contains("proxy-authorization"), "no Proxy-Authorization when draft.auth=false");
    }

    // 2. Auth=true with UTF-8 creds: preemptive Basic header = base64(UTF8(user:pass)), 407 still AuthFailed & no leak.
    let seen_auth = Arc::new(Mutex::new(String::new()));
    let seen_auth_c = seen_auth.clone();
    let m3 = spawn_mock(1, move |mut s| {
        let h = read_headers_str(&mut s);
        *seen_auth_c.lock().unwrap_or_else(|e| e.into_inner()) = h;
        s.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n").unwrap();
    });
    let user = "用户@loop";
    let pass = "密:码#99";
    let d3 = common::http_draft("127.0.0.1", m3.port, true, user, pass);
    let r3 = tester.run(&d3, &t, &cancel);
    assert_eq!(r3[0].failure_kind, Some(K::AuthFailed));
    assert!(!r3[0].summary.contains(pass) && !r3[0].summary.contains(user));
    m3.finish();
    {
        let expected_b64 = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}").as_bytes());
        let h = seen_auth.lock().unwrap_or_else(|e| e.into_inner());
        assert!(h.contains(&format!("Proxy-Authorization: Basic {expected_b64}\r\n")), "Basic UTF-8 header exact");
    }

    // 3. Malformed / incomplete / oversized CONNECT responses -> tunnel failure (ConnectFailed), never pass.
    let bad_responses: Vec<Vec<u8>> = vec![
        b"HTTP/1.1 200 Connection Established\r\n".to_vec(), // EOF before blank line
        b"GARBAGE 200 OK\r\n\r\n".to_vec(),
        b"HTTP/1.1 20 OK\r\n\r\n".to_vec(),
        b"HTTP/2 200\r\n\r\n".to_vec(),
        b"HTTP/1.1 700 High\r\n\r\n".to_vec(),
        vec![b'a'; 17000], // > 16384 bytes without CRLFCRLF
    ];
    for raw in bad_responses {
        let raw_c = raw.clone();
        let m = spawn_mock(1, move |mut s| {
            let _ = read_headers_str(&mut s);
            let _ = s.write_all(&raw_c);
        });
        let d = common::http_draft("127.0.0.1", m.port, false, "", "");
        let r = tester.run(&d, &dummy_fixture_target(443, 3000), &cancel);
        assert!(!r[0].success && r[0].failure_kind == Some(K::ConnectFailed), "bad CONNECT response rejected: {}", r[0].summary);
        assert!(r[0].summary.starts_with("连接失败"));
        m.finish();
    }

    // 4. CONNECT 200 then immediate close -> TLS fails (TlsFailed), never reports pass or protocol pass.
    let m4 = spawn_mock(1, |mut s| {
        let _ = read_headers_str(&mut s);
        s.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").unwrap();
    });
    let d4 = common::http_draft("127.0.0.1", m4.port, false, "", "");
    let r4 = tester.run(&d4, &t, &cancel);
    assert_eq!(r4[0].failure_kind, Some(K::TlsFailed));
    assert!(r4[0].summary.contains("TLS"));
    m4.finish();

    // 5. Closed proxy port (held bind-only socket, port cannot be stolen) -> ConnectFailed with 连接失败 prefix.
    let held_closed = common::HeldClosedPort::new();
    let closed_port = held_closed.port();
    let d_closed = common::http_draft("127.0.0.1", closed_port, false, "", "");
    let rc = tester.run(&d_closed, &dummy_fixture_target(443, 8000), &cancel);
    assert_eq!(rc[0].failure_kind, Some(K::ConnectFailed),
        "closed port {closed_port}: kind={:?} summary={} latency_ms={}", rc[0].failure_kind, rc[0].summary, rc[0].latency_ms);
    assert!(rc[0].summary.starts_with("连接失败"));

    common::assert_real_registry_unchanged(&before);
}

fn socks_greeting_reply(reply: [u8; 2]) -> impl Fn(TcpStream) {
    move |mut s: TcpStream| {
        let g = read_exact_vec(&mut s, 3);
        assert_eq!(g[0], 0x05);
        s.write_all(&reply).unwrap();
    }
}

#[test]
fn mock_socks_strict_negotiation_and_rfc1929() {
    let before = common::real_registry_snapshot();
    let tester = ProxyTester::new();
    let cancel = TestCancellation::new();
    let t = dummy_fixture_target(9443, 4000);

    // 0xFF with Auth=false and Auth=true.
    for (auth, expected_summary) in [
        (false, "认证失败（SOCKS 代理要求认证但未启用认证）"),
        (true, "认证失败（SOCKS 代理不接受用户名密码认证方式）"),
    ] {
        let m = spawn_mock(1, move |mut s| {
            let g = read_exact_vec(&mut s, 3);
            assert_eq!(g, vec![0x05, 0x01, if auth { 0x02 } else { 0x00 }], "offers only single matching method");
            s.write_all(&[0x05, 0xFF]).unwrap();
        });
        let d = common::socks_draft("127.0.0.1", m.port, "socks5h", auth, "u", "p");
        let r = tester.run(&d, &t, &cancel);
        assert_eq!(r[0].failure_kind, Some(K::AuthFailed));
        assert_eq!(r[0].summary, expected_summary);
        m.finish();
    }

    // Auth=false + server picks unoffered 0x02: refuse, ZERO bytes after greeting (no creds sent).
    let bytes_after = Arc::new(Mutex::new(usize::MAX));
    let ba_c = bytes_after.clone();
    let m = spawn_mock(1, move |mut s| {
        let _ = read_exact_vec(&mut s, 3);
        s.write_all(&[0x05, 0x02]).unwrap();
        let n = count_bytes_after_reply(&mut s, 300);
        *ba_c.lock().unwrap_or_else(|e| e.into_inner()) = n;
    });
    let d = common::socks_draft("127.0.0.1", m.port, "socks5h", false, "RetainedUser_7788", "RetainedSecret_9900");
    let r = tester.run(&d, &t, &cancel);
    assert_eq!(r[0].failure_kind, Some(K::AuthFailed));
    assert!(r[0].summary.contains("未提供") || r[0].summary.contains("认证"));
    assert!(!r[0].summary.contains("RetainedUser_7788") && !r[0].summary.contains("RetainedSecret_9900"));
    m.finish();
    assert_eq!(*bytes_after.lock().unwrap_or_else(|e| e.into_inner()), 0, "zero bytes after unoffered 0x02");

    // Auth=true + server picks unoffered 0x00: refuse, no silent unauthenticated CONNECT.
    let bytes_after2 = Arc::new(Mutex::new(usize::MAX));
    let ba2_c = bytes_after2.clone();
    let m = spawn_mock(1, move |mut s| {
        let g = read_exact_vec(&mut s, 3);
        assert_eq!(g, vec![0x05, 0x01, 0x02]);
        s.write_all(&[0x05, 0x00]).unwrap();
        let n = count_bytes_after_reply(&mut s, 300);
        *ba2_c.lock().unwrap_or_else(|e| e.into_inner()) = n;
    });
    let d2 = common::socks_draft("127.0.0.1", m.port, "socks5h", true, "u1", "p1");
    let r2 = tester.run(&d2, &t, &cancel);
    assert_eq!(r2[0].failure_kind, Some(K::AuthFailed));
    assert_eq!(r2[0].summary, "认证失败（SOCKS 代理未按协商使用用户名密码认证）");
    m.finish();
    assert_eq!(*bytes_after2.lock().unwrap_or_else(|e| e.into_inner()), 0);

    // Bad greeting version.
    let m = spawn_mock(1, socks_greeting_reply([0x04, 0x00]));
    let d = common::socks_draft("127.0.0.1", m.port, "socks5h", false, "", "");
    let r = tester.run(&d, &t, &cancel);
    assert_eq!(r[0].failure_kind, Some(K::ProtocolFailed));
    assert_eq!(r[0].summary, "协议异常（SOCKS 版本响应无效）");
    m.finish();

    // RFC1929 invalid reply version 0x05 with status 0x00 -> ProtocolFailed (version checked first), 0 bytes after auth reply.
    let after_auth_bytes = Arc::new(Mutex::new(usize::MAX));
    let aab_c = after_auth_bytes.clone();
    let m = spawn_mock(1, move |mut s| {
        let _ = read_exact_vec(&mut s, 3);
        s.write_all(&[0x05, 0x02]).unwrap();
        let ah = read_exact_vec(&mut s, 2);
        assert_eq!(ah[0], 0x01);
        let u = read_exact_vec(&mut s, ah[1] as usize);
        let pl = read_exact_vec(&mut s, 1);
        let p = read_exact_vec(&mut s, pl[0] as usize);
        assert_eq!(String::from_utf8(u).unwrap(), "测试用户");
        assert_eq!(String::from_utf8(p).unwrap(), "密@码:123");
        s.write_all(&[0x05, 0x00]).unwrap();
        let n = count_bytes_after_reply(&mut s, 250);
        *aab_c.lock().unwrap_or_else(|e| e.into_inner()) = n;
    });
    let d3 = common::socks_draft("127.0.0.1", m.port, "socks5h", true, "测试用户", "密@码:123");
    let r3 = tester.run(&d3, &t, &cancel);
    assert_eq!(r3[0].failure_kind, Some(K::ProtocolFailed));
    assert!(r3[0].summary.contains("版本"));
    assert!(!r3[0].summary.contains("测试用户") && !r3[0].summary.contains("密@码:123"));
    m.finish();
    assert_eq!(*after_auth_bytes.lock().unwrap_or_else(|e| e.into_inner()), 0, "no CONNECT bytes after malformed auth reply");

    // RFC1929 status != 0 -> AuthFailed; verify wire username/password packet layout (ver=1, ulen, u, plen, p).
    let m = spawn_mock(1, |mut s| {
        let _ = read_exact_vec(&mut s, 3);
        s.write_all(&[0x05, 0x02]).unwrap();
        let ah = read_exact_vec(&mut s, 2);
        assert_eq!(ah, vec![0x01, 1]);
        let u = read_exact_vec(&mut s, ah[1] as usize);
        assert_eq!(u, b"u");
        let pl = read_exact_vec(&mut s, 1);
        let p = read_exact_vec(&mut s, pl[0] as usize);
        assert_eq!(p, b"wrong_pass_xyz");
        s.write_all(&[0x01, 0x01]).unwrap();
    });
    let d4 = common::socks_draft("127.0.0.1", m.port, "socks5h", true, "u", "wrong_pass_xyz");
    let r4 = tester.run(&d4, &t, &cancel);
    assert_eq!(r4[0].failure_kind, Some(K::AuthFailed));
    assert_eq!(r4[0].summary, "认证失败（SOCKS 代理拒绝了用户名或密码）");
    assert!(!r4[0].summary.contains("wrong_pass_xyz"));
    m.finish();

    common::assert_real_registry_unchanged(&before);
}

#[test]
fn mock_socks_connect_atyp_and_rep_codes() {
    let before = common::real_registry_snapshot();
    let tester = ProxyTester::new();
    let cancel = TestCancellation::new();

    // Helper mock: no-auth handshake, then read SOCKS CONNECT request and reply with custom reply bytes.
    let run_case = |scheme: &str, target_url: &str, reply: Vec<u8>, expected_atyp: Option<u8>, expected_domain: Option<&str>, expected_ip: Option<[u8; 4]>| {
        let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
        let cap_c = captured.clone();
        let reply_c = reply.clone();
        let m = spawn_mock(1, move |mut s| {
            let _ = read_exact_vec(&mut s, 3);
            s.write_all(&[0x05, 0x00]).unwrap();
            let head = read_exact_vec(&mut s, 4);
            assert_eq!(&head[..3], &[0x05, 0x01, 0x00]);
            let mut rest = vec![head[3]];
            match head[3] {
                0x01 => rest.extend_from_slice(&read_exact_vec(&mut s, 4)),
                0x04 => rest.extend_from_slice(&read_exact_vec(&mut s, 16)),
                0x03 => {
                    let l = read_exact_vec(&mut s, 1);
                    let n = l[0] as usize;
                    let mut all = l;
                    all.extend_from_slice(&read_exact_vec(&mut s, n));
                    rest.extend_from_slice(&all);
                }
                _ => panic!("unexpected client atyp {}", head[3]),
            }
            let port_b = read_exact_vec(&mut s, 2);
            rest.extend_from_slice(&port_b);
            *cap_c.lock().unwrap_or_else(|e| e.into_inner()) = rest;
            s.write_all(&reply_c).unwrap();
        });
        let target = proxyenv_core::tester::ProxyTestTarget {
            target_url: Url::parse(target_url).unwrap(),
            expected_status: 204,
            test_only_root_ca_der: Some(vec![1]),
            is_loopback_fixture: true,
            timeout_ms: 4000,
        };
        let tport = target.target_url.port().unwrap();
        let d = common::socks_draft("127.0.0.1", m.port, scheme, false, "", "");
        let r = tester.run(&d, &target, &cancel);
        m.finish();
        let cap = captured.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(at) = expected_atyp {
            assert_eq!(cap[0], at, "client ATYP mismatch for {scheme} {target_url}");
        }
        if let Some(dom) = expected_domain {
            assert_eq!(cap[1] as usize, dom.len());
            assert_eq!(&cap[2..2 + dom.len()], dom.as_bytes());
        }
        if let Some(ip) = expected_ip {
            assert_eq!(&cap[1..5], &ip);
        }
        assert_eq!(((cap[cap.len() - 2] as u16) << 8) | cap[cap.len() - 1] as u16, tport, "target port big-endian");
        r[0].clone()
    };

    let ok_bnd_tail = |rep: u8| vec![0x05, rep, 0x00, 0x01, 127, 0, 0, 1, 0, 0];

    // socks5 local resolution of localhost -> ATYP 1 IPv4 (not domain).
    let r = run_case("socks5", "https://localhost:19443/generate_204", ok_bnd_tail(5), Some(1), None, Some([127, 0, 0, 1]));
    assert_eq!(r.failure_kind, Some(K::ConnectFailed));
    assert_eq!(r.summary, "连接失败（SOCKS 代理无法连接目标）");

    // socks5h remote domain ATYP=3 for localhost.
    let r = run_case("socks5h", "https://localhost:19443/generate_204", ok_bnd_tail(5), Some(3), Some("localhost"), None);
    assert_eq!(r.failure_kind, Some(K::ConnectFailed));

    // socks5h IP literal -> ATYP=1 IP, not domain.
    let r = run_case("socks5h", "https://127.0.0.1:19443/generate_204", ok_bnd_tail(5), Some(1), None, Some([127, 0, 0, 1]));
    assert_eq!(r.failure_kind, Some(K::ConnectFailed));

    // REP code mapping table from C#.
    for (rep, kind, summary) in [
        (2u8, K::ConnectFailed, "连接失败（SOCKS 代理规则禁止访问目标）"),
        (1u8, K::ConnectFailed, "连接失败（SOCKS 代理无法连接目标）"),
        (5u8, K::ConnectFailed, "连接失败（SOCKS 代理无法连接目标）"),
        (6u8, K::ConnectFailed, "连接失败（SOCKS 代理无法连接目标）"),
        (7u8, K::ProtocolFailed, "协议异常（SOCKS 代理不支持该命令或地址类型）"),
        (8u8, K::ProtocolFailed, "协议异常（SOCKS 代理不支持该命令或地址类型）"),
    ] {
        let r = run_case("socks5h", "https://127.0.0.1:19443/generate_204", ok_bnd_tail(rep), Some(1), None, None);
        assert_eq!(r.failure_kind, Some(kind), "rep={rep}");
        assert_eq!(r.summary, summary, "rep={rep}");
    }

    // Reply version / ATYP errors.
    let r = run_case("socks5h", "https://127.0.0.1:19443/", vec![0x04, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0], Some(1), None, None);
    assert_eq!(r.failure_kind, Some(K::ProtocolFailed));
    assert_eq!(r.summary, "协议异常（SOCKS 连接响应版本无效）");

    let r = run_case("socks5h", "https://127.0.0.1:19443/", vec![0x05, 0x00, 0x00, 0x05, 1, 2], Some(1), None, None);
    assert_eq!(r.failure_kind, Some(K::ProtocolFailed));
    assert_eq!(r.summary, "协议异常（SOCKS 响应地址类型无效）");

    // Full IPv6 BND (16 bytes) and domain BND must be consumed completely before REP verdict.
    let mut v6_reply = vec![0x05, 5u8, 0x00, 0x04];
    v6_reply.extend_from_slice(&[0u8; 16]);
    v6_reply.extend_from_slice(&[0x1f, 0x90]);
    let r = run_case("socks5h", "https://127.0.0.1:19443/", v6_reply, Some(1), None, None);
    assert_eq!(r.summary, "连接失败（SOCKS 代理无法连接目标）");

    let mut dom_reply = vec![0x05, 8u8, 0x00, 0x03, 3, b'a', b'b', b'c', 0, 80];
    let r = run_case("socks5h", "https://127.0.0.1:19443/", std::mem::take(&mut dom_reply), Some(1), None, None);
    assert_eq!(r.failure_kind, Some(K::ProtocolFailed));
    assert_eq!(r.summary, "协议异常（SOCKS 代理不支持该命令或地址类型）");

    // Truncated BND / truncated head -> IO interruption classified as SOCKS handshake ProtocolFailed.
    for trunc in [
        vec![0x05, 0x00],                                     // head truncated (<4 bytes)
        vec![0x05, 0x05, 0x00, 0x01, 127, 0],                 // IPv4 BND truncated
        vec![0x05, 0x05, 0x00, 0x04, 1, 2, 3],                // IPv6 BND truncated
        vec![0x05, 0x05, 0x00, 0x03, 10, b'a', b'b'],         // domain BND truncated (len=10 but only 2 bytes)
        vec![0x05, 0x05, 0x00, 0x03],                         // domain length byte missing
    ] {
        let r = run_case("socks5h", "https://127.0.0.1:19443/", trunc, Some(1), None, None);
        assert_eq!(r.failure_kind, Some(K::ProtocolFailed), "truncated reply -> ProtocolFailed: {}", r.summary);
        assert_eq!(r.summary, "协议异常（SOCKS 握手或隧道建立中断）");
    }

    common::assert_real_registry_unchanged(&before);
}

#[test]
fn mock_timeout_and_cancellation() {
    let before = common::real_registry_snapshot();
    let tester = ProxyTester::new();

    // Hanging proxy that never replies (reads until client disconnects, so thread ends as soon as client drops TCP).
    let stall = |mut s: TcpStream| {
        s.set_read_timeout(Some(Duration::from_millis(150))).unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut b = [0u8; 128];
        while Instant::now() < deadline {
            match s.read(&mut b) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::TimedOut || e.kind() == ErrorKind::WouldBlock => continue,
                Err(_) => break,
            }
        }
    };
    let m_http = spawn_mock(2, stall);
    let t_timeout = dummy_fixture_target(443, 600);
    let d_http = common::http_draft("127.0.0.1", m_http.port, false, "", "");
    let sw = Instant::now();
    let r = tester.run(&d_http, &t_timeout, &TestCancellation::new());
    let elapsed = sw.elapsed().as_millis() as u64;
    assert_eq!(r[0].failure_kind, Some(K::Timeout));
    assert_eq!(r[0].summary, "超时（超过 0.6 秒未完成测试）");
    assert!(elapsed >= 500 && elapsed < 2200, "HTTP timeout honored near budget: {elapsed} ms");
    assert!(r[0].latency_ms >= 500 && r[0].latency_ms < 2200);

    // User cancellation on background thread while HTTP hangs with 8s budget.
    let cancel = TestCancellation::new();
    let cancel2 = cancel.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(120));
        cancel2.cancel();
    });
    let t_long = dummy_fixture_target(443, 8000);
    let sw2 = Instant::now();
    let rc = tester.run(&d_http, &t_long, &cancel);
    let elapsed_c = sw2.elapsed().as_millis() as u64;
    assert_eq!(rc[0].failure_kind, Some(K::Cancelled));
    assert_eq!(rc[0].summary, "已取消");
    assert!(elapsed_c < 1800, "cancel honored promptly: {elapsed_c} ms");

    // Pre-cancelled TestCancellation performs zero network and returns empty results.
    let pre_cancel = TestCancellation::new();
    pre_cancel.cancel();
    let m_pre = spawn_mock(1, |_s| {});
    let d_pre = common::http_draft("127.0.0.1", m_pre.port, false, "", "");
    let rp = tester.run(&d_pre, &t_long, &pre_cancel);
    assert!(rp.is_empty());
    thread::sleep(Duration::from_millis(150));
    assert_eq!(m_pre.finish(), 0, "zero connections accepted for pre-cancelled run");

    m_http.finish();

    // SOCKS greeting hang + timeout & cancel.
    let m_socks = spawn_mock(2, stall);
    let ds = common::socks_draft("127.0.0.1", m_socks.port, "socks5h", false, "", "");
    let rt = tester.run(&ds, &dummy_fixture_target(9443, 600), &TestCancellation::new());
    assert_eq!(rt[0].failure_kind, Some(K::Timeout));
    assert_eq!(rt[0].summary, "超时（超过 0.6 秒未完成测试）");

    let cancel_s = TestCancellation::new();
    let cs2 = cancel_s.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        cs2.cancel();
    });
    let rc_s = tester.run(&ds, &dummy_fixture_target(9443, 8000), &cancel_s);
    assert_eq!(rc_s[0].failure_kind, Some(K::Cancelled));
    assert_eq!(rc_s[0].summary, "已取消");
    m_socks.finish();

    common::assert_real_registry_unchanged(&before);
}

#[test]
fn mock_policy_guards_on_target_ca_and_scheme() {
    let before = common::real_registry_snapshot();
    let tester = ProxyTester::new();
    let d = common::http_draft("127.0.0.1", 1, false, "", "");

    // Custom test CA on non-fixture target -> InvalidConfig, zero network (port 1 closed anyway).
    let t1 = proxyenv_core::tester::ProxyTestTarget {
        target_url: Url::parse("https://127.0.0.1:443/generate_204").unwrap(),
        expected_status: 204,
        test_only_root_ca_der: Some(vec![1]),
        is_loopback_fixture: false,
        timeout_ms: 1000,
    };
    let r1 = tester.run(&d, &t1, &TestCancellation::new());
    assert_eq!(r1[0].failure_kind, Some(K::InvalidConfig));
    assert_eq!(r1[0].summary, "测试目标策略不允许（固定公网目标或受限本机回环目标）");

    // Loopback fixture flag with public URL -> InvalidConfig.
    let t2 = proxyenv_core::tester::ProxyTestTarget {
        target_url: Url::parse("https://www.gstatic.com/generate_204").unwrap(),
        expected_status: 204,
        test_only_root_ca_der: Some(vec![1]),
        is_loopback_fixture: true,
        timeout_ms: 1000,
    };
    let r2 = tester.run(&d, &t2, &TestCancellation::new());
    assert_eq!(r2[0].failure_kind, Some(K::InvalidConfig));

    // Non-https target -> InvalidConfig.
    let t3 = proxyenv_core::tester::ProxyTestTarget {
        target_url: Url::parse("http://127.0.0.1:80/generate_204").unwrap(),
        expected_status: 204,
        test_only_root_ca_der: None,
        is_loopback_fixture: false,
        timeout_ms: 1000,
    };
    let r3 = tester.run(&d, &t3, &TestCancellation::new());
    assert_eq!(r3[0].failure_kind, Some(K::InvalidConfig));

    common::assert_real_registry_unchanged(&before);
}


