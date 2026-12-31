//! Port of `src/ProxyEnv.App/Core/ProxyTester.cs` (1:1 semantics).
//! Owner: Task T3 (connection tester). Public types & signatures are FROZEN.

mod transport;

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use std::time::{Duration, Instant};

use serde_json::Value;
use url::{Host, Url};

use crate::config::{Endpoint, ProxyConfig};
use crate::platform::{AppRuntimeOptions, FileSafety};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyTestChannel {
    Http,
    Socks,
}

impl ProxyTestChannel {
    pub fn channel_label(&self) -> &'static str {
        match self {
            ProxyTestChannel::Http => "HTTP/HTTPS",
            ProxyTestChannel::Socks => "SOCKS",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyTestFailureKind {
    ConnectFailed,
    AuthFailed,
    Timeout,
    TlsFailed,
    ProtocolFailed,
    TargetFailed,
    Cancelled,
    InvalidConfig,
}

#[derive(Debug, Clone)]
pub struct ChannelTestResult {
    pub channel: ProxyTestChannel,
    pub success: bool,
    pub latency_ms: i64,
    pub failure_kind: Option<ProxyTestFailureKind>,
    pub summary: String,
}

#[derive(Debug, Clone)]
pub struct ProxyTestTarget {
    pub target_url: Url,
    pub expected_status: u16,
    /// DER-encoded root CA certificate (only present for isolated loopback fixture; NEVER in production).
    pub test_only_root_ca_der: Option<Vec<u8>>,
    pub is_loopback_fixture: bool,
    pub timeout_ms: u64,
}

impl ProxyTestTarget {
    pub const FIXED_PUBLIC_TARGET_URL: &'static str = "https://www.gstatic.com/generate_204";

    pub fn production() -> Self {
        Self {
            target_url: Url::parse(Self::FIXED_PUBLIC_TARGET_URL).expect("static URL"),
            expected_status: 204,
            test_only_root_ca_der: None,
            is_loopback_fixture: false,
            timeout_ms: 8000,
        }
    }

    pub fn describe_for_ui(&self, _isolated_runtime: bool) -> String {
        if self.is_loopback_fixture {
            format!(
                "隔离回环测试目标：{}（仅本机回环，预期 HTTP {}，不走 NO_PROXY）",
                self.target_url, self.expected_status
            )
        } else {
            format!(
                "固定目标：{}（HTTPS，预期 HTTP {}，不走 NO_PROXY，不跟随重定向）",
                self.target_url, self.expected_status
            )
        }
    }
}

pub struct ProxyTestTargetResolver;

const ERR_NOT_CONFIGURED: &str = "隔离验证模式未配置本机回环测试端点，已禁止测试以防止误发公网请求。";
const ERR_CFG_PATH_INVALID: &str = "隔离回环测试配置文件路径无效，已禁止测试。";
const ERR_CFG_OUTSIDE_ROOT: &str = "隔离回环测试配置必须位于专用临时隔离根目录内，已禁止测试。";
const ERR_FORMAT_INVALID: &str = "隔离回环测试配置格式无效，已禁止测试。";
const ERR_TARGET_NOT_LOOPBACK_HTTPS: &str = "隔离回环测试目标必须是本机回环 HTTPS 地址（127.0.0.1 / localhost / ::1），已禁止公网请求。";
const ERR_EXPECTED_INVALID: &str = "隔离回环测试预期状态码无效，已禁止测试。";
const ERR_CA_PATH_MISSING: &str = "隔离回环测试缺少测试根证书路径，已禁止测试。";
const ERR_CA_OUTSIDE_ROOT: &str = "测试根证书必须位于专用临时隔离根目录内，已禁止测试。";
const ERR_CA_NOT_FOUND: &str = "测试根证书文件不存在，已禁止测试。";
const ERR_RESOLVE_GENERIC: &str = "隔离回环测试端点或证书配置无效（拒绝链接/非本机回环目标），已禁止测试。";

impl ProxyTestTargetResolver {
    pub const LOOPBACK_FILE_ENV_VAR: &'static str = "PROXYENV2_LOOPBACK_TEST_FILE";

    pub fn resolve(
        options: &AppRuntimeOptions,
        loopback_file_path: Option<&str>,
        isolated_root_override: Option<&Path>,
    ) -> (Option<ProxyTestTarget>, Option<String>) {
        // Production NEVER honors loopback overrides: fixed HTTPS URL + OS trust store.
        if !options.is_isolated {
            return (Some(ProxyTestTarget::production()), None);
        }

        let Some(raw_cfg) = loopback_file_path.filter(|s| !s.trim().is_empty()) else {
            return (None, Some(ERR_NOT_CONFIGURED.to_string()));
        };

        let iso_root_raw = isolated_root_override
            .map(Path::to_path_buf)
            .unwrap_or_else(|| std::env::temp_dir().join(AppRuntimeOptions::ISOLATED_ROOT_FOLDER_NAME));
        let Some(iso_root) = norm_path(&iso_root_raw) else {
            return (None, Some(ERR_CFG_PATH_INVALID.to_string()));
        };
        let Some(cfg_path) = norm_path(Path::new(raw_cfg)) else {
            return (None, Some(ERR_CFG_PATH_INVALID.to_string()));
        };
        if !is_inside(&cfg_path, &iso_root) {
            return (None, Some(ERR_CFG_OUTSIDE_ROOT.to_string()));
        }

        let cfg_path = PathBuf::from(&cfg_path);
        let (target, err) = 'try_block: {
            if FileSafety::ensure_regular_unlinked_file_or_missing(&cfg_path).is_err() {
                break 'try_block (None, Some(ERR_RESOLVE_GENERIC.to_string()));
            }
            if !cfg_path.is_file() {
                break 'try_block (None, Some(ERR_NOT_CONFIGURED.to_string()));
            }
            let Ok(raw_bytes) = std::fs::read(&cfg_path) else {
                break 'try_block (None, Some(ERR_RESOLVE_GENERIC.to_string()));
            };
            let text = decode_text_file(&raw_bytes);
            let dto = match parse_loopback_dto(&text) {
                Ok(d) => d,
                Err(DtoError::FormatInvalid) => break 'try_block (None, Some(ERR_FORMAT_INVALID.to_string())),
                Err(DtoError::Generic) => break 'try_block (None, Some(ERR_RESOLVE_GENERIC.to_string())),
            };

            let Some(target_url_str) = dto.target_url.filter(|s| !s.trim().is_empty()) else {
                break 'try_block (None, Some(ERR_FORMAT_INVALID.to_string()));
            };
            let Ok(uri) = Url::parse(&target_url_str) else {
                break 'try_block (None, Some(ERR_TARGET_NOT_LOOPBACK_HTTPS.to_string()));
            };
            if !uri.scheme().eq_ignore_ascii_case("https") || !is_https_loopback(&uri) {
                break 'try_block (None, Some(ERR_TARGET_NOT_LOOPBACK_HTTPS.to_string()));
            }

            let expected: i32 = if dto.expected_status == 0 { 204 } else { dto.expected_status };
            if !(100..=599).contains(&expected) {
                break 'try_block (None, Some(ERR_EXPECTED_INVALID.to_string()));
            }

            let Some(ca_str) = dto.ca_cert_path.filter(|s| !s.trim().is_empty()) else {
                break 'try_block (None, Some(ERR_CA_PATH_MISSING.to_string()));
            };
            let ca_raw = PathBuf::from(&ca_str);
            let ca_joined = if is_windows_path_rooted(&ca_str) {
                ca_raw
            } else {
                cfg_path.parent().unwrap_or_else(|| Path::new("")).join(ca_raw)
            };
            let Some(ca_path_norm) = norm_path(&ca_joined) else {
                break 'try_block (None, Some(ERR_RESOLVE_GENERIC.to_string()));
            };
            if !is_inside(&ca_path_norm, &iso_root) {
                break 'try_block (None, Some(ERR_CA_OUTSIDE_ROOT.to_string()));
            }
            let ca_path = PathBuf::from(&ca_path_norm);
            if FileSafety::ensure_regular_unlinked_file_or_missing(&ca_path).is_err() {
                break 'try_block (None, Some(ERR_RESOLVE_GENERIC.to_string()));
            }
            if !ca_path.is_file() {
                break 'try_block (None, Some(ERR_CA_NOT_FOUND.to_string()));
            }
            let Ok(ca_bytes) = std::fs::read(&ca_path) else {
                break 'try_block (None, Some(ERR_RESOLVE_GENERIC.to_string()));
            };
            let Some(der) = load_ca_der(&ca_bytes) else {
                break 'try_block (None, Some(ERR_RESOLVE_GENERIC.to_string()));
            };

            let timeout_ms: u64 = if dto.timeout_ms <= 0 {
                8000
            } else {
                (dto.timeout_ms as u64).clamp(200, 30000)
            };
            break 'try_block (
                Some(ProxyTestTarget {
                    target_url: uri,
                    expected_status: expected as u16,
                    test_only_root_ca_der: Some(der),
                    is_loopback_fixture: true,
                    timeout_ms,
                }),
                None,
            );
        };
        (target, err)
    }
}

struct LoopbackDto {
    target_url: Option<String>,
    ca_cert_path: Option<String>,
    expected_status: i32,
    timeout_ms: i32,
}

#[derive(Debug)]
enum DtoError {
    FormatInvalid,
    Generic,
}

fn parse_loopback_dto(text: &str) -> Result<LoopbackDto, DtoError> {
    let value: Value = serde_json::from_str(text).map_err(|_| DtoError::Generic)?;
    let obj = match value {
        Value::Null => return Err(DtoError::FormatInvalid),
        Value::Object(m) => m,
        _ => return Err(DtoError::Generic),
    };

    let mut dto = LoopbackDto {
        target_url: None,
        ca_cert_path: None,
        expected_status: 0,
        timeout_ms: 0,
    };
    for (k, v) in &obj {
        if k.eq_ignore_ascii_case("targetUrl") {
            match v {
                Value::Null => dto.target_url = None,
                Value::String(s) => dto.target_url = Some(s.clone()),
                _ => return Err(DtoError::Generic),
            }
        } else if k.eq_ignore_ascii_case("caCertPath") {
            match v {
                Value::Null => dto.ca_cert_path = None,
                Value::String(s) => dto.ca_cert_path = Some(s.clone()),
                _ => return Err(DtoError::Generic),
            }
        } else if k.eq_ignore_ascii_case("expectedStatus") {
            dto.expected_status = json_i32(v).ok_or(DtoError::Generic)?;
        } else if k.eq_ignore_ascii_case("timeoutMs") {
            dto.timeout_ms = json_i32(v).ok_or(DtoError::Generic)?;
        }
    }
    if dto.target_url.as_deref().map(str::trim).unwrap_or("").is_empty() {
        return Err(DtoError::FormatInvalid);
    }
    Ok(dto)
}

fn json_i32(v: &Value) -> Option<i32> {
    let n = v.as_i64()?;
    i32::try_from(n).ok()
}

fn decode_text_file(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(&bytes[3..]).into_owned();
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

fn is_windows_path_rooted(s: &str) -> bool {
    let b = s.as_bytes();
    s.starts_with('\\') || s.starts_with('/') || (b.len() >= 2 && b[1] == b':')
}

// Equivalent of Path.GetFullPath(p).TrimEnd('\\', '/') for Windows paths (lexical . / .. collapse).
fn norm_path(p: &Path) -> Option<String> {
    let raw = p.as_os_str().to_str()?;
    if raw.contains('\0') || raw.is_empty() {
        return None;
    }
    let unified = raw.replace('/', "\\");
    let full = if unified.starts_with("\\\\") {
        unified
    } else if unified.starts_with('\\') {
        let cwd = std::env::current_dir().ok()?;
        let cwd_s = cwd.as_os_str().to_str()?;
        let drive = cwd_s.get(..2).filter(|d| d.as_bytes().get(1) == Some(&b':')).unwrap_or("C:");
        format!("{drive}{unified}")
    } else if unified.as_bytes().get(1) == Some(&b':') {
        if unified.as_bytes().get(2) == Some(&b'\\') {
            unified
        } else {
            format!("{}\\{}", &unified[..2], &unified[2..])
        }
    } else {
        let cwd = std::env::current_dir().ok()?;
        format!("{}\\{unified}", cwd.as_os_str().to_str()?.trim_end_matches('\\'))
    };

    let is_unc = full.starts_with("\\\\");
    let parts: Vec<&str> = full.split('\\').collect();
    let mut out: Vec<&str> = Vec::new();
    let start_idx = if is_unc {
        if parts.len() < 4 || parts[2].is_empty() || parts[3].is_empty() {
            return None;
        }
        out.push(parts[2]);
        out.push(parts[3]);
        4
    } else if parts.first().is_some_and(|s| s.as_bytes().get(1) == Some(&b':')) {
        out.push(parts[0]);
        1
    } else {
        return None;
    };

    for seg in &parts[start_idx..] {
        if seg.is_empty() || *seg == "." {
            continue;
        }
        if *seg == ".." {
            let floor = if is_unc { 2 } else { 1 };
            if out.len() > floor {
                out.pop();
            }
            continue;
        }
        out.push(seg);
    }

    let joined = if is_unc {
        format!("\\\\{}", out.join("\\"))
    } else {
        out.join("\\")
    };
    let trimmed = joined.trim_end_matches(['\\', '/']);
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_string())
}

fn is_inside(path: &str, root_dir: &str) -> bool {
    let pb = path.as_bytes();
    let rb = root_dir.as_bytes();
    pb.len() > rb.len()
        && pb[..rb.len()].eq_ignore_ascii_case(rb)
        && pb[rb.len()] == b'\\'
}

fn is_https_loopback(url: &Url) -> bool {
    if !url.scheme().eq_ignore_ascii_case("https") {
        return false;
    }
    match url.host() {
        Some(Host::Ipv4(v4)) => v4.is_loopback(),
        Some(Host::Ipv6(v6)) => v6.is_loopback(),
        Some(Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

fn load_ca_der(bytes: &[u8]) -> Option<Vec<u8>> {
    let der: Vec<u8> = if String::from_utf8_lossy(bytes).contains("-----BEGIN") {
        let mut cursor = &bytes[..];
        let mut iter = rustls_pemfile::certs(&mut cursor);
        let cert = iter.next()?.ok()?;
        cert.as_ref().to_vec()
    } else {
        bytes.to_vec()
    };
    if der.is_empty() {
        return None;
    }
    // Validate X.509 structure (like X509CertificateLoader.LoadCertificate throwing on garbage bytes).
    let mut roots = rustls::RootCertStore::empty();
    roots.add(rustls::pki_types::CertificateDer::from(der.clone())).ok()?;
    Some(der)
}

#[derive(Clone, Default)]
pub struct TestCancellation(Arc<AtomicBool>);

impl TestCancellation {
    pub fn new() -> Self { Self::default() }
    pub fn cancel(&self) { self.0.store(true, Ordering::SeqCst); }
    pub fn is_cancelled(&self) -> bool { self.0.load(Ordering::SeqCst) }
}

pub struct ProxyTester;

impl Default for ProxyTester {
    fn default() -> Self { Self::new() }
}

impl ProxyTester {
    pub fn new() -> Self { Self }

    pub fn enabled_channels(draft: &ProxyConfig) -> Vec<ProxyTestChannel> {
        let mut list = Vec::new();
        if !draft.enabled {
            return list;
        }
        if draft.http {
            list.push(ProxyTestChannel::Http);
        }
        if draft.socks {
            list.push(ProxyTestChannel::Socks);
        }
        list
    }

    pub fn channel_config_valid(draft: &ProxyConfig, channel: ProxyTestChannel) -> Option<String> {
        channel_config_valid_for(draft, channel, None)
    }

    pub fn can_run_test(draft: &ProxyConfig) -> bool {
        let channels = Self::enabled_channels(draft);
        if channels.is_empty() {
            return false;
        }
        channels.iter().all(|ch| Self::channel_config_valid(draft, *ch).is_none())
    }

    /// Mirrors C# `ResolveProxyHostForPolicy`: in loopback fixture mode only loopback IP literals and
    /// exact `localhost` (mapped to constant `127.0.0.1`, never DNS) are allowed.
    pub fn resolve_proxy_host_for_policy(target: &ProxyTestTarget, proxy_ep: &Endpoint) -> Option<String> {
        let host = proxy_ep.host.trim();
        if !target.is_loopback_fixture {
            return Some(if host.contains(':') {
                format!("[{}]", host.trim_matches(['[', ']']))
            } else {
                host.to_string()
            });
        }
        if let Ok(ip) = host.parse::<IpAddr>() {
            return if ip.is_loopback() { Some(ip.to_string()) } else { None };
        }
        if host.eq_ignore_ascii_case("localhost") {
            return Some("127.0.0.1".to_string());
        }
        None
    }

    /// Blocking call (run on a background thread): tests all enabled channels concurrently and returns
    /// results in channel order (`Http`, `Socks`). Never writes env/config, never broadcasts.
    pub fn run(&self, draft: &ProxyConfig, target: &ProxyTestTarget, cancel: &TestCancellation) -> Vec<ChannelTestResult> {
        let channels = Self::enabled_channels(draft);
        if channels.is_empty() || cancel.is_cancelled() {
            return Vec::new();
        }
        if !target_valid_for_policy(target) {
            return channels
                .iter()
                .map(|&ch| fail(ch, 0, ProxyTestFailureKind::InvalidConfig, "测试目标策略不允许（固定公网目标或受限本机回环目标）"))
                .collect();
        }

        std::thread::scope(|s| {
            let handles: Vec<_> = channels
                .iter()
                .map(|&ch| s.spawn(move || test_one(draft, ch, target, cancel)))
                .collect();
            handles
                .into_iter()
                .zip(channels.iter().copied())
                .map(|(h, ch)| h.join().unwrap_or_else(|_| fail(
                    ch,
                    0,
                    ProxyTestFailureKind::ProtocolFailed,
                    "协议或连接异常（已停止测试，未回退直连）",
                )))
                .collect()
        })
    }
}

fn proxy_endpoint(draft: &ProxyConfig, channel: ProxyTestChannel) -> &Endpoint {
    match channel {
        ProxyTestChannel::Http => &draft.http_address,
        ProxyTestChannel::Socks if draft.reuse => &draft.http_address,
        ProxyTestChannel::Socks => &draft.socks_address,
    }
}

fn target_valid_for_policy(target: &ProxyTestTarget) -> bool {
    if !target.target_url.scheme().eq_ignore_ascii_case("https") {
        return false;
    }
    if target.is_loopback_fixture {
        is_https_loopback(&target.target_url) && target.test_only_root_ca_der.is_some()
    } else {
        target.test_only_root_ca_der.is_none()
    }
}

fn channel_config_valid_for(draft: &ProxyConfig, channel: ProxyTestChannel, _target: Option<&ProxyTestTarget>) -> Option<String> {
    let ep = proxy_endpoint(draft, channel);
    if !ep.is_valid() {
        return Some("地址或端口无效".to_string());
    }
    if draft.auth {
        let u_len = draft.username.encode_utf16().count();
        let p_len = draft.password.encode_utf16().count();
        if u_len == 0 || u_len > 256 || p_len > 512 {
            return Some("用户名或密码长度无效".to_string());
        }
        if channel == ProxyTestChannel::Socks {
            let u_bytes = draft.username.len();
            let p_bytes = draft.password.len();
            if !(1..=255).contains(&u_bytes) || p_bytes > 255 {
                return Some("SOCKS 认证需用户名 1–255 字节、密码 0–255 字节".to_string());
            }
        }
    }
    None
}

fn fail(ch: ProxyTestChannel, ms: i64, kind: ProxyTestFailureKind, summary: &str) -> ChannelTestResult {
    ChannelTestResult {
        channel: ch,
        success: false,
        latency_ms: ms,
        failure_kind: Some(kind),
        summary: summary.to_string(),
    }
}

fn fail_owned(ch: ProxyTestChannel, ms: i64, kind: ProxyTestFailureKind, summary: String) -> ChannelTestResult {
    ChannelTestResult {
        channel: ch,
        success: false,
        latency_ms: ms,
        failure_kind: Some(kind),
        summary,
    }
}

fn test_one(draft: &ProxyConfig, channel: ProxyTestChannel, target: &ProxyTestTarget, cancel: &TestCancellation) -> ChannelTestResult {
    let start = Instant::now();
    let ep = proxy_endpoint(draft, channel);

    let Some(safe_proxy_host) = ProxyTester::resolve_proxy_host_for_policy(target, ep) else {
        return fail(channel, 0, ProxyTestFailureKind::InvalidConfig,
            "隔离回环测试仅允许本机回环代理地址（127.0.0.1 / ::1 / localhost），已阻止连接该非回环代理（未发起网络）");
    };
    if let Some(config_error) = ProxyTester::channel_config_valid(draft, channel) {
        return fail_owned(channel, 0, ProxyTestFailureKind::InvalidConfig,
            format!("配置无效（{config_error}），未发起网络"));
    }

    let deadline = start
        .checked_add(Duration::from_millis(target.timeout_ms))
        .unwrap_or_else(|| start + Duration::from_secs(86400));
    let ctx = DeadlineCtx { cancel, deadline, timeout_ms: target.timeout_ms };

    let outcome = match channel {
        ProxyTestChannel::Http => transport::run_http(draft, &safe_proxy_host, target, &ctx),
        ProxyTestChannel::Socks => transport::run_socks(draft, &safe_proxy_host, target, &ctx),
    };
    let ms = start.elapsed().as_millis().min(i64::MAX as u128) as i64;
    match outcome {
        Ok(()) => ChannelTestResult {
            channel,
            success: true,
            latency_ms: ms,
            failure_kind: None,
            summary: format!("通过 · {ms} ms"),
        },
        Err(e) => fail_owned(channel, ms, e.kind, e.summary),
    }
}

const TLS_MESSAGE: &str = "TLS 异常（目标证书不受信任或 TLS 握手失败）";

pub(crate) struct TestError {
    pub kind: ProxyTestFailureKind,
    pub summary: String,
}

impl TestError {
    pub(crate) fn new(kind: ProxyTestFailureKind, summary: &str) -> Self {
        Self { kind, summary: summary.to_string() }
    }

    pub(crate) fn formatted(kind: ProxyTestFailureKind, summary: String) -> Self {
        Self { kind, summary }
    }
}

pub(crate) struct DeadlineCtx<'a> {
    pub cancel: &'a TestCancellation,
    pub deadline: Instant,
    pub timeout_ms: u64,
}

impl DeadlineCtx<'_> {
    pub(crate) fn remaining(&self) -> Option<Duration> {
        let now = Instant::now();
        self.deadline.checked_duration_since(now).filter(|d| !d.is_zero())
    }

    pub(crate) fn timeout_error(&self) -> TestError {
        TestError::formatted(
            ProxyTestFailureKind::Timeout,
            format!("超时（超过 {} 秒未完成测试）", format_seconds(self.timeout_ms)),
        )
    }

    pub(crate) fn cancelled_error(&self) -> TestError {
        TestError::new(ProxyTestFailureKind::Cancelled, "已取消")
    }

    pub(crate) fn check_abort(&self) -> Option<TestError> {
        if self.cancel.is_cancelled() {
            Some(self.cancelled_error())
        } else if self.remaining().is_none() {
            Some(self.timeout_error())
        } else {
            None
        }
    }

    pub(crate) fn stage_io_error(&self, e: &std::io::Error, fallback_kind: ProxyTestFailureKind, fallback_msg: &str) -> TestError {
        if self.cancel.is_cancelled() {
            return self.cancelled_error();
        }
        if self.remaining().is_none() || e.kind() == std::io::ErrorKind::TimedOut {
            return self.timeout_error();
        }
        TestError::new(fallback_kind, fallback_msg)
    }
}

fn format_seconds(timeout_ms: u64) -> String {
    // Matches C# TotalSeconds.ToString("0.#", InvariantCulture) (up to 1 decimal place).
    let tenths = timeout_ms.saturating_add(50) / 100;
    if tenths % 10 == 0 {
        format!("{}", tenths / 10)
    } else {
        format!("{}.{}", tenths / 10, tenths % 10)
    }
}

fn is_valid_http_status_line(line: &[u8]) -> bool {
    if line.len() < 12 || !line.starts_with(b"HTTP/1.") {
        return false;
    }
    if !line[7].is_ascii_digit() || line[8] != b' ' {
        return false;
    }
    for &b in &line[9..12] {
        if !b.is_ascii_digit() {
            return false;
        }
    }
    if line.len() > 12 && line[12] != b' ' {
        return false;
    }
    for &c in line {
        if (c < 0x20 && c != b' ') || c == 0x7F {
            return false;
        }
    }
    true
}

fn parse_http_status_line(headers: &[u8]) -> Option<u16> {
    let end = headers.windows(2).position(|w| w == b"\r\n").unwrap_or(headers.len());
    let line = &headers[..end];
    if !is_valid_http_status_line(line) {
        return None;
    }
    let code = ((line[9] - b'0') as u16) * 100 + ((line[10] - b'0') as u16) * 10 + (line[11] - b'0') as u16;
    if !(100..=599).contains(&code) {
        return None;
    }
    Some(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_line_syntax_rules() {
        assert!(is_valid_http_status_line(b"HTTP/1.1 204 No Content"));
        assert!(is_valid_http_status_line(b"HTTP/1.0 204"));
        assert!(!is_valid_http_status_line(b"HTTP/1.1 20 No Content"));
        assert!(!is_valid_http_status_line(b"HTTP/2 204 No Content"));
        assert!(!is_valid_http_status_line(b"204"));
        assert!(!is_valid_http_status_line(b"HTTP/1.1 204\0 No Content"));
        assert!(!is_valid_http_status_line(b"HTTP/1.1 204No Content"));
        assert!(!is_valid_http_status_line(b"HTTP/1.1 204\tNo Content"));

        assert_eq!(parse_http_status_line(b"HTTP/1.1 204 No Content\r\nX: 1\r\n\r\n"), Some(204));
        assert_eq!(parse_http_status_line(b"HTTP/1.1 600 Bad\r\n\r\n"), None);
        assert_eq!(parse_http_status_line(b"HTTP/1.1 599 Edge\r\n\r\n"), Some(599));
        assert_eq!(parse_http_status_line(b"HTTP/1.1 99 Low\r\n\r\n"), None);
        assert_eq!(parse_http_status_line(b"204\r\n\r\n"), None);
    }

    #[test]
    fn timeout_seconds_formatting_matches_csharp_0_hash() {
        assert_eq!(format_seconds(8000), "8");
        assert_eq!(format_seconds(600), "0.6");
        assert_eq!(format_seconds(4000), "4");
        assert_eq!(format_seconds(0), "0");
        assert_eq!(format_seconds(250), "0.3");
        assert_eq!(format_seconds(12340), "12.3");
    }

    #[test]
    fn path_norm_and_containment() {
        let p = norm_path(Path::new(r"C:\Users\a\AppData\Local\Temp\ProxyEnv2.IsolatedTests\t1\sub\..\loop.json")).unwrap();
        let root = norm_path(Path::new(r"C:\Users\a\AppData\Local\Temp\ProxyEnv2.IsolatedTests")).unwrap();
        assert_eq!(p, r"C:\Users\a\AppData\Local\Temp\ProxyEnv2.IsolatedTests\t1\loop.json");
        assert!(is_inside(&p, &root));
        assert!(is_inside(&p.to_lowercase(), &root));
        assert!(!is_inside(&root, &root));
        assert!(!is_inside(&(root.clone() + "-evil\\loop.json"), &root));
        assert!(!is_inside(r"C:\temp\other\loop.json", &root));
    }

    #[test]
    fn loopback_dto_json_rules() {
        let ok = parse_loopback_dto(r#"{"TargetURL":"https://127.0.0.1:1/x","CACertPath":"ca.cer","ExpectedStatus":0,"TimeoutMs":50,"extra":1}"#).unwrap();
        assert_eq!(ok.target_url.as_deref(), Some("https://127.0.0.1:1/x"));
        assert_eq!(ok.ca_cert_path.as_deref(), Some("ca.cer"));
        assert_eq!(ok.expected_status, 0);
        assert_eq!(ok.timeout_ms, 50);

        assert!(matches!(parse_loopback_dto("null"), Err(DtoError::FormatInvalid)));
        assert!(matches!(parse_loopback_dto(r#"{"targetUrl":"   "}"#), Err(DtoError::FormatInvalid)));
        assert!(matches!(parse_loopback_dto("{}"), Err(DtoError::FormatInvalid)));
        assert!(matches!(parse_loopback_dto("[]"), Err(DtoError::Generic)));
        assert!(matches!(parse_loopback_dto("{bad"), Err(DtoError::Generic)));
        assert!(matches!(parse_loopback_dto(r#"{"targetUrl":123}"#), Err(DtoError::Generic)));
        assert!(matches!(parse_loopback_dto(r#"{"targetUrl":"https://127.0.0.1/","expectedStatus":"204"}"#), Err(DtoError::Generic)));
        assert!(matches!(parse_loopback_dto(r#"{"targetUrl":"https://127.0.0.1/","expectedStatus":null}"#), Err(DtoError::Generic)));
        assert!(matches!(parse_loopback_dto(r#"{"targetUrl":"https://127.0.0.1/","expectedStatus":204.5}"#), Err(DtoError::Generic)));
        assert!(matches!(parse_loopback_dto(r#"{"targetUrl":"https://127.0.0.1/","timeoutMs":999999999999}"#), Err(DtoError::Generic)));
    }
}
