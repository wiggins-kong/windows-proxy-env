//! Shared test helpers for T3 (`tester_*` integration tests only). Never writes real HKCU or production dirs.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use proxyenv_core::config::{Endpoint, ProxyConfig};
use proxyenv_core::platform::AppRuntimeOptions;
use proxyenv_core::tester::ProxyTestTarget;
use url::Url;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH};
use windows::Win32::System::Registry::{
    RegCloseKey, RegEnumValueW, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, REG_VALUE_TYPE,
};

static COUNTER: AtomicU64 = AtomicU64::new(1);

pub fn unique_id(tag: &str) -> String {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{tag}-{}-{nanos:x}-{n:x}", std::process::id())
}

pub struct IsolatedDir {
    pub path: PathBuf,
}

impl IsolatedDir {
    pub fn new(tag: &str) -> Self {
        let root = isolated_root();
        std::fs::create_dir_all(&root).expect("create isolated root");
        let path = root.join(unique_id(tag));
        std::fs::create_dir_all(&path).expect("create own isolated test dir");
        Self { path }
    }
}

impl Drop for IsolatedDir {
    fn drop(&mut self) {
        // Defensive containment check: only ever remove our own direct child of ProxyEnv2.IsolatedTests.
        let root = isolated_root();
        if self.path.parent() == Some(root.as_path()) {
            if let Some(name) = self.path.file_name().and_then(|s| s.to_str()) {
                if name.contains(&format!("-{}-", std::process::id())) {
                    for _ in 0..10 {
                        if std::fs::remove_dir_all(&self.path).is_ok() || !self.path.exists() {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                    return;
                }
            }
        }
    }
}

pub fn isolated_root() -> PathBuf {
    std::env::temp_dir().join(AppRuntimeOptions::ISOLATED_ROOT_FOLDER_NAME)
}

pub fn iso_options_for(data_dir: &Path, tag: &str) -> AppRuntimeOptions {
    AppRuntimeOptions {
        data_dir: data_dir.to_path_buf(),
        env_sub_key: format!("Software\\ProxyEnv2.IsolatedTests\\{}\\Environment", tag),
        is_isolated: true,
        configuration_error: None,
    }
}

pub fn prod_options(data_dir: &Path) -> AppRuntimeOptions {
    AppRuntimeOptions {
        data_dir: data_dir.to_path_buf(),
        env_sub_key: "Environment".to_string(),
        is_isolated: false,
        configuration_error: None,
    }
}

pub fn http_draft(host: &str, port: u16, auth: bool, user: &str, pass: &str) -> ProxyConfig {
    ProxyConfig {
        enabled: true,
        http: true,
        http_address: Endpoint::new(host, &port.to_string()),
        socks: false,
        scheme: "socks5h".to_string(),
        reuse: false,
        socks_address: Endpoint::new("127.0.0.1", "7890"),
        bypass: "localhost,127.0.0.1".to_string(),
        auth,
        username: user.to_string(),
        password: pass.to_string(),
        theme: "system".to_string(),
    }
}

pub fn socks_draft(host: &str, port: u16, scheme: &str, auth: bool, user: &str, pass: &str) -> ProxyConfig {
    ProxyConfig {
        enabled: true,
        http: false,
        http_address: Endpoint::new("127.0.0.1", "7890"),
        socks: true,
        scheme: scheme.to_string(),
        reuse: false,
        socks_address: Endpoint::new(host, &port.to_string()),
        bypass: "localhost,127.0.0.1".to_string(),
        auth,
        username: user.to_string(),
        password: pass.to_string(),
        theme: "system".to_string(),
    }
}

pub fn loopback_target(host: &str, port: u16, ca_der: Option<Vec<u8>>, timeout_ms: u64) -> ProxyTestTarget {
    ProxyTestTarget {
        target_url: Url::parse(&format!("https://{host}:{port}/generate_204")).expect("valid loopback url"),
        expected_status: 204,
        test_only_root_ca_der: ca_der,
        is_loopback_fixture: true,
        timeout_ms,
    }
}

pub fn write_atomic_bytes(path: &Path, content: &[u8]) {
    let tmp = path.with_file_name(format!(
        "{}.{}.tmp",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("f"),
        unique_id("atomic")
    ));
    std::fs::write(&tmp, content).expect("write temp file");
    let w1: Vec<u16> = tmp.as_os_str().to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
    let w2: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
    // Fixture File.ReadAllText(controlPath) opens without FILE_SHARE_DELETE; retry briefly if a read is in flight.
    let mut last_err = None;
    for _ in 0..50 {
        let r = unsafe {
            MoveFileExW(
                PCWSTR(w1.as_ptr()),
                PCWSTR(w2.as_ptr()),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        match r {
            Ok(()) => return,
            Err(e) => {
                last_err = Some(e);
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    }
    let _ = std::fs::remove_file(&tmp);
    panic!("atomic replace failed after retries: {last_err:?}");
}

// Held bind-only TCP socket on 127.0.0.1:0 (never listen()s).
// Keeps the port reserved so no concurrent test or ephemeral source-port allocation can steal it,
// while every TCP connect still receives kernel RST (ConnectionRefused).
pub struct HeldClosedPort {
    sock: usize,
    port: u16,
}

#[repr(C)]
struct SockAddrIn {
    sin_family: u16,
    sin_port: u16,
    sin_addr: [u8; 4],
    sin_zero: [u8; 8],
}

#[link(name = "ws2_32")]
extern "system" {
    fn WSAStartup(wversionrequested: u16, lpwsadata: *mut usize) -> i32;
    fn socket(af: i32, ty: i32, protocol: i32) -> usize;
    fn bind(s: usize, name: *const SockAddrIn, namelen: i32) -> i32;
    fn getsockname(s: usize, name: *mut SockAddrIn, namelen: *mut i32) -> i32;
    fn closesocket(s: usize) -> i32;
    fn WSAGetLastError() -> i32;
}

impl HeldClosedPort {
    pub fn new() -> Self {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| {
            let mut wsadata = [0usize; 64];
            let rc = unsafe { WSAStartup(0x0202, wsadata.as_mut_ptr()) };
            assert_eq!(rc, 0, "WSAStartup failed: {rc}");
        });
        unsafe {
            let sock = socket(2 /* AF_INET */, 1 /* SOCK_STREAM */, 6 /* IPPROTO_TCP */);
            assert_ne!(sock, usize::MAX, "WSASocket socket() failed: {}", WSAGetLastError());
            let addr = SockAddrIn {
                sin_family: 2,
                sin_port: 0,
                sin_addr: [127, 0, 0, 1],
                sin_zero: [0; 8],
            };
            if bind(sock, &addr, std::mem::size_of::<SockAddrIn>() as i32) != 0 {
                let err = WSAGetLastError();
                closesocket(sock);
                panic!("bind held closed port failed: WSA {err}");
            }
            let mut got: SockAddrIn = std::mem::zeroed();
            let mut len = std::mem::size_of::<SockAddrIn>() as i32;
            if getsockname(sock, &mut got, &mut len) != 0 {
                let err = WSAGetLastError();
                closesocket(sock);
                panic!("getsockname failed: WSA {err}");
            }
            Self { sock, port: u16::from_be(got.sin_port) }
        }
    }

    pub fn port(&self) -> u16 { self.port }
}

impl Drop for HeldClosedPort {
    fn drop(&mut self) {
        unsafe { closesocket(self.sock); }
    }
}

pub fn write_loopback_json(path: &Path, target_url: &str, ca_path: &str, extra_fields: &str) {
    let ca_escaped = ca_path.replace('\\', "\\\\");
    let extra = if extra_fields.is_empty() { String::new() } else { format!(",{}", extra_fields) };
    let json = format!("{{\"targetUrl\":\"{}\",\"caCertPath\":\"{}\"{}}}", target_url, ca_escaped, extra);
    std::fs::write(path, json.as_bytes()).expect("write loopback json");
}

// Read-only snapshot of HKCU\Environment and HKCU\...\Run (names, types, raw bytes) — never prints values.
pub type RegSnapshot = BTreeMap<String, BTreeMap<String, (u32, Vec<u8>)>>;

pub fn real_registry_snapshot() -> RegSnapshot {
    let mut out = BTreeMap::new();
    for subkey in ["Environment", r"Software\Microsoft\Windows\CurrentVersion\Run"] {
        out.insert(subkey.to_string(), snapshot_subkey(subkey));
    }
    out
}

pub fn assert_real_registry_unchanged(before: &RegSnapshot) {
    let after = real_registry_snapshot();
    assert!(before == &after, "real HKCU\\Environment or Run registry values changed during test");
}

fn snapshot_subkey(subkey: &str) -> BTreeMap<String, (u32, Vec<u8>)> {
    let mut map = BTreeMap::new();
    let wide: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
    let mut hkey = HKEY::default();
    unsafe {
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(wide.as_ptr()), None, KEY_READ, &mut hkey).0 != 0 {
            return map;
        }
        let mut idx = 0u32;
        loop {
            let mut name_buf = [0u16; 2048];
            let mut name_len = name_buf.len() as u32;
            let rc = RegEnumValueW(
                hkey,
                idx,
                Some(PWSTR(name_buf.as_mut_ptr())),
                &mut name_len,
                None,
                None,
                None,
                None,
            );
            if rc.0 != 0 {
                break;
            }
            let name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
            let name_w: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            let mut ty = REG_VALUE_TYPE(0);
            let mut data_len = 0u32;
            let r1 = RegQueryValueExW(
                hkey,
                PCWSTR(name_w.as_ptr()),
                None,
                Some(&mut ty),
                None,
                Some(&mut data_len),
            );
            if r1.0 == 0 {
                let mut data = vec![0u8; data_len as usize];
                let r2 = RegQueryValueExW(
                    hkey,
                    PCWSTR(name_w.as_ptr()),
                    None,
                    Some(&mut ty),
                    if data.is_empty() { None } else { Some(data.as_mut_ptr()) },
                    Some(&mut data_len),
                );
                if r2.0 == 0 {
                    data.truncate(data_len as usize);
                    map.insert(name, (ty.0, data));
                }
            }
            idx += 1;
        }
        let _ = RegCloseKey(hkey);
    }
    map
}
