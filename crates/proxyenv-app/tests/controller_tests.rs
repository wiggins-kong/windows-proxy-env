//! Headless integration tests for `Controller` (T5).
//! - Engine tests use in-memory mock `EnvironmentStore` + `FileStore` (zero real HKCU\Environment or disk writes).
//! - `StartupRegistration` tests ALWAYS use isolated `Software\ProxyEnv2.IsolatedTests\<unique>\Run` subkeys with
//!   RAII cleanup of ONLY our own `<unique>` subtree (never the parent key), plus isolated `<TEMP>\ProxyEnv2.IsolatedTests\<unique>` dirs.
//! - Real `HKCU\Environment` and `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` fingerprints are compared before/after.
//! - Never prints credentials or proxy sensitive values.

use std::collections::HashMap;
use std::io;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use proxyenv_app::controller::{Controller, DialogKind, Tone, UiEffect};
use proxyenv_core::{
    AppRuntimeOptions, ConflictMode, Endpoint, EngineOptions, EnvironmentBroadcaster,
    EnvironmentStore, EnvValue, EnvValueKind, FileStore, ProxyConfig, ProxyEngine, Protector,
    ProxyTestTarget, RegistryEnvironmentStore, StartupRegistration,
};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteTreeW, RegEnumValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
    REG_SAM_FLAGS,
};

// ---------------------------------------------------------------------------
// Win32 read-only registry helpers & RAII isolated cleanup
// ---------------------------------------------------------------------------

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

struct HKeyGuard(HKEY);
impl Drop for HKeyGuard {
    fn drop(&mut self) {
        if !self.0 .0.is_null() {
            unsafe { let _ = RegCloseKey(self.0); };
        }
    }
}

fn open_hkcu_read(sub_key: &str) -> Option<HKeyGuard> {
    let w = wide(sub_key);
    let mut h = HKEY(std::ptr::null_mut());
    let access: REG_SAM_FLAGS = KEY_READ;
    let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(w.as_ptr()), Some(0), access, &mut h) };
    if rc == ERROR_SUCCESS {
        Some(HKeyGuard(h))
    } else if rc == ERROR_FILE_NOT_FOUND || rc == ERROR_PATH_NOT_FOUND {
        None
    } else {
        panic!("RegOpenKeyExW failed for {sub_key} with {}", rc.0);
    }
}

fn snapshot_key_raw(sub_key: &str) -> Vec<(String, u32, Vec<u8>)> {
    let Some(key) = open_hkcu_read(sub_key) else { return Vec::new() };
    let mut out = Vec::new();
    for index in 0..10000u32 {
        let mut name_buf = vec![0u16; 1024];
        let mut name_len = name_buf.len() as u32;
        let mut vtype: u32 = 0;
        let mut data = vec![0u8; 65536];
        let mut data_len = data.len() as u32;
        let err = unsafe {
            RegEnumValueW(
                key.0,
                index,
                Some(PWSTR(name_buf.as_mut_ptr())),
                &mut name_len,
                None,
                Some(&mut vtype),
                Some(data.as_mut_ptr()),
                Some(&mut data_len),
            )
        };
        if err == ERROR_NO_MORE_ITEMS {
            break;
        }
        if err != ERROR_SUCCESS {
            continue;
        }
        data.truncate(data_len as usize);
        out.push((
            String::from_utf16_lossy(&name_buf[..name_len as usize]).to_uppercase(),
            vtype,
            data,
        ));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    out
}

fn real_env_and_run_fingerprint() -> (Vec<(String, u32, Vec<u8>)>, Vec<(String, u32, Vec<u8>)>) {
    (
        snapshot_key_raw("Environment"),
        snapshot_key_raw(r"Software\Microsoft\Windows\CurrentVersion\Run"),
    )
}

fn unique_id(tag: &str) -> String {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let n = COUNT.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("t5{tag}-{}-{nanos:x}-{n:x}", std::process::id())
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct IsolatedCleanupGuard {
    id: String,
    root_sub_key: String,
    temp_dir: PathBuf,
    real_before: (Vec<(String, u32, Vec<u8>)>, Vec<(String, u32, Vec<u8>)>),
}

impl IsolatedCleanupGuard {
    fn new(tag: &str) -> Self {
        let id = unique_id(tag);
        let root_sub_key = format!("Software\\ProxyEnv2.IsolatedTests\\{id}");
        let temp_dir = std::env::temp_dir().join("ProxyEnv2.IsolatedTests").join(&id);
        let real_before = real_env_and_run_fingerprint();
        Self { id, root_sub_key, temp_dir, real_before }
    }

    fn env_sub_key(&self) -> String {
        format!("{}\\Environment", self.root_sub_key)
    }

    fn run_sub_key(&self) -> String {
        format!("{}\\Run", self.root_sub_key)
    }

    fn assert_real_untouched(&self) {
        let after = real_env_and_run_fingerprint();
        assert_eq!(self.real_before.0, after.0, "real HKCU\\Environment must never change!");
        assert_eq!(self.real_before.1, after.1, "real Run key must never change!");
    }
}

impl Drop for IsolatedCleanupGuard {
    fn drop(&mut self) {
        // Delete ONLY our own instance subtree under IsolatedTests (never the shared parent key).
        let w = wide(&self.root_sub_key);
        unsafe {
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(w.as_ptr()));
        }
        // Only remove a direct child of <TEMP>\ProxyEnv2.IsolatedTests matching our exact id.
        let expected_root = std::env::temp_dir().join("ProxyEnv2.IsolatedTests");
        if self.temp_dir.parent() == Some(expected_root.as_path())
            && self.temp_dir.file_name().and_then(|s| s.to_str()) == Some(self.id.as_str())
        {
            let _ = std::fs::remove_dir_all(&self.temp_dir);
        }
        if !std::thread::panicking() {
            self.assert_real_untouched();
        }
    }
}

// ---------------------------------------------------------------------------
// In-memory mocks for EnvironmentStore / FileStore / Protector / Broadcaster
// ---------------------------------------------------------------------------

struct EnvShared {
    values: HashMap<String, (String, EnvValue)>, // key = uppercase name -> (actual name, value)
    mutations: usize, // successful engine write/delete operations
    attempts: usize,  // total engine write/delete attempts (including failed)
    fail_budget: i32, // -1 = unlimited; >=0 = remaining successful writes before failing
}

impl Default for EnvShared {
    fn default() -> Self {
        Self { values: HashMap::new(), mutations: 0, attempts: 0, fail_budget: -1 }
    }
}

#[derive(Clone, Default)]
struct MockEnvStore {
    shared: Arc<Mutex<EnvShared>>,
    fail_reads: Arc<AtomicBool>,
}

impl MockEnvStore {
    fn seed(&self, name: &str, val: EnvValue) {
        let mut s = lock(&self.shared);
        s.values.insert(name.to_ascii_uppercase(), (name.to_string(), val));
    }

    fn get(&self, name: &str) -> EnvValue {
        let s = lock(&self.shared);
        s.values
            .get(&name.to_ascii_uppercase())
            .map(|(_, v)| v.clone())
            .unwrap_or_else(EnvValue::missing)
    }

    fn set_fail_budget(&self, budget: i32) {
        lock(&self.shared).fail_budget = budget;
    }

    fn mutations(&self) -> usize {
        lock(&self.shared).mutations
    }

    fn attempts(&self) -> usize {
        lock(&self.shared).attempts
    }

    fn consume_budget(&self) -> io::Result<()> {
        let mut s = lock(&self.shared);
        s.attempts += 1;
        if s.fail_budget == 0 {
            return Err(io::Error::other("mock injected env write failure"));
        }
        if s.fail_budget > 0 {
            s.fail_budget -= 1;
        }
        s.mutations += 1;
        Ok(())
    }
}

impl EnvironmentStore for MockEnvStore {
    fn read(&self, name: &str) -> io::Result<EnvValue> {
        if self.fail_reads.load(Ordering::SeqCst) {
            return Err(io::Error::other("mock read failure"));
        }
        Ok(self.get(name))
    }

    fn write(&self, name: &str, value: &str, kind: EnvValueKind) -> io::Result<()> {
        self.consume_budget()?;
        let mut s = lock(&self.shared);
        let key = name.to_ascii_uppercase();
        let actual_name = s
            .values
            .get(&key)
            .map(|(n, _)| n.clone())
            .unwrap_or_else(|| name.to_string());
        s.values.insert(
            key,
            (
                actual_name,
                EnvValue { exists: true, value: value.to_string(), kind, other_kind: None },
            ),
        );
        Ok(())
    }

    fn delete(&self, name: &str) -> io::Result<()> {
        self.consume_budget()?;
        lock(&self.shared).values.remove(&name.to_ascii_uppercase());
        Ok(())
    }
}

#[derive(Clone, Default)]
struct MockFileStore {
    files: Arc<Mutex<HashMap<String, (PathBuf, String)>>>,
}

fn file_key(p: &Path) -> String {
    p.to_string_lossy().replace('/', "\\").to_lowercase()
}

impl MockFileStore {
    fn put_raw(&self, path: &Path, content: &str) {
        lock(&self.files).insert(file_key(path), (path.to_path_buf(), content.to_string()));
    }

    fn get_raw(&self, path: &Path) -> Option<String> {
        lock(&self.files).get(&file_key(path)).map(|(_, c)| c.clone())
    }

    fn names(&self) -> Vec<String> {
        let mut v: Vec<String> = lock(&self.files)
            .values()
            .map(|(p, _)| p.file_name().unwrap_or_default().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }
}

impl FileStore for MockFileStore {
    fn exists(&self, path: &Path) -> bool {
        lock(&self.files).contains_key(&file_key(path))
    }

    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        self.get_raw(path).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing mock file"))
    }

    fn write_atomic(&self, path: &Path, content: &str) -> io::Result<()> {
        lock(&self.files).insert(file_key(path), (path.to_path_buf(), content.to_string()));
        Ok(())
    }

    fn delete(&self, path: &Path) -> io::Result<()> {
        lock(&self.files).remove(&file_key(path));
        Ok(())
    }

    fn move_file(&self, source: &Path, dest: &Path) -> io::Result<()> {
        let mut m = lock(&self.files);
        let Some((_, content)) = m.remove(&file_key(source)) else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "missing source mock file"));
        };
        m.insert(file_key(dest), (dest.to_path_buf(), content));
        Ok(())
    }
}

struct MockProtector;

fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0xf) as usize] as char);
    }
    s
}

fn from_hex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(s.len() / 2);
    for i in (0..s.len()).step_by(2) {
        let hi = (b[i] as char).to_digit(16)?;
        let lo = (b[i + 1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

impl Protector for MockProtector {
    fn protect(&self, plaintext: &str) -> io::Result<String> {
        Ok(format!("mockhex:{}", to_hex(plaintext.as_bytes())))
    }

    fn unprotect(&self, ciphertext_base64: &str) -> io::Result<String> {
        let hex = ciphertext_base64
            .strip_prefix("mockhex:")
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad mock prefix"))?;
        let bytes = from_hex(hex).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad hex"))?;
        String::from_utf8(bytes).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad utf8"))
    }
}

#[derive(Clone, Default)]
struct MockBroadcaster {
    count: Arc<AtomicUsize>,
}

impl EnvironmentBroadcaster for MockBroadcaster {
    fn broadcast(&self) {
        self.count.fetch_add(1, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------------------
// Test rig: Controller wired with in-memory engine stores & isolated StartupRegistration
// ---------------------------------------------------------------------------

struct TestRig {
    controller: Controller,
    runtime: AppRuntimeOptions,
    env: MockEnvStore,
    files: MockFileStore,
    bc: MockBroadcaster,
    #[allow(dead_code)]
    startup_runtime: AppRuntimeOptions,
    exe_path: PathBuf,
    // Declared last so controller/engine/startup drop before registry cleanup runs.
    cleanup: IsolatedCleanupGuard,
}

impl TestRig {
    fn new() -> Self {
        Self::build(None, Some(ProxyTestTarget::production()), None, None)
    }

    fn with_target(test_target: Option<ProxyTestTarget>, test_target_error: Option<String>) -> Self {
        Self::build(None, test_target, test_target_error, None)
    }

    fn locked(test_target: Option<ProxyTestTarget>) -> Self {
        Self::build(
            Some(AppRuntimeOptions::resolve(Some(r"C:\only-one-set"), None)),
            test_target,
            None,
            None,
        )
    }

    fn with_runtime(runtime: AppRuntimeOptions, test_target: Option<ProxyTestTarget>, test_target_error: Option<String>) -> Self {
        Self::build(Some(runtime), test_target, test_target_error, None)
    }

    fn with_exe_path(exe_path: PathBuf, test_target: Option<ProxyTestTarget>) -> Self {
        Self::build(None, test_target, None, Some(exe_path))
    }

    fn build(
        runtime_override: Option<AppRuntimeOptions>,
        test_target: Option<ProxyTestTarget>,
        test_target_error: Option<String>,
        exe_path_override: Option<PathBuf>,
    ) -> Self {
        let cleanup = IsolatedCleanupGuard::new("c");
        let engine_data_dir = PathBuf::from(format!(
            r"C:\ProxyEnv2.IsolatedTests\T5MockData\{}",
            cleanup.id
        ));
        let engine_env_key = format!("Software\\ProxyEnv2.IsolatedTests\\{}\\Environment", cleanup.id);

        let runtime = runtime_override.unwrap_or_else(|| AppRuntimeOptions {
            data_dir: engine_data_dir.clone(),
            env_sub_key: "Environment".to_string(),
            is_isolated: false, // production-like so tray_feature_enabled == true; stores are in-memory mocks!
            configuration_error: None,
        });

        let env = MockEnvStore::default();
        let files = MockFileStore::default();
        let bc = MockBroadcaster::default();

        let engine = ProxyEngine::new(
            Box::new(env.clone()),
            Box::new(bc.clone()),
            Box::new(MockProtector),
            Box::new(files.clone()),
            runtime.data_dir.clone(),
            &engine_env_key,
            EngineOptions::default(),
        );

        // StartupRegistration ALWAYS points at an isolated Run subkey under Software\ProxyEnv2.IsolatedTests\<own id>.
        let startup_runtime = AppRuntimeOptions {
            data_dir: cleanup.temp_dir.clone(),
            env_sub_key: cleanup.env_sub_key(),
            is_isolated: true,
            configuration_error: None,
        };
        let exe_path = exe_path_override.unwrap_or_else(|| {
            PathBuf::from(format!(r"C:\ProxyEnv2.IsolatedTests\MockBin\{}\ProxyEnv.exe", cleanup.id))
        });
        let startup = StartupRegistration::new(&startup_runtime, Some(&exe_path));

        let controller = Controller::new(
            runtime.clone(),
            engine,
            startup,
            test_target,
            test_target_error,
        );

        Self {
            controller,
            runtime,
            env,
            files,
            bc,
            startup_runtime,
            exe_path,
            cleanup,
        }
    }

    fn make_second_engine(&self) -> ProxyEngine {
        ProxyEngine::new(
            Box::new(self.env.clone()),
            Box::new(self.bc.clone()),
            Box::new(MockProtector),
            Box::new(self.files.clone()),
            self.runtime.data_dir.clone(),
            &format!("Software\\ProxyEnv2.IsolatedTests\\{}\\Environment", self.cleanup.id),
            EngineOptions::default(),
        )
    }

    fn config_path(&self) -> PathBuf {
        self.runtime.data_dir.join("config.json")
    }

    fn state_path(&self) -> PathBuf {
        self.runtime.data_dir.join("state.json")
    }

    fn apply_default_and_own(&mut self) {
        self.controller.begin_apply();
        let s = self.controller.snapshot();
        assert_eq!(s.status_text, "已应用并保存", "precondition apply should succeed; banner={}", s.banner_message);
        assert!(self.controller.current_view().has_saved_config);
    }

    fn start_hanging_http_test(&mut self, proxy: &HangingProxy) {
        self.controller.set_socks(false);
        self.controller.set_http(true);
        self.controller.set_http_host("127.0.0.1");
        self.controller.set_http_port(&proxy.port().to_string());
        self.controller.on_test_clicked();
        assert_eq!(self.controller.snapshot().test_label, "取消测试");
    }
}

/// Induces a real `state.json` with `pending` set (`needs_recovery`) via injected write failures,
/// and verifies precondition. `fail_budget` is left at 0 (still failing) on return.
fn induce_needs_recovery(rig: &mut TestRig) {
    rig.apply_default_and_own();
    rig.controller.set_http_port("7893");
    // Allow HTTP_PROXY write (budget 1 -> 0), then fail HTTPS_PROXY write and HTTP_PROXY rollback write.
    rig.env.set_fail_budget(1);
    rig.controller.begin_apply();
    assert!(rig.controller.current_view().needs_recovery, "pending state should be recorded");
    assert!(!rig.controller.current_view().state_corrupted);
    assert!(rig.controller.snapshot().show_recover_button);
}

// ---------------------------------------------------------------------------
// Controllable local TCP server that accepts and holds connections without replying
// ---------------------------------------------------------------------------

struct HangingProxy {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl HangingProxy {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback ephemeral port");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let handle = std::thread::spawn(move || {
            let mut held = Vec::new();
            while !stop2.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => held.push(stream),
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(4));
                    }
                    Err(_) => break,
                }
            }
            drop(held);
        });
        Self { addr, stop, handle: Some(handle) }
    }

    fn port(&self) -> u16 {
        self.addr.port()
    }
}

impl Drop for HangingProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn closed_local_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

fn target_with_timeout(ms: u64) -> ProxyTestTarget {
    let mut t = ProxyTestTarget::production();
    t.timeout_ms = ms;
    t
}

fn poll_until_idle(c: &mut Controller, max_ms: u64) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(max_ms) {
        if c.poll() && c.snapshot().test_label == "测试连接" {
            return true;
        }
        if c.snapshot().test_label == "测试连接" {
            return true;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    c.poll();
    c.snapshot().test_label == "测试连接"
}

fn assert_no_show_effects(effects: &[UiEffect]) {
    assert!(
        !effects.contains(&UiEffect::ShowAndActivateWindow)
            && !effects.contains(&UiEffect::ShowAndActivateWindowIfHidden),
        "expected no window show/activate effects, got {effects:?}"
    );
}

// ===========================================================================
// 1. Initial snapshot, setters, apply_label states, draft_epoch, theme, panel
// ===========================================================================

#[test]
fn initial_snapshot_and_unsaved_defaults() {
    let rig = TestRig::new();
    let c = &rig.controller;
    let s = c.snapshot();

    assert_eq!(s.draft, ProxyConfig::initial());
    assert!(s.power_on && s.http_on && s.socks_on && s.reuse_on && !s.auth_on);
    assert_eq!(s.window_title, "ProxyEnv");
    assert_eq!(s.mode_badge_text, "HKCU 真实环境 · 点击应用生效");
    assert_eq!(s.mode_badge_tone, Tone::Note);
    assert_eq!(s.apply_label, "应用启用");
    assert!(s.apply_enabled);
    assert!(s.discard_enabled);
    assert!(!s.tray_enabled);
    assert!(s.tray_can_toggle);
    assert!(s.tray_available);
    assert_eq!(s.status_text, "草稿尚未保存/应用");
    assert_eq!(s.status_tone, Tone::Warning);
    assert_eq!(s.saved_info_text, "尚未保存新版配置（当前为默认草稿）");
    assert_eq!(s.saved_info_tone, Tone::Note);
    assert_eq!(s.actual_text, "●  Windows 未启用代理");
    assert_eq!(s.actual_tone, Tone::Note);
    assert_eq!(s.scope_text, "当前用户 · 未由本应用接管");
    assert_eq!(s.auth_state_text, "未启用");
    assert!(!s.auth_panel_expanded);
    assert_eq!(s.scheme_index, 1);
    assert_eq!(s.theme, "system");
    assert_eq!(s.theme_index, 0);
    assert_eq!(s.draft_epoch, 1);

    assert!(s.test_enabled);
    assert_eq!(s.test_label, "测试连接");
    assert_eq!(s.test_result_text, "测试连接：按点击时草稿分别测试已启用通道");
    assert_eq!(s.test_result_tone, Tone::Note);
    assert!(!s.http_test_visible && !s.socks_test_visible);
    assert!(s.test_target_note.contains("固定目标：") && s.test_target_note.ends_with(" · 仅点击时经代理测试，不写环境"));
    assert!(s.connection_test_note.contains(ProxyTestTarget::FIXED_PUBLIC_TARGET_URL));
    assert_eq!(
        s.data_path_note,
        format!(
            "新版数据目录：{}（独立路径；不读取、不迁移、不覆盖旧版 %APPDATA%\\ProxyEnv 配置）。",
            rig.runtime.data_dir.to_string_lossy()
        )
    );

    assert!(s.auto_start_enabled);
    assert!(!s.auto_start_on);
    assert!(!s.auto_start_error_visible);

    // Startup must have zero env / config / state writes and zero broadcasts.
    assert_eq!(rig.env.mutations(), 0);
    assert_eq!(rig.bc.count.load(Ordering::SeqCst), 0);
    assert!(!rig.files.exists(&rig.config_path()));
    assert!(!rig.files.exists(&rig.state_path()));
}

#[test]
fn setters_dirty_and_draft_epoch_rules() {
    let mut rig = TestRig::new();
    let epoch0 = rig.controller.snapshot().draft_epoch;
    let assert_dirty = |c: &Controller, dirty: bool| {
        let s = c.snapshot();
        assert_eq!(s.draft_epoch, epoch0, "manual set_* must never change draft_epoch");
        assert_eq!(s.draft != c.current_view().saved_config, dirty);
        assert_eq!(s.discard_enabled, dirty);
    };

    rig.controller.set_power(false);
    assert!(!rig.controller.snapshot().power_on);
    assert_eq!(rig.controller.snapshot().http_off_text, "启用时使用");
    assert_eq!(rig.controller.snapshot().preview_title, "停用后目标（恢复/保留）");
    assert_dirty(&rig.controller, true);

    rig.controller.set_http_host("proxy.example.com");
    rig.controller.set_http_port("8080");
    assert_eq!(rig.controller.draft().http_address, Endpoint::new("proxy.example.com", "8080"));

    rig.controller.set_reuse(false);
    rig.controller.set_http(false);
    // http=false and socks=true, reuse=false => uses_http_address == false => host disabled.
    assert!(!rig.controller.snapshot().http_on);
    assert!(!rig.controller.snapshot().host_enabled);
    assert_eq!(rig.controller.snapshot().host_header, "代理地址");
    rig.controller.set_reuse(true);
    // socks=true & reuse=true => uses_http_address = true while http=false => "共享代理地址"
    assert_eq!(rig.controller.snapshot().host_header, "共享代理地址");
    assert!(rig.controller.snapshot().host_enabled);
    rig.controller.set_http(true);
    rig.controller.set_reuse(false);
    let s = rig.controller.snapshot();
    assert!(s.socks_fields_visible && s.socks_host_enabled && s.socks_port_enabled);

    rig.controller.set_scheme("socks5");
    assert_eq!(rig.controller.draft().scheme, "socks5");
    assert_eq!(rig.controller.snapshot().scheme_index, 0);
    rig.controller.set_scheme("SOCKS5h");
    assert_eq!(rig.controller.draft().scheme, "socks5h");
    assert_eq!(rig.controller.snapshot().scheme_index, 1);

    rig.controller.set_socks_host("socks.local");
    rig.controller.set_socks_port("1080");
    assert_eq!(rig.controller.draft().socks_address, Endpoint::new("socks.local", "1080"));

    rig.controller.set_power(true);
    rig.controller.set_bypass("localhost");
    assert_eq!(rig.controller.draft().bypass, "localhost");
    rig.controller.set_bypass("bad;bypass");
    assert_eq!(rig.controller.snapshot().bypass_error, "请检查直连地址，使用英文逗号分隔。");
    rig.controller.set_bypass("localhost,127.0.0.1");

    rig.controller.set_auth(true);
    let s = rig.controller.snapshot();
    assert!(s.auth_on && !s.auth_panel_expanded);
    assert_eq!(s.auth_state_text, "草稿已启用");
    assert_eq!(s.auth_error, "启用认证时请填写用户名。");
    rig.controller.set_username("user1");
    rig.controller.set_password("pw-placeholder-not-real");
    let s = rig.controller.snapshot();
    assert_eq!(s.auth_error, "");
    assert!(s.username_enabled && s.password_enabled);
    assert!(s.preview_rows.iter().all(|r| !r.target_display.contains("pw-placeholder-not-real")));
    rig.controller.set_auth(false);
    assert!(!rig.controller.draft().auth);
    assert!(!rig.controller.snapshot().auth_panel_expanded);

    // Manual expand/collapse is local only and does not touch draft.auth.
    rig.controller.set_auth_panel_expanded(true);
    assert!(rig.controller.snapshot().auth_panel_expanded && !rig.controller.draft().auth);
    rig.controller.set_power(true);
    rig.controller.set_auth_panel_expanded(true);
    rig.controller.set_auth(true);
    rig.controller.set_username("u");
    assert!(rig.controller.snapshot().auth_panel_expanded);

    assert_dirty(&rig.controller, true);
}

#[test]
fn apply_label_four_states_and_retry() {
    let mut rig = TestRig::new();
    // State 1: enabled=true, owned=false -> "应用启用"
    assert_eq!(rig.controller.snapshot().apply_label, "应用启用");

    // State 4: enabled=false, owned=false -> "保存停用配置"
    rig.controller.set_power(false);
    assert_eq!(rig.controller.snapshot().apply_label, "保存停用配置");

    // State 2: enabled=true, owned=true -> "应用更改"
    rig.controller.set_power(true);
    rig.apply_default_and_own();
    assert_eq!(rig.controller.snapshot().apply_label, "应用更改");
    rig.controller.set_http_port("7891");
    assert_eq!(rig.controller.snapshot().apply_label, "应用更改");

    // State 3: enabled=false, owned=true -> "应用停用"
    rig.controller.set_power(false);
    assert_eq!(rig.controller.snapshot().apply_label, "应用停用");

    // After applying disable and then editing again with enabled=false & owned=false -> "保存停用配置"
    rig.controller.begin_apply();
    assert_eq!(rig.controller.snapshot().status_text, "已处理停用配置");
    assert_eq!(rig.controller.snapshot().apply_label, "保存停用配置");
}

#[test]
fn theme_change_and_panel_toggle_do_not_cancel_test_or_clear_last_failed() {
    let mut rig = TestRig::with_target(Some(target_with_timeout(6000)), None);
    let epoch0 = rig.controller.snapshot().draft_epoch;

    rig.controller.set_theme_index(1);
    assert_eq!(rig.controller.snapshot().theme, "light");
    assert_eq!(rig.controller.snapshot().theme_index, 1);
    assert_eq!(rig.controller.draft().theme, "light");
    assert_eq!(rig.controller.snapshot().draft_epoch, epoch0);
    assert_ne!(rig.controller.draft(), rig.controller.current_view().saved_config, "theme is draft dirty");

    rig.controller.set_theme_index(2);
    assert_eq!(rig.controller.snapshot().theme, "dark");
    rig.controller.set_theme_index(0);
    assert_eq!(rig.controller.snapshot().theme, "system");
    rig.controller.set_theme_index(99);
    assert_eq!(rig.controller.snapshot().theme, "system");
    assert_eq!(rig.controller.snapshot().draft_epoch, epoch0);

    // last_failed=true without draft becoming invalid (ConcurrentModified cancel) -> apply_label "重试应用".
    rig.apply_default_and_own();
    let engine2 = rig.make_second_engine();
    let mut other = rig.controller.draft();
    other.http_address.port = "9911".to_string();
    let r2 = engine2.apply(&other, ConflictMode::Fail, false, false, None);
    assert!(r2.is_success());
    rig.controller.begin_apply();
    assert_eq!(rig.controller.snapshot().dialog.as_ref().map(|d| d.kind), Some(DialogKind::ConcurrentReload));
    rig.controller.close_dialog_cancel();
    assert_eq!(rig.controller.snapshot().apply_label, "重试应用");

    // Theme change and auth panel toggle must NOT clear last_failed.
    rig.controller.set_theme_index(2);
    assert_eq!(rig.controller.snapshot().apply_label, "重试应用");
    rig.controller.set_auth_panel_expanded(true);
    assert_eq!(rig.controller.snapshot().apply_label, "重试应用");

    // Running test is not canceled by theme change or panel toggle, but IS canceled by Changed set_*.
    let proxy = HangingProxy::start();
    rig.start_hanging_http_test(&proxy);
    rig.controller.set_theme_index(1);
    assert_eq!(rig.controller.snapshot().test_label, "取消测试");
    rig.controller.set_auth_panel_expanded(false);
    assert_eq!(rig.controller.snapshot().test_label, "取消测试");
    rig.controller.set_bypass("localhost");
    assert_eq!(rig.controller.snapshot().test_label, "测试连接");
    assert_eq!(rig.controller.snapshot().test_result_text, "测试已取消（草稿或状态已变更）。");
    assert_ne!(rig.controller.snapshot().apply_label, "重试应用", "Changed must clear last_failed");
}

// ===========================================================================
// 2. Discard, refresh_external, locked/isolated runtime, busy gates
// ===========================================================================

#[test]
fn discard_and_refresh_external_exact_text_and_draft_epoch() {
    let mut rig = TestRig::new();
    let ep0 = rig.controller.snapshot().draft_epoch;

    // Unsaved discard
    rig.controller.set_http_port("12345");
    rig.controller.discard();
    assert_eq!(rig.controller.draft(), ProxyConfig::initial());
    assert_eq!(rig.controller.snapshot().status_text, "已恢复为默认草稿（尚未保存配置）。");
    assert_eq!(rig.controller.snapshot().draft_epoch, ep0 + 1);

    // Saved discard
    rig.apply_default_and_own();
    let ep1 = rig.controller.snapshot().draft_epoch;
    rig.controller.set_auth(true);
    rig.controller.set_auth_panel_expanded(false);
    rig.controller.set_http_port("12345");
    rig.controller.discard();
    assert_eq!(rig.controller.draft(), rig.controller.current_view().saved_config);
    assert_eq!(rig.controller.snapshot().status_text, "已放弃草稿修改并重新加载已保存配置。");
    assert_eq!(rig.controller.snapshot().draft_epoch, ep1 + 1);
    assert!(!rig.controller.snapshot().auth_panel_expanded, "LoadDraft sets auth_panel_expanded = saved.auth");

    // RefreshExternal updates current rows and preserves status tone from Refresh.
    rig.env.seed("HTTP_PROXY", EnvValue::of("http://external-fresh.example:3128", EnvValueKind::String));
    rig.controller.refresh_external();
    let s = rig.controller.snapshot();
    assert_eq!(s.status_text, "已只读刷新 Windows 当前变量。");
    let http_row = s.current_rows.iter().find(|r| r.name == "HTTP_PROXY").unwrap();
    assert_eq!(http_row.value, "http://external-fresh.example:3128");
    assert!(http_row.meta.starts_with("· REG_SZ · "));

    // Dirty state: status tone stays Warning (Refresh computed) after refresh_external.
    rig.controller.set_http_port("4567");
    let tone_before = rig.controller.snapshot().status_tone;
    assert_eq!(tone_before, Tone::Warning);
    rig.controller.refresh_external();
    assert_eq!(rig.controller.snapshot().status_text, "已只读刷新 Windows 当前变量。");
    assert_eq!(rig.controller.snapshot().status_tone, Tone::Warning);
}

#[test]
fn locked_and_isolated_runtime_badges_and_fail_closed() {
    let locked = TestRig::locked(Some(ProxyTestTarget::production()));
    let c = &locked.controller;
    let s = c.snapshot();
    assert_eq!(s.window_title, "ProxyEnv · 参数已锁定");
    assert_eq!(s.mode_badge_text, "参数错误 · 已锁定");
    assert_eq!(s.mode_badge_tone, Tone::Error);
    assert_eq!(s.draft, ProxyConfig::initial());
    assert!(s.banner_open && s.banner_severity == Tone::Error);
    assert_eq!(s.banner_message, locked.runtime.configuration_error.clone().unwrap());
    assert_eq!(s.data_path_note, s.banner_message);
    assert_eq!(s.status_text, "隔离参数无效，已锁定写入");
    assert_eq!(s.status_tone, Tone::Error);
    assert!(!s.apply_enabled && !s.discard_enabled && !s.test_enabled);
    assert!(!s.tray_can_toggle && !s.tray_available);
    assert!(!s.auto_start_enabled);

    // Isolated runtime (no loopback target configured)
    let cleanup_iso = IsolatedCleanupGuard::new("rt");
    std::fs::create_dir_all(&cleanup_iso.temp_dir).unwrap();
    let dir_str = cleanup_iso.temp_dir.to_string_lossy().into_owned();
    let iso_runtime = AppRuntimeOptions::resolve(Some(&dir_str), Some(&cleanup_iso.env_sub_key()));
    assert!(iso_runtime.configuration_error.is_none() && iso_runtime.is_isolated);
    let iso = TestRig::with_runtime(iso_runtime.clone(), None, Some("隔离验证模式未配置本机回环测试端点，已禁止测试以防止误发公网请求。".to_string()));
    let si = iso.controller.snapshot();
    assert_eq!(si.window_title, "ProxyEnv · 隔离验证");
    assert_eq!(si.mode_badge_text, "隔离验证 · 独立键与临时目录");
    assert_eq!(si.mode_badge_tone, Tone::Accent);
    assert!(!si.tray_available, "isolated tray feature disabled without PROXYENV2_VERIFY_TRAY");
    assert_eq!(si.data_path_note, format!(
        "当前为隔离验证运行：数据目录 {}，环境键 HKCU\\{}（不触碰真实用户环境，不广播）。",
        iso_runtime.data_dir.to_string_lossy(),
        iso_runtime.env_sub_key
    ));
    assert_eq!(si.connection_test_note, "隔离验证模式未配置本机回环测试端点，已禁止测试以防止误发公网请求。（正常生产模式不使用隔离回环配置。）");
    assert_eq!(si.test_result_text, "隔离验证模式未配置本机回环测试端点，已禁止测试以防止误发公网请求。");
    assert_eq!(si.test_result_tone, Tone::Warning);

    // Isolated with loopback target -> fixture connection note
    let mut loopback_target = ProxyTestTarget::production();
    loopback_target.target_url.set_host(Some("127.0.0.1")).unwrap();
    loopback_target.target_url.set_port(Some(45678)).unwrap();
    loopback_target.is_loopback_fixture = true;
    let iso2 = TestRig::with_runtime(iso_runtime, Some(loopback_target), None);
    assert_eq!(
        iso2.controller.snapshot().connection_test_note,
        "当前为隔离回环验证：「测试连接」只向上述 127.0.0.1 本机夹具端点发请求，不访问公网。"
    );
}

#[test]
fn locked_runtime_gates_and_zero_writes() {
    let mut locked = TestRig::locked(Some(ProxyTestTarget::production()));
    let s = locked.controller.snapshot();
    // Buttons hidden/disabled by C# Refresh() in locked mode.
    assert!(!s.apply_enabled && !s.discard_enabled && !s.test_enabled);
    assert!(!s.show_recover_button && !s.show_reset_state_button);
    assert!(!s.auto_start_enabled && !s.tray_can_toggle);
    assert_eq!(s.status_text, "隔离参数无效，已锁定写入");

    // Even if invoked directly, Apply writes nothing (Locked stores/engine refusal & mock stores untouched).
    let ep0 = s.draft_epoch;
    locked.controller.begin_apply();
    assert_eq!(locked.env.mutations(), 0);
    assert!(!locked.files.exists(&locked.config_path()));
    assert!(!locked.files.exists(&locked.state_path()));
    assert_eq!(locked.controller.snapshot().draft_epoch, ep0);
    assert_ne!(locked.controller.snapshot().apply_label, "已应用并保存");

    // AutoStart toggle in locked mode only reads back and writes zero Run values.
    locked.controller.on_auto_start_toggled(true);
    assert!(snapshot_key_raw(&locked.cleanup.run_sub_key()).is_empty());
    assert!(!locked.controller.snapshot().auto_start_on);

    // Tray toggle ignored (tray_feature_enabled == false).
    locked.controller.on_tray_command(1002);
    assert!(locked.controller.take_effects().is_empty());
}

// ===========================================================================
// 3. Apply success/disable/no-op, invalid/unsupported/state_corrupted gates
// ===========================================================================

#[test]
fn apply_success_no_load_draft_and_noop_banner_rules() {
    let mut rig = TestRig::new();
    let ep0 = rig.controller.snapshot().draft_epoch;
    rig.controller.begin_apply();
    let s = rig.controller.snapshot();
    assert_eq!(s.status_text, "已应用并保存");
    assert_eq!(s.status_tone, Tone::Success);
    assert!(s.banner_open && s.banner_severity == Tone::Success && !s.banner_message.is_empty());
    assert!(s.tray_enabled);
    assert!(s.tray_can_toggle);
    assert_eq!(s.apply_label, "应用更改");
    assert!(!s.discard_enabled, "clean after apply (draft == saved)");
    assert_eq!(s.saved_info_text, "已保存配置：启用 · HTTP 127.0.0.1:7890 · 草稿与已保存配置一致");
    assert_eq!(s.changes_text, "无变更");
    assert!(!s.summary_visible);
    assert_eq!(s.status_text, "已应用并保存");
    assert_eq!(s.draft_epoch, ep0, "button Apply success must NOT call LoadDraft");
    assert_eq!(rig.env.mutations() > 0, true);
    assert_eq!(rig.bc.count.load(Ordering::SeqCst), 1, "broadcast at most once");

    // Apply again with no changes: engine returns Success with env_mutations=0 and no "保留"/"备份" -> no banner override, banner closed by Refresh.
    rig.controller.begin_apply();
    let s2 = rig.controller.snapshot();
    assert_eq!(s2.status_text, "已应用并保存");
    assert!(!s2.banner_open, "no banner when env_mutations==0 and no 保留/备份 in message");
    assert_eq!(s2.draft_epoch, ep0);
}

#[test]
fn apply_invalid_draft_unsupported_type_and_state_corrupted_gates() {
    let mut rig = TestRig::new();
    let ep0 = rig.controller.snapshot().draft_epoch;

    // Invalid port
    rig.controller.set_http_port("0");
    let s = rig.controller.snapshot();
    assert_eq!(s.port_error, "请输入 1–65535");
    assert_eq!(s.host_error, "");
    assert!(!s.apply_enabled);
    assert_eq!(s.status_text, "请修正草稿配置");
    assert_eq!(s.status_tone, Tone::Error);
    assert_eq!(s.changes_text, "配置有误");
    assert_eq!(s.changes_tone, Tone::Error);
    rig.controller.begin_apply();
    let s = rig.controller.snapshot();
    assert_eq!(s.status_text, "未生效");
    assert_eq!(s.status_tone, Tone::Error);
    assert_eq!(s.apply_label, "重试应用");
    assert!(s.banner_open && s.banner_severity == Tone::Error && s.banner_message.contains("草稿配置无效"));
    assert_eq!(rig.env.mutations(), 0);
    assert_eq!(s.draft_epoch, ep0);

    // Fresh rig with unsupported REG_DWORD external value
    let mut rig2 = TestRig::new();
    rig2.env.seed(
        "HTTP_PROXY",
        EnvValue::with_other_kind(true, "", EnvValueKind::Other, Some("REG_DWORD")),
    );
    rig2.controller.refresh_external();
    let s = rig2.controller.snapshot();
    assert!(!s.apply_enabled, "unsupported type blocks Apply while enabled");
    assert!(s.banner_open && s.banner_severity == Tone::Error);
    assert!(s.banner_message.contains("HTTP_PROXY") && s.banner_message.contains("不是字符串类型"));

    // Switch master power off -> can apply disable (unsupported external value is preserved).
    rig2.controller.set_power(false);
    assert!(rig2.controller.snapshot().apply_enabled);
    rig2.controller.begin_apply();
    let s = rig2.controller.snapshot();
    assert_eq!(s.status_text, "已处理停用配置");
    assert_eq!(rig2.env.get("HTTP_PROXY").kind, EnvValueKind::Other);
    assert!(rig2.env.get("HTTP_PROXY").exists);

    // State corrupted gate
    let mut rig3 = TestRig::new();
    rig3.files.put_raw(&rig3.state_path(), "{ not json at all");
    rig3.controller.set_bypass("localhost"); // Changed -> Refresh() without Status override
    let s = rig3.controller.snapshot();
    assert!(rig3.controller.current_view().state_corrupted);
    assert!(s.show_reset_state_button);
    assert!(!s.apply_enabled);
    assert_eq!(s.status_text, "请先处理上方状态提示");
    assert_eq!(s.status_tone, Tone::Error);
    assert_eq!(s.changes_text, "状态受阻");
    assert!(s.banner_open && s.banner_severity == Tone::Error);
}

// ===========================================================================
// 4. Dialog state machines: ConfigBackup / ExternalConflict / ConcurrentReload
// ===========================================================================

#[test]
fn config_backup_dialog_cancel_and_confirm_backup() {
    let rig = TestRig::new();
    rig.files.put_raw(&rig.config_path(), "CORRUPT-ORIGINAL-BYTES");
    // Rebuild controller so ctor sees corrupted config (same mock stores).
    let engine = ProxyEngine::new(
        Box::new(rig.env.clone()),
        Box::new(rig.bc.clone()),
        Box::new(MockProtector),
        Box::new(rig.files.clone()),
        rig.runtime.data_dir.clone(),
        &rig.cleanup.env_sub_key(),
        EngineOptions::default(),
    );
    let startup = StartupRegistration::new(&rig.startup_runtime, Some(&rig.exe_path));
    let mut c = Controller::new(
        rig.runtime.clone(),
        engine,
        startup,
        Some(ProxyTestTarget::production()),
        None,
    );

    assert!(c.current_view().config_corrupted);
    assert!(c.snapshot().apply_enabled, "config_corrupted alone does not disable Apply");
    assert!(c.snapshot().banner_open && c.snapshot().banner_severity == Tone::Warning);

    let epoch0 = c.snapshot().draft_epoch;
    c.begin_apply();
    let s = c.snapshot();
    assert!(!s.apply_enabled && !s.tray_can_toggle, "busy and dialog keep can_toggle/apply disabled");
    let d = s.dialog.expect("ConfigBackup dialog expected");
    assert_eq!(d.kind, DialogKind::ConfigBackup);
    assert_eq!(d.title, "配置文件损坏");
    assert_eq!(d.message, "config.json 无法解析或凭据无法解密。继续应用会先将原文件原样备份为 config.json.corrupt-时间.bak，再保存新配置。是否继续？");
    assert_eq!(d.primary_label, "备份并应用");
    assert_eq!(d.secondary_label, None);
    assert_eq!(d.close_label.as_deref(), Some("取消"));

    // Cancel
    c.close_dialog_cancel();
    let s = c.snapshot();
    assert!(s.dialog.is_none());
    assert_ne!(s.apply_label, "重试应用");
    assert!(c.current_view().config_corrupted, "cancel keeps corrupt file");
    assert_eq!(rig.files.get_raw(&rig.config_path()).as_deref(), Some("CORRUPT-ORIGINAL-BYTES"));
    assert_eq!(rig.files.names().iter().filter(|n| n.starts_with("config.json.corrupt-")).count(), 0);
    assert_eq!(s.draft_epoch, epoch0);
    assert_eq!(rig.env.mutations(), 0);

    // Confirm backup & apply
    c.begin_apply();
    assert!(c.snapshot().dialog.is_some());
    c.dialog_primary();
    let s = c.snapshot();
    assert!(s.dialog.is_none());
    assert_eq!(s.status_text, "已应用并保存");
    assert_eq!(s.status_tone, Tone::Success);
    assert!(s.banner_open && s.banner_severity == Tone::Success && s.banner_message.contains("备份"));
    assert!(!c.current_view().config_corrupted);
    assert_eq!(s.draft_epoch, epoch0, "button apply success does not LoadDraft");
    let names = rig.files.names();
    assert!(names.iter().any(|n| n.starts_with("config.json.corrupt-") && n.ends_with(".bak")));
    // Original corrupt file content is preserved in the .bak file.
    let bak_entry = rig.files.names().into_iter().find(|n| n.starts_with("config.json.corrupt-")).unwrap();
    assert_eq!(bak_entry.len() > 10, true);
    assert_eq!(
        rig.files.get_raw(&rig.runtime.data_dir.join(&bak_entry)).as_deref(),
        Some("CORRUPT-ORIGINAL-BYTES")
    );
}

#[test]
fn config_backup_dialog_when_window_hidden_emits_if_hidden_effect() {
    let rig = TestRig::new();
    rig.files.put_raw(&rig.config_path(), "bad json");
    let engine = ProxyEngine::new(
        Box::new(rig.env.clone()),
        Box::new(rig.bc.clone()),
        Box::new(MockProtector),
        Box::new(rig.files.clone()),
        rig.runtime.data_dir.clone(),
        &rig.cleanup.env_sub_key(),
        EngineOptions::default(),
    );
    let startup = StartupRegistration::new(&rig.startup_runtime, Some(&rig.exe_path));
    let mut c = Controller::new(rig.runtime.clone(), engine, startup, None, None);
    c.on_window_hidden_to_tray();
    assert!(c.take_effects().is_empty());
    c.begin_apply();
    let eff = c.take_effects();
    assert!(eff.contains(&UiEffect::ShowAndActivateWindowIfHidden), "dialog while hidden must restore window: {eff:?}");
    assert_eq!(c.snapshot().dialog.as_ref().map(|d| d.kind), Some(DialogKind::ConfigBackup));
}

fn make_owned_conflict_rig() -> TestRig {
    let mut rig = TestRig::new();
    rig.apply_default_and_own();
    // External user modifies HTTPS_PROXY behind our back.
    rig.env.seed("HTTPS_PROXY", EnvValue::of("http://external-one.invalid:4444", EnvValueKind::String));
    rig.controller.refresh_external();
    rig
}

#[test]
fn external_conflict_cancel_keep_and_overwrite() {
    // Cancel branch
    let mut rig = make_owned_conflict_rig();
    rig.controller.begin_apply();
    let s = rig.controller.snapshot();
    assert!(!s.apply_enabled && !s.tray_can_toggle);
    let d = s.dialog.expect("ExternalConflict dialog");
    assert_eq!(d.kind, DialogKind::ExternalConflict);
    assert_eq!(d.title, "接管变量存在外部修改");
    assert_eq!(d.primary_label, "保留外部值");
    assert_eq!(d.secondary_label.as_deref(), Some("覆盖外部修改"));
    assert_eq!(d.close_label.as_deref(), Some("取消"));
    assert!(d.message.starts_with("本次确认仅对应变量：HTTPS_PROXY。\n"));
    assert!(d.message.contains("「保留外部值」：跳过这些变量且不再接管（以后停用也不动它们）。"));
    assert!(d.message.contains("（若确认期间变量集合或数值再变，会要求重新确认，绝不覆盖未确认值。）"));

    rig.controller.close_dialog_cancel();
    let s = rig.controller.snapshot();
    assert!(s.dialog.is_none());
    assert_eq!(s.status_text, "已取消应用，环境变量未改动。");
    assert_eq!(s.status_tone, Tone::Note);
    assert_ne!(s.apply_label, "重试应用");
    assert!(s.banner_open && s.banner_severity == Tone::Warning);
    assert!(s.banner_message.contains("以下接管变量被外部修改：HTTPS_PROXY"));
    assert_eq!(rig.env.get("HTTPS_PROXY").value, "http://external-one.invalid:4444");

    // KeepExternal branch (dialog_primary)
    rig.controller.begin_apply();
    rig.controller.dialog_primary();
    let s = rig.controller.snapshot();
    assert!(s.dialog.is_none());
    assert_eq!(s.status_text, "已应用并保存");
    assert_eq!(s.status_tone, Tone::Success);
    assert_eq!(rig.env.get("HTTPS_PROXY").value, "http://external-one.invalid:4444", "KeepExternal preserves external value");
    assert!(s.banner_open && s.banner_severity == Tone::Success && s.banner_message.contains("保留"));

    // Overwrite branch (dialog_secondary) on a fresh conflict
    let mut rig2 = make_owned_conflict_rig();
    rig2.controller.begin_apply();
    assert_eq!(rig2.controller.snapshot().dialog.as_ref().map(|d| d.kind), Some(DialogKind::ExternalConflict));
    rig2.controller.dialog_secondary();
    let s2 = rig2.controller.snapshot();
    assert!(s2.dialog.is_none());
    assert_eq!(s2.status_text, "已应用并保存");
    assert_eq!(rig2.env.get("HTTPS_PROXY").value, "http://127.0.0.1:7890", "Overwrite writes draft URL");
}

#[test]
fn external_conflict_reconfirm_on_change_and_exit_when_disappears() {
    // Case A: external value changes again while confirmation dialog is open -> re-prompt with "已变化"
    let mut rig = make_owned_conflict_rig();
    rig.controller.begin_apply();
    assert_eq!(rig.controller.snapshot().dialog.as_ref().map(|d| d.kind), Some(DialogKind::ExternalConflict));
    let draft_before = rig.controller.draft();
    let ep0 = rig.controller.snapshot().draft_epoch;

    // Mutate same variable again while dialog is open.
    rig.env.seed("HTTPS_PROXY", EnvValue::of("http://external-two.invalid:5555", EnvValueKind::String));
    rig.controller.dialog_primary(); // submit KeepExternal bound to old token

    let s = rig.controller.snapshot();
    let d = s.dialog.expect("must re-prompt ExternalConflict when token mismatches");
    assert_eq!(d.kind, DialogKind::ExternalConflict);
    assert!(d.message.contains("已变化"), "re-prompt message contains 已变化: {}", d.message.contains("已变化"));
    assert!(d.message.contains("HTTPS_PROXY"));
    assert!(!s.apply_enabled && !s.discard_enabled, "busy remains true during re-prompt");
    assert!(!s.tray_can_toggle, "tray_can_toggle false while re-prompting");
    assert_eq!(s.draft, draft_before, "draft untouched by conflict re-prompt");
    assert_eq!(s.draft_epoch, ep0);
    assert_eq!(rig.env.get("HTTPS_PROXY").value, "http://external-two.invalid:5555", "never overwrite unconfirmed value");

    // Confirm the NEW dialog -> succeeds.
    rig.controller.dialog_primary();
    let s = rig.controller.snapshot();
    assert!(s.dialog.is_none());
    assert_eq!(s.status_text, "已应用并保存");
    assert_eq!(rig.env.get("HTTPS_PROXY").value, "http://external-two.invalid:5555");

    // Case B: external conflict disappears while dialog open -> token items empty -> "外部冲突已变化或消失..." (C# 468)
    let mut rig2 = make_owned_conflict_rig();
    rig2.controller.begin_apply();
    assert_eq!(rig2.controller.snapshot().dialog.as_ref().map(|d| d.kind), Some(DialogKind::ExternalConflict));
    // Restore external value back to our lastWritten value so conflict vanishes.
    rig2.env.seed("HTTPS_PROXY", EnvValue::of("http://127.0.0.1:7890", EnvValueKind::String));
    rig2.controller.dialog_primary(); // KeepExternal against now-empty current conflicts -> Conflict with empty items
    let s2 = rig2.controller.snapshot();
    assert!(s2.dialog.is_none(), "empty conflict token items must exit flow without re-opening dialog");
    assert_eq!(s2.status_text, "外部冲突已变化或消失，本次未写入。请查看最新现值。");
    assert_eq!(s2.status_tone, Tone::Note);
    assert_ne!(s2.apply_label, "重试应用");
}

#[test]
fn concurrent_modified_dialog_reload_and_cancel() {
    let mut rig = TestRig::new();
    rig.apply_default_and_own();
    let epoch_before = rig.controller.snapshot().draft_epoch;
    let draft_before = rig.controller.draft();

    // Another instance applies a change and bumps journal revision (our engine baseline not updated by Refresh).
    let engine2 = rig.make_second_engine();
    let mut other = draft_before.clone();
    other.http_address.port = "9912".to_string();
    assert!(engine2.apply(&other, ConflictMode::Fail, false, false, None).is_success());

    rig.controller.begin_apply();
    let s = rig.controller.snapshot();
    let d = s.dialog.expect("ConcurrentReload dialog expected");
    assert_eq!(d.kind, DialogKind::ConcurrentReload);
    assert_eq!(d.title, "其他实例已修改状态");
    assert_eq!(d.primary_label, "重新加载");
    assert_eq!(d.secondary_label, None);
    assert_eq!(d.close_label.as_deref(), Some("取消"));
    assert!(d.message.ends_with("\n是否重新加载最新保存配置与状态？"));
    assert!(d.message.contains("另一个应用实例"));
    assert!(!s.tray_can_toggle && !s.apply_enabled);

    // Cancel branch
    rig.controller.close_dialog_cancel();
    let s = rig.controller.snapshot();
    assert!(s.dialog.is_none());
    assert_eq!(s.status_text, "已取消覆盖，环境未改动。");
    assert_eq!(s.status_tone, Tone::Warning);
    assert_eq!(s.apply_label, "重试应用");
    assert!(s.banner_open && s.banner_severity == Tone::Warning && s.banner_message.contains("另一个应用实例"));
    assert_eq!(s.draft_epoch, epoch_before);
    assert_eq!(s.draft, draft_before);

    // Re-apply -> ConcurrentReload again -> Primary Reload
    rig.controller.begin_apply();
    assert_eq!(rig.controller.snapshot().dialog.as_ref().map(|d| d.kind), Some(DialogKind::ConcurrentReload));
    rig.controller.dialog_primary();
    let s = rig.controller.snapshot();
    assert!(s.dialog.is_none());
    assert_eq!(s.status_text, "已重新加载最新保存配置与修订基准；请确认草稿后再点击应用。");
    assert_eq!(s.status_tone, Tone::Note);
    assert_ne!(s.apply_label, "重试应用");
    assert_eq!(s.draft_epoch, epoch_before + 1, "ConcurrentReload Primary calls LoadDraft once");
    assert_eq!(s.draft.http_address.port, "9912", "draft reloaded from latest saved config");
    assert_eq!(s.draft, c_draft_equals_saved(&rig.controller, &s.draft));

    // Baseline updated -> next Apply no longer hits ConcurrentModified.
    rig.controller.begin_apply();
    assert!(rig.controller.snapshot().dialog.is_none(), "baseline refreshed by ReloadSaved, no more ConcurrentModified");
    assert_eq!(rig.controller.snapshot().status_text, "已应用并保存");
}

fn c_draft_equals_saved(c: &Controller, draft: &ProxyConfig) -> ProxyConfig {
    assert_eq!(&c.current_view().saved_config, draft);
    c.current_view().saved_config.clone()
}

// ===========================================================================
// 5. Recover & ResetState
// ===========================================================================

#[test]
fn recover_pending_failure_then_success_without_confirm_dialog() {
    let mut rig = TestRig::new();
    induce_needs_recovery(&mut rig);
    let s = rig.controller.snapshot();
    assert_eq!(s.status_text, "未生效", "failed apply outcome overrides Status immediately after apply");
    assert_eq!(s.status_tone, Tone::Error);
    assert!(s.show_recover_button && s.banner_open);
    assert!(!s.apply_enabled);

    // After a plain Refresh (e.g. Changed), Status shows the recovery-required prompt.
    rig.controller.set_bypass("localhost");
    assert_eq!(rig.controller.snapshot().status_text, "请先完成恢复");
    assert_eq!(rig.controller.snapshot().status_tone, Tone::Error);

    // Failure branch: fault still active -> RecoverPending returns failure, no LoadDraft.
    let ep0 = rig.controller.snapshot().draft_epoch;
    let draft0 = rig.controller.draft();
    rig.controller.begin_recover();
    let s = rig.controller.snapshot();
    assert!(s.dialog.is_none(), "RecoverPending has no extra confirm dialog");
    assert_eq!(s.status_text, "恢复未完成");
    assert_eq!(s.status_tone, Tone::Error);
    assert!(s.banner_open && s.banner_severity == Tone::Error);
    assert!(s.banner_message.contains("恢复"), "banner shows result.message");
    assert!(s.show_recover_button, "pending still present after failed recovery");
    assert_eq!(s.draft_epoch, ep0, "failed recovery must not LoadDraft");
    assert_eq!(s.draft, draft0);

    // Success branch: clear fault -> RecoverPending succeeds, LoadDraft runs.
    rig.env.set_fail_budget(-1);
    rig.controller.begin_recover();
    let s = rig.controller.snapshot();
    assert!(s.dialog.is_none());
    assert_eq!(s.status_text, "恢复完成");
    assert_eq!(s.status_tone, Tone::Success);
    assert!(s.banner_open && s.banner_severity == Tone::Success && !s.banner_message.is_empty());
    assert!(!s.show_recover_button, "pending cleared after successful recovery");
    assert_eq!(s.draft_epoch, ep0 + 1, "successful recovery calls LoadDraft");
    assert_eq!(s.draft, c_current_saved(&rig.controller));
}

fn c_current_saved(c: &Controller) -> ProxyConfig {
    c.current_view().saved_config.clone()
}

#[test]
fn reset_state_dialog_cancel_and_confirm_warning_banner() {
    let mut rig = TestRig::new();
    rig.files.put_raw(&rig.state_path(), "CORRUPT-STATE-JSON");
    rig.controller.refresh_external();
    rig.controller.set_http_port("7898"); // make draft dirty so discard_enabled proves busy == false
    assert!(rig.controller.current_view().state_corrupted);

    rig.controller.begin_reset_state();
    let s = rig.controller.snapshot();
    assert!(s.dialog.is_some());
    assert!(s.discard_enabled, "busy must remain false while ResetState confirm dialog is open");
    assert!(s.tray_can_toggle == false, "dialog open disables tray toggle");
    let d = s.dialog.unwrap();
    assert_eq!(d.kind, DialogKind::ResetState);
    assert_eq!(d.title, "备份损坏的状态文件？");
    assert_eq!(d.message, "损坏的 state.json 将被重命名为 state.json.corrupt-时间.bak 保留，不会删除。Windows 环境变量完全不会被修改；之后不再追踪旧接管关系，下次启用按当前环境重新快照。");
    assert_eq!(d.primary_label, "备份并重建");
    assert_eq!(d.secondary_label, None);
    assert_eq!(d.close_label.as_deref(), Some("取消"));

    // Cancel: state untouched
    rig.controller.close_dialog_cancel();
    assert!(rig.controller.snapshot().dialog.is_none());
    assert_eq!(rig.files.get_raw(&rig.state_path()).as_deref(), Some("CORRUPT-STATE-JSON"));
    assert!(rig.controller.current_view().state_corrupted);

    // Confirm Primary: backup & reset, Status Success, Banner Warning!
    let ep0 = rig.controller.snapshot().draft_epoch;
    rig.controller.begin_reset_state();
    rig.controller.dialog_primary();
    let s = rig.controller.snapshot();
    assert!(s.dialog.is_none());
    assert_eq!(s.status_text, "状态文件已备份重建");
    assert_eq!(s.status_tone, Tone::Success);
    assert!(s.banner_open, "banner shown after reset");
    assert_eq!(s.banner_severity, Tone::Warning, "ResetState success banner severity is Warning per C# 552");
    assert!(s.banner_message.contains("已备份为 state.json.corrupt-"));
    assert!(!s.show_reset_state_button);
    assert!(!rig.controller.current_view().state_corrupted);
    assert!(!rig.files.exists(&rig.state_path()), "corrupt state.json moved to .bak");
    assert!(rig.files.names().iter().any(|n| n.starts_with("state.json.corrupt-") && n.ends_with(".bak")));
    assert_eq!(s.draft_epoch, ep0 + 1, "ResetState confirm runs LoadDraft");
}

// ===========================================================================
// 6. Preferences & busy/dialog gates
// ===========================================================================

#[test]
fn preferences_open_close_and_blocks_other_dialogs_and_tray_toggle() {
    let mut rig = TestRig::new();
    rig.controller.open_preferences();
    let s = rig.controller.snapshot();
    let d = s.dialog.expect("Preferences dialog");
    assert_eq!(d.kind, DialogKind::Preferences);
    assert_eq!(d.title, "设置");
    assert_eq!(d.primary_label, "完成");
    assert_eq!(d.secondary_label, None);
    assert_eq!(d.close_label, None, "Preferences has no cancel button label");
    assert!(!s.tray_can_toggle, "tray_can_toggle false while Preferences open");
    assert!(s.discard_enabled, "Preferences does not set busy=true");

    // Other actions ignored while Preferences open.
    rig.controller.open_preferences();
    rig.controller.begin_reset_state();
    rig.controller.begin_apply();
    rig.controller.on_tray_command(1002);
    rig.controller.dialog_secondary();
    let s2 = rig.controller.snapshot();
    assert_eq!(s2.dialog.as_ref().map(|d| d.kind), Some(DialogKind::Preferences));
    assert!(rig.controller.take_effects().is_empty());

    // Theme change inside Preferences updates draft/theme without bumping epoch.
    let ep0 = s2.draft_epoch;
    rig.controller.set_theme_index(1);
    assert_eq!(rig.controller.snapshot().theme, "light");
    assert_eq!(rig.controller.snapshot().draft_epoch, ep0);

    // Primary "完成" closes and refreshes.
    rig.controller.dialog_primary();
    assert!(rig.controller.snapshot().dialog.is_none());
    assert!(rig.controller.snapshot().tray_can_toggle);

    // Reopen and close via cancel/Esc -> also closes cleanly with Refresh.
    rig.controller.open_preferences();
    rig.controller.close_dialog_cancel();
    assert!(rig.controller.snapshot().dialog.is_none());
}

#[test]
fn busy_and_dialog_open_ignore_other_actions() {
    let mut rig = make_owned_conflict_rig();
    rig.controller.begin_apply(); // busy=true + ExternalConflict dialog open
    let s0 = rig.controller.snapshot();
    assert!(s0.dialog.is_some());

    rig.controller.discard();
    rig.controller.refresh_external();
    rig.controller.begin_apply();
    rig.controller.begin_recover();
    rig.controller.begin_reset_state();
    rig.controller.open_preferences();

    let s1 = rig.controller.snapshot();
    assert_eq!(s1.dialog.as_ref().map(|d| d.kind), Some(DialogKind::ExternalConflict));
    assert_eq!(s1.status_text, s0.status_text);
    assert_eq!(s1.draft, s0.draft);
    assert_eq!(s1.draft_epoch, s0.draft_epoch);
}

// ===========================================================================
// 7. Connection test button, cancel, stale generation, completion, visibility
// ===========================================================================

#[test]
fn test_disabled_without_target_or_invalid_draft() {
    // No target, no error
    let mut rig = TestRig::with_target(None, None);
    let s = rig.controller.snapshot();
    assert!(!s.test_enabled);
    assert_eq!(s.test_label, "测试连接");
    assert_eq!(s.test_result_text, "测试连接不可用");
    assert_eq!(s.test_target_note, "当前环境未启用测试连接");
    rig.controller.on_test_clicked();
    assert_eq!(rig.controller.snapshot().test_label, "测试连接");

    // No target with error message
    let rig2 = TestRig::with_target(None, Some("自定义测试端点错误".to_string()));
    let s2 = rig2.controller.snapshot();
    assert!(!s2.test_enabled);
    assert_eq!(s2.test_result_text, "自定义测试端点错误");
    assert_eq!(s2.test_result_tone, Tone::Warning);
    assert_eq!(s2.test_tooltip, "自定义测试端点错误");
    assert_eq!(s2.connection_test_note, "自定义测试端点错误（正常生产模式不使用隔离回环配置。）");

    // Valid target but disabled draft or invalid address
    let mut rig3 = TestRig::new();
    rig3.controller.set_power(false);
    let s3 = rig3.controller.snapshot();
    assert!(!s3.test_enabled);
    assert_eq!(s3.test_tooltip, "请先开启总开关草稿并启用至少一个要测试的通道（测试本身不写入环境）");
    rig3.controller.on_test_clicked();
    assert_eq!(rig3.controller.snapshot().test_result_text, "测试连接：按点击时草稿分别测试已启用通道");

    rig3.controller.set_power(true);
    rig3.controller.set_socks(false);
    rig3.controller.set_http_port("0");
    assert!(!rig3.controller.snapshot().test_enabled);
    assert_eq!(rig3.controller.snapshot().test_tooltip, "请修正已启用通道的地址、端口或认证用户名后再测试");
}

#[test]
fn test_button_start_cancel_and_stale_generation_ignored() {
    let proxy = HangingProxy::start();
    let mut rig = TestRig::with_target(Some(target_with_timeout(8000)), None);
    rig.start_hanging_http_test(&proxy);

    let s = rig.controller.snapshot();
    assert!(s.test_enabled, "running test button is enabled for cancel");
    assert_eq!(s.test_label, "取消测试");
    assert_eq!(s.test_result_text, "正在测试（目标见下方说明；不修改环境与配置）…");
    assert_eq!(s.test_result_tone, Tone::Note);
    assert!(s.http_test_visible);
    assert!(!s.socks_test_visible);
    assert_eq!(s.http_test_text, "HTTP/HTTPS：正在通过草稿代理测试目标…");
    assert_eq!(s.http_test_tone, Tone::Note);
    assert_eq!(s.test_tooltip, "点击取消正在进行的测试");

    // Click again -> user cancel ("已取消本次测试。") with clearResults=false (HttpTestResult visibility stays).
    rig.controller.on_test_clicked();
    let s = rig.controller.snapshot();
    assert_eq!(s.test_label, "测试连接");
    assert_eq!(s.test_result_text, "已取消本次测试。");
    assert_eq!(s.test_result_tone, Tone::Note);
    assert!(s.http_test_visible, "CancelActiveTest(clearResults:false) keeps channel result visibility");

    // Stale worker result arriving later must be dropped by generation check.
    std::thread::sleep(Duration::from_millis(250));
    let changed = rig.controller.poll();
    assert!(!changed, "stale generation result must not be applied");
    assert_eq!(rig.controller.snapshot().test_result_text, "已取消本次测试。");
    assert_eq!(rig.controller.snapshot().test_label, "测试连接");
    assert_eq!(rig.env.mutations(), 0);
}

#[test]
fn test_completion_failure_updates_results_and_visibility() {
    let port = closed_local_port(); // closed loopback port -> immediate ConnectFailed
    let mut rig = TestRig::with_target(Some(target_with_timeout(5000)), None);
    rig.controller.set_http(true);
    rig.controller.set_socks(true);
    rig.controller.set_reuse(true);
    rig.controller.set_http_host("127.0.0.1");
    rig.controller.set_http_port(&port.to_string());

    rig.controller.on_test_clicked();
    let s = rig.controller.snapshot();
    assert_eq!(s.test_label, "取消测试");
    assert!(s.http_test_visible && s.socks_test_visible);
    assert_eq!(s.http_test_text, "HTTP/HTTPS：正在通过草稿代理测试目标…");
    assert_eq!(s.socks_test_text, "SOCKS：正在通过草稿代理测试目标…");

    assert!(poll_until_idle(&mut rig.controller, 5000), "test should finish quickly on closed local port");
    let s = rig.controller.snapshot();
    assert_eq!(s.test_label, "测试连接");
    assert_eq!(s.test_result_text, "测试完成：已测通道未通过（未回退直连，未写环境）");
    assert_eq!(s.test_result_tone, Tone::Warning);
    assert!(s.http_test_visible && s.socks_test_visible);
    assert!(s.http_test_text.starts_with("HTTP/HTTPS：") && !s.http_test_text.contains("正在通过"));
    assert!(s.socks_test_text.starts_with("SOCKS：") && !s.socks_test_text.contains("正在通过"));
    assert_eq!(s.http_test_tone, Tone::Error);
    assert_eq!(s.socks_test_tone, Tone::Error);

    // Subsequent poll drains nothing and changes nothing.
    assert!(!rig.controller.poll());
    assert_eq!(rig.controller.snapshot().test_result_text, s.test_result_text);
    // Testing never writes env or saves config.
    assert_eq!(rig.env.mutations(), 0);
    assert!(!rig.files.exists(&rig.config_path()));
}

#[test]
fn test_edit_during_running_cancels_and_clears_results() {
    let proxy = HangingProxy::start();
    let mut rig = TestRig::with_target(Some(target_with_timeout(8000)), None);
    rig.controller.set_http(true);
    rig.controller.set_socks(true);
    rig.controller.set_reuse(true);
    rig.controller.set_http_host("127.0.0.1");
    rig.controller.set_http_port(&proxy.port().to_string());
    rig.controller.on_test_clicked();
    assert_eq!(rig.controller.snapshot().test_label, "取消测试");
    assert!(rig.controller.snapshot().http_test_visible && rig.controller.snapshot().socks_test_visible);

    rig.controller.set_http_port(&proxy.port().to_string()); // any Changed event cancels test
    let s = rig.controller.snapshot();
    assert_eq!(s.test_label, "测试连接");
    assert_eq!(s.test_result_text, "测试已取消（草稿或状态已变更）。");
    assert_eq!(s.test_result_tone, Tone::Note);
    assert!(!s.http_test_visible && !s.socks_test_visible, "clearResults=true hides channel rows");

    std::thread::sleep(Duration::from_millis(250));
    assert!(!rig.controller.poll(), "canceled run result discarded");
    assert_eq!(rig.controller.snapshot().test_result_text, "测试已取消（草稿或状态已变更）。");
}

// ===========================================================================
// 8. Autostart (isolated StartupRegistration only)
// ===========================================================================

#[test]
fn autostart_isolated_enable_and_disable_success() {
    let mut rig = TestRig::new();
    assert_eq!(rig.controller.snapshot().auto_start_on, false);
    assert!(snapshot_key_raw(&rig.cleanup.run_sub_key()).is_empty());

    rig.controller.on_auto_start_toggled(true);
    let s = rig.controller.snapshot();
    assert!(s.auto_start_on);
    assert_eq!(s.status_text, "已开启开机自启（登录后以 --startup 静默启动到托盘，启动只读）。");
    assert_eq!(s.status_tone, Tone::Success);
    assert!(s.auto_start_error.is_empty() && !s.auto_start_error_visible);
    let run_vals = snapshot_key_raw(&rig.cleanup.run_sub_key());
    assert_eq!(run_vals.len(), 1);
    assert_eq!(run_vals[0].0, "PROXYENV2");

    rig.controller.on_auto_start_toggled(false);
    let s = rig.controller.snapshot();
    assert!(!s.auto_start_on);
    assert_eq!(s.status_text, "已关闭开机自启。");
    assert_eq!(s.status_tone, Tone::Success);
    assert!(snapshot_key_raw(&rig.cleanup.run_sub_key()).is_empty());
    rig.cleanup.assert_real_untouched();
}

#[test]
fn autostart_isolated_260_limit_rollback_and_invalid_path_error() {
    // Path whose `"..." --startup` command exceeds 260 UTF-16 code units.
    let long_exe = PathBuf::from(format!(r"C:\{}\ProxyEnvLong.exe", "abcd".repeat(70)));
    let mut rig = TestRig::with_exe_path(long_exe, Some(ProxyTestTarget::production()));
    rig.controller.on_auto_start_toggled(true);
    let s = rig.controller.snapshot();
    let expected = "开机自启命令超过 Windows 的 260 字符限制，未写入。请将程序移动到较短的路径后再开启。";
    assert!(!s.auto_start_on, "rollback to read_enabled/false");
    assert_eq!(s.auto_start_error, expected);
    assert!(s.auto_start_error_visible);
    assert_eq!(s.status_text, expected);
    assert_eq!(s.status_tone, Tone::Error);
    assert!(snapshot_key_raw(&rig.cleanup.run_sub_key()).is_empty(), "nothing written on 260 limit");

    // Disabling long command is still allowed.
    rig.controller.on_auto_start_toggled(false);
    assert_eq!(rig.controller.snapshot().status_text, "已关闭开机自启。");
    assert_eq!(rig.controller.snapshot().status_tone, Tone::Success);

    // Invalid host executable path (blacklisted host name) -> lock_message returned verbatim.
    let bad_exe = PathBuf::from(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe");
    let mut rig2 = TestRig::with_exe_path(bad_exe, Some(ProxyTestTarget::production()));
    rig2.controller.on_auto_start_toggled(true);
    let s2 = rig2.controller.snapshot();
    assert!(!s2.auto_start_on);
    assert_eq!(s2.auto_start_error, "开机自启程序路径无效，未修改开机自启。");
    assert_eq!(s2.status_text, "开机自启程序路径无效，未修改开机自启。");
    assert_eq!(s2.status_tone, Tone::Error);
    assert!(s2.auto_start_error_visible);
}

// ===========================================================================
// 9. Tray commands, gates, hidden behavior, availability, lifecycle
// ===========================================================================

#[test]
fn tray_1001_open_and_1003_exit_and_window_closed() {
    let mut rig = TestRig::new();
    rig.controller.open_preferences();
    rig.controller.on_tray_command(1001);
    assert_eq!(rig.controller.take_effects(), vec![UiEffect::ShowAndActivateWindow]);
    assert_eq!(
        rig.controller.snapshot().dialog.as_ref().map(|d| d.kind),
        Some(DialogKind::Preferences),
        "1001 ShowAndActivateWindow does not close or replace an existing dialog"
    );

    // Fresh rig for clean 1001 check
    let mut rig2 = TestRig::new();
    rig2.controller.on_tray_command(1001);
    assert_eq!(rig2.controller.take_effects(), vec![UiEffect::ShowAndActivateWindow]);
    assert!(rig2.controller.snapshot().dialog.is_none(), "1001 must not open Preferences");

    rig2.controller.open_preferences();
    rig2.controller.on_tray_command(1003);
    assert_eq!(rig2.controller.take_effects(), vec![UiEffect::ExitApp]);
    let s = rig2.controller.snapshot();
    assert!(s.dialog.is_none() && !s.tray_can_toggle);

    // After exit (exiting=true) further interactions are ignored.
    rig2.controller.on_tray_command(1003);
    rig2.controller.on_tray_command(1001);
    rig2.controller.begin_apply();
    assert!(rig2.controller.take_effects().is_empty(), "no duplicate ExitApp or Show after exiting");
    assert!(rig2.controller.snapshot().dialog.is_none());

    // on_window_closed cancels test and prevents any late effects.
    let proxy = HangingProxy::start();
    let mut rig3 = TestRig::with_target(Some(target_with_timeout(8000)), None);
    rig3.start_hanging_http_test(&proxy);
    rig3.controller.on_window_closed();
    std::thread::sleep(Duration::from_millis(100));
    assert!(!rig3.controller.poll());
    assert!(!rig3.controller.snapshot().tray_can_toggle);
    assert!(rig3.controller.take_effects().is_empty());
}

#[test]
fn tray_gate_no_saved_config_and_dirty_draft_preserve_draft_and_show_window() {
    // Gate: no saved config
    let mut rig = TestRig::new();
    rig.controller.set_http_port("7888");
    let ep0 = rig.controller.snapshot().draft_epoch;
    rig.controller.on_tray_command(1002);
    let s = rig.controller.snapshot();
    assert_eq!(rig.controller.take_effects(), vec![UiEffect::ShowAndActivateWindow]);
    assert_eq!(s.status_text, "尚未保存配置：请先确认配置并点击「应用更改」后，再从托盘切换启停。");
    assert_eq!(s.status_tone, Tone::Warning);
    assert!(s.banner_open && s.banner_severity == Tone::Warning && s.banner_message == s.status_text);
    assert_eq!(s.draft.http_address.port, "7888", "draft not reset by tray refusal");
    assert_eq!(s.draft_epoch, ep0);
    assert_eq!(rig.env.mutations(), 0, "zero env writes on gate refusal");

    // Gate: draft differs from saved config
    let mut rig2 = TestRig::new();
    rig2.apply_default_and_own();
    let mutations_after_apply = rig2.env.mutations();
    let ep2 = rig2.controller.snapshot().draft_epoch;
    rig2.controller.set_http_port("7897");
    rig2.controller.take_effects();
    rig2.controller.on_tray_command(1002);
    let s2 = rig2.controller.snapshot();
    assert_eq!(rig2.controller.take_effects(), vec![UiEffect::ShowAndActivateWindow]);
    assert_eq!(
        s2.status_text,
        "草稿与已保存配置不同（含未保存修改或配置已外部变更），托盘切换已停用；请在主窗口应用或放弃更改。"
    );
    assert_eq!(s2.status_tone, Tone::Warning);
    assert!(!s2.banner_open, "draft-diff gate has withBanner=false and clean view has no banner");
    assert_eq!(s2.draft.http_address.port, "7897", "dirty draft preserved");
    assert_eq!(s2.draft_epoch, ep2);
    assert_eq!(rig2.env.mutations(), mutations_after_apply, "zero env writes");
    assert_eq!(s2.draft_epoch, ep2);
}

#[test]
fn tray_gate_config_corrupted_and_state_corrupted() {
    // config_corrupted
    let mut rig = TestRig::new();
    rig.apply_default_and_own();
    let m_before = rig.env.mutations();
    let ep = rig.controller.snapshot().draft_epoch;
    rig.files.put_raw(&rig.config_path(), "{ broken config");
    rig.controller.take_effects();
    rig.controller.on_tray_command(1002);
    let s = rig.controller.snapshot();
    assert_eq!(rig.controller.take_effects(), vec![UiEffect::ShowAndActivateWindow]);
    assert_eq!(s.status_text, "已保存配置文件损坏：请在主窗口查看提示并确认处理后再切换，托盘本次未做任何写入。");
    assert_eq!(s.status_tone, Tone::Error);
    assert!(s.banner_open && s.banner_severity == Tone::Error && s.banner_message == s.status_text);
    assert!(s.dialog.is_none());
    assert_eq!(s.draft_epoch, ep);
    assert_eq!(rig.env.mutations(), m_before);

    // state_corrupted
    let mut rig2 = TestRig::new();
    rig2.apply_default_and_own();
    let m2 = rig2.env.mutations();
    rig2.files.put_raw(&rig2.state_path(), "{ broken state");
    rig2.controller.take_effects();
    rig2.controller.on_tray_command(1002);
    let s2 = rig2.controller.snapshot();
    assert_eq!(rig2.controller.take_effects(), vec![UiEffect::ShowAndActivateWindow]);
    assert_eq!(s2.status_text, "环境状态异常：请先处理窗口上方提示后再切换。");
    assert_eq!(s2.status_tone, Tone::Error);
    assert!(s2.banner_open && s2.banner_severity == Tone::Error && s2.banner_message == s2.status_text);
    assert_eq!(rig2.env.mutations(), m2);
}

#[test]
fn tray_gate_needs_recovery_and_busy_dialog_ignore() {
    let mut rig = TestRig::new();
    induce_needs_recovery(&mut rig);
    rig.controller.discard(); // align draft to saved so draft is clean while needs_recovery remains
    let attempts_before = rig.env.attempts();
    rig.controller.take_effects();
    rig.controller.on_tray_command(1002);
    let s = rig.controller.snapshot();
    assert_eq!(rig.controller.take_effects(), vec![UiEffect::ShowAndActivateWindow]);
    assert_eq!(s.status_text, "存在未完成的更改：请先点击「立即恢复」完成回滚后再切换。");
    assert_eq!(s.status_tone, Tone::Warning);
    assert!(s.banner_open && s.banner_severity == Tone::Warning && s.banner_message == s.status_text);
    assert_eq!(rig.env.attempts(), attempts_before, "zero env write attempts on tray refusal");

    // Dialog open -> 1002 ignored entirely.
    let mut rig2 = TestRig::new();
    rig2.controller.open_preferences();
    let before = rig2.controller.snapshot();
    rig2.controller.on_tray_command(1002);
    assert!(rig2.controller.take_effects().is_empty());
    assert_eq!(rig2.controller.snapshot().status_text, before.status_text);
}

#[test]
fn tray_hidden_clean_toggle_success_stays_hidden_and_loads_draft() {
    let mut rig = TestRig::new();
    rig.apply_default_and_own(); // enabled=true saved
    let ep0 = rig.controller.snapshot().draft_epoch;
    rig.controller.on_window_hidden_to_tray();
    assert!(rig.controller.take_effects().is_empty());

    // Tray toggle -> disable proxy while hidden
    rig.controller.on_tray_command(1002);
    assert_no_show_effects(&rig.controller.take_effects());
    let s = rig.controller.snapshot();
    assert!(!s.draft.enabled, "LoadDraft aligned draft to disabled saved config");
    assert_eq!(s.draft, c_current_saved(&rig.controller));
    assert_eq!(s.draft_epoch, ep0 + 1, "tray success calls LoadDraft");
    assert_eq!(s.status_text, "已从托盘停用代理并保存");
    assert_eq!(s.status_tone, Tone::Success);
    assert!(!s.tray_enabled);
    assert!(s.tray_can_toggle);

    // Tray toggle again from hidden -> enable proxy while hidden
    rig.controller.on_tray_command(1002);
    assert_no_show_effects(&rig.controller.take_effects());
    let s = rig.controller.snapshot();
    assert!(s.draft.enabled);
    assert_eq!(s.draft_epoch, ep0 + 2);
    assert_eq!(s.status_text, "已从托盘启用代理并保存");
    assert_eq!(s.status_tone, Tone::Success);
    assert!(s.tray_enabled);
}

#[test]
fn tray_hidden_failure_restores_window_with_status_and_banner() {
    let mut rig = TestRig::new();
    // Save disabled config cleanly so tray toggle tries to enable.
    rig.controller.set_power(false);
    rig.controller.begin_apply();
    assert_eq!(rig.controller.snapshot().status_text, "已处理停用配置");
    assert!(!rig.controller.snapshot().tray_enabled);

    let http_before = rig.env.get("HTTP_PROXY");
    rig.controller.on_window_hidden_to_tray();
    rig.controller.take_effects();

    // Inject env write failure on first write -> apply fails (rolled back).
    rig.env.set_fail_budget(0);
    rig.controller.on_tray_command(1002);
    rig.env.set_fail_budget(-1);

    let eff = rig.controller.take_effects();
    assert!(eff.contains(&UiEffect::ShowAndActivateWindowIfHidden) || eff.contains(&UiEffect::ShowAndActivateWindow),
        "failure from hidden must surface main window: {eff:?}");
    let s = rig.controller.snapshot();
    assert!(s.status_text.starts_with("未生效：") || s.status_text.starts_with("失败"),
        "tray failure status text: starts with 未生效/失败, got len={}", s.status_text.len());
    assert!(s.status_tone == Tone::Error || s.status_tone == Tone::Warning);
    assert!(s.banner_open && (s.banner_severity == Tone::Error || s.banner_severity == Tone::Warning));
    assert_eq!(s.status_text, format!("{}：{}", s.status_text.split("：").next().unwrap_or(""), s.banner_message),
        "tray failure status = 未生效/失败 · 已回滚 + '：' + result.Message");
    assert_eq!(rig.env.get("HTTP_PROXY"), http_before, "failed tray toggle leaves env unchanged");
}

#[test]
fn tray_hidden_reload_saved_refreshes_baseline_no_spurious_concurrent_dialog() {
    let mut rig = TestRig::new();
    rig.apply_default_and_own(); // saved enabled=true, revision R, expected_revision R
    let saved_cfg = rig.controller.draft();

    // Another instance mutates state twice (ends up with identical config.json, higher revision).
    let engine2 = rig.make_second_engine();
    let mut tmp_cfg = saved_cfg.clone();
    tmp_cfg.http_address.port = "9933".to_string();
    assert!(engine2.apply(&tmp_cfg, ConflictMode::Fail, false, false, None).is_success());
    assert!(engine2.apply(&saved_cfg, ConflictMode::Fail, false, false, None).is_success());

    // Hide window; ToggleFromTray's ReloadSaved refreshes baseline to latest revision first.
    rig.controller.on_window_hidden_to_tray();
    assert!(rig.controller.take_effects().is_empty());

    rig.controller.on_tray_command(1002);
    assert_no_show_effects(&rig.controller.take_effects());
    let s = rig.controller.snapshot();
    assert!(s.dialog.is_none(), "ReloadSaved baseline sync means no spurious ConcurrentReload dialog");
    assert!(!s.draft.enabled, "tray toggle disabled cleanly while hidden");
    assert_eq!(s.status_text, "已从托盘停用代理并保存");
    assert_eq!(s.status_tone, Tone::Success);
}

#[test]
fn tray_availability_fallback_and_window_hidden_closes_dialogs_silently() {
    let proxy = HangingProxy::start();
    let mut rig = TestRig::with_target(Some(target_with_timeout(8000)), None);
    rig.start_hanging_http_test(&proxy);

    // Hidden to tray while test running and Preferences open -> cancel test clearResults, close dialogs, NO show effects.
    rig.controller.open_preferences();
    assert_eq!(rig.controller.snapshot().test_label, "取消测试");
    let draft_before = rig.controller.draft();
    rig.controller.on_window_hidden_to_tray();
    let s = rig.controller.snapshot();
    assert!(s.dialog.is_none());
    assert_eq!(s.test_label, "测试连接");
    assert_eq!(s.test_result_text, "测试已取消（草稿或状态已变更）。");
    assert!(!s.http_test_visible);
    assert_eq!(s.draft, draft_before);
    assert_no_show_effects(&rig.controller.take_effects());

    // Shell/tray icon lost while hidden -> must restore window with ShowAndActivateWindow.
    rig.controller.set_tray_available(false);
    let eff = rig.controller.take_effects();
    assert_eq!(eff, vec![UiEffect::ShowAndActivateWindow], "tray loss while hidden restores window");
    assert!(!rig.controller.snapshot().tray_available);

    // When window is visible, tray availability changes do not push show effects.
    rig.controller.set_tray_available(true);
    assert!(rig.controller.take_effects().is_empty());
    assert!(rig.controller.snapshot().tray_available);
    rig.controller.set_tray_available(false);
    assert!(rig.controller.take_effects().is_empty());
    assert!(!rig.controller.snapshot().tray_available);
}

#[test]
fn on_window_hidden_to_tray_with_pending_apply_dialog_cleans_silently() {
    let mut rig = make_owned_conflict_rig();
    rig.controller.begin_apply();
    assert_eq!(rig.controller.snapshot().dialog.as_ref().map(|d| d.kind), Some(DialogKind::ExternalConflict));
    rig.controller.take_effects();

    rig.controller.on_window_hidden_to_tray();
    let s = rig.controller.snapshot();
    assert!(s.dialog.is_none());
    assert!(s.tray_can_toggle, "busy must be released after silent pending cleanup");
    assert_no_show_effects(&rig.controller.take_effects());
    assert_eq!(s.draft.http_address.port, rig.controller.current_view().saved_config.http_address.port);

    // Can start a fresh apply immediately afterwards (proves busy was cleared).
    rig.controller.begin_apply();
    assert!(rig.controller.snapshot().dialog.is_some(), "pending/busy cleared so new apply works");
}

// ===========================================================================
// 10. Real disk + isolated registry roundtrip (strict isolation + RAII cleanup)
// ===========================================================================

#[test]
fn real_isolated_disk_registry_roundtrip_and_zero_real_hkcu_change() {
    let cleanup = IsolatedCleanupGuard::new("real");
    std::fs::create_dir_all(&cleanup.temp_dir).unwrap();
    let dir_str = cleanup.temp_dir.to_string_lossy().replace('/', "\\");
    let runtime = AppRuntimeOptions::resolve(Some(&dir_str), Some(&cleanup.env_sub_key()));
    assert!(runtime.configuration_error.is_none() && runtime.is_isolated);

    let engine = proxyenv_core::engine::build_engine_for_runtime(&runtime);
    let exe_path = PathBuf::from(format!(r"C:\ProxyEnv2.IsolatedTests\MockBin\{}\ProxyEnvReal.exe", cleanup.id));
    let startup = StartupRegistration::new(&runtime, Some(&exe_path));
    let mut c = Controller::new(runtime.clone(), engine, startup, None, None);

    // Real apply writes ONLY isolated registry subkey and isolated temp dir.
    c.begin_apply();
    assert_eq!(c.snapshot().status_text, "已应用并保存");
    assert!(cleanup.temp_dir.join("config.json").is_file());
    assert!(cleanup.temp_dir.join("state.json").is_file());

    let reg_store = RegistryEnvironmentStore::new(&runtime.env_sub_key).expect("isolated env store");
    let http_val = reg_store.read("HTTP_PROXY").unwrap();
    assert!(http_val.exists && http_val.value == "http://127.0.0.1:7890");

    // Isolated autostart writes ONLY Software\ProxyEnv2.IsolatedTests\<id>\Run\ProxyEnv2.
    c.on_auto_start_toggled(true);
    assert!(c.snapshot().auto_start_on);
    let run_vals = snapshot_key_raw(&cleanup.run_sub_key());
    assert_eq!(run_vals.len(), 1);
    assert_eq!(run_vals[0].0, "PROXYENV2");
    c.on_auto_start_toggled(false);
    assert!(!c.snapshot().auto_start_on);

    drop(c);
    // Drop guard deletes isolated registry tree & isolated temp dir and verifies real HKCU\Environment + Run unchanged.
    cleanup.assert_real_untouched();
}


#[test]
fn tray_open_and_availability_preserve_status_text_without_refresh() {
    let mut rig = TestRig::new();
    rig.apply_default_and_own();
    rig.controller.on_window_hidden_to_tray();
    let _ = rig.controller.take_effects();
    rig.controller.on_tray_command(1002); // disable hidden
    let _ = rig.controller.take_effects();
    rig.controller.on_tray_command(1002); // enable hidden
    let _ = rig.controller.take_effects();
    assert_eq!(rig.controller.snapshot().status_text, "已从托盘启用代理并保存");

    // C# OpenFromTray -> ShowAndActivateWindow does NOT call Refresh(): Status must survive.
    rig.controller.on_tray_command(1001);
    assert_eq!(rig.controller.take_effects(), vec![UiEffect::ShowAndActivateWindow]);
    let s = rig.controller.snapshot();
    assert!(s.power_on);
    assert_eq!(s.status_text, "已从托盘启用代理并保存");
    assert_eq!(s.status_tone, Tone::Success);

    // C# OnTrayAvailabilityChanged -> SyncTrayState only: also must not wipe Status.
    rig.controller.set_tray_available(false);
    assert!(rig.controller.take_effects().is_empty());
    assert_eq!(rig.controller.snapshot().status_text, "已从托盘启用代理并保存");
    rig.controller.set_tray_available(true);
    assert_eq!(rig.controller.snapshot().status_text, "已从托盘启用代理并保存");
}