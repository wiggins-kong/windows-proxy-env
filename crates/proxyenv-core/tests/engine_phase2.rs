//! Port of `tests/ProxyEnv.Phase2.Check.cs` scenarios 1-16 to Rust.
//! Scenarios 1-9, 12-16 run on in-memory mock EnvironmentStore/FileStore/Protector/Broadcaster
//! (with failure injection, delays and AfterMutate hooks mirroring Phase2.Check.cs lines 22-199).
//! Scenario 10 uses real RegistryEnvironmentStore + PhysicalFileStore + DpapiProtector on an isolated
//! HKCU subkey and a <TEMP>\ProxyEnv2.IsolatedTests child directory, with RAII cleanup and snapshots
//! proving real HKCU\Environment and Run keys remain unchanged.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use proxyenv_core::engine::build_engine_for_runtime;
use proxyenv_core::{
    AppRuntimeOptions, ApplyResult, ApplyStatus, ConflictMode, ConflictToken, DpapiProtector,
    Endpoint, EngineOptions, EnvironmentBroadcaster, EnvironmentStore, EnvValue, EnvValueKind,
    FileStore, LockedEnvironmentStore, LockedFileStore, NullEnvironmentBroadcaster, PhysicalFileStore,
    ProxyConfig, ProxyEngine, Protector, RegistryEnvironmentStore, SecretMask, PROXY_NAMES,
};
use sha2::{Digest, Sha256};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS,
    WAIT_ABANDONED, WAIT_OBJECT_0,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegEnumValueW, RegOpenKeyExW, RegQueryValueExW,
    RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_DWORD, REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE, REG_SZ,
    REG_VALUE_TYPE,
};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};

// ---------------------------------------------------------------------------
// Test doubles (1:1 ports of Phase2.Check.cs mocks)
// ---------------------------------------------------------------------------

type FailWriteFn = dyn Fn(&str, &EnvValue) -> bool + Send + Sync;
type FailDeleteFn = dyn Fn(&str) -> bool + Send + Sync;
type AfterMutateFn = dyn Fn(&str, &EnvValue) + Send + Sync;

#[derive(Default)]
struct EnvHooks {
    fail_on_write: Option<Arc<FailWriteFn>>,
    fail_on_delete: Option<Arc<FailDeleteFn>>,
    after_mutate: Option<Arc<AfterMutateFn>>,
}

struct EnvState {
    values: HashMap<String, (String, EnvValue)>,
    write_count_by_name: HashMap<String, i32>,
    delete_count_by_name: HashMap<String, i32>,
    write_calls: i32,
    delete_calls: i32,
}

#[derive(Clone)]
struct MemoryEnvStore {
    inner: Arc<Mutex<EnvState>>,
    hooks: Arc<Mutex<EnvHooks>>,
    write_delay_ms: Arc<AtomicU64>,
    active_mutations: Arc<AtomicI32>,
    max_active_mutations: Arc<AtomicI32>,
}

struct ActiveGuard<'a>(&'a AtomicI32);
impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl MemoryEnvStore {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(EnvState {
                values: HashMap::new(),
                write_count_by_name: HashMap::new(),
                delete_count_by_name: HashMap::new(),
                write_calls: 0,
                delete_calls: 0,
            })),
            hooks: Arc::new(Mutex::new(EnvHooks::default())),
            write_delay_ms: Arc::new(AtomicU64::new(0)),
            active_mutations: Arc::new(AtomicI32::new(0)),
            max_active_mutations: Arc::new(AtomicI32::new(0)),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, EnvState> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn seed(&self, name: &str, value: EnvValue) {
        let mut s = self.lock_state();
        let key = name.to_ascii_lowercase();
        let actual = s
            .values
            .get(&key)
            .map(|(a, _)| a.clone())
            .unwrap_or_else(|| name.to_string());
        s.values.insert(key, (actual, value));
    }

    fn total_mutations(&self) -> i32 {
        let s = self.lock_state();
        s.write_calls + s.delete_calls
    }

    fn write_count(&self, name: &str) -> i32 {
        self.lock_state()
            .write_count_by_name
            .get(&name.to_ascii_lowercase())
            .copied()
            .unwrap_or(0)
    }

    fn delete_count(&self, name: &str) -> i32 {
        self.lock_state()
            .delete_count_by_name
            .get(&name.to_ascii_lowercase())
            .copied()
            .unwrap_or(0)
    }

    fn max_active_mutations(&self) -> i32 {
        self.max_active_mutations.load(Ordering::SeqCst)
    }

    fn snapshot_all(&self) -> HashMap<String, EnvValue> {
        self.lock_state()
            .values
            .values()
            .map(|(actual, v)| (actual.clone(), v.clone()))
            .collect()
    }

    fn set_write_delay_ms(&self, ms: u64) {
        self.write_delay_ms.store(ms, Ordering::SeqCst);
    }

    fn set_fail_on_write<F>(&self, f: F)
    where
        F: Fn(&str, &EnvValue) -> bool + Send + Sync + 'static,
    {
        self.hooks.lock().unwrap_or_else(|e| e.into_inner()).fail_on_write = Some(Arc::new(f));
    }

    fn clear_fail_on_write(&self) {
        self.hooks.lock().unwrap_or_else(|e| e.into_inner()).fail_on_write = None;
    }

    fn set_fail_on_delete<F>(&self, f: F)
    where
        F: Fn(&str) -> bool + Send + Sync + 'static,
    {
        self.hooks.lock().unwrap_or_else(|e| e.into_inner()).fail_on_delete = Some(Arc::new(f));
    }

    fn clear_fail_on_delete(&self) {
        self.hooks.lock().unwrap_or_else(|e| e.into_inner()).fail_on_delete = None;
    }

    fn set_after_mutate<F>(&self, f: F)
    where
        F: Fn(&str, &EnvValue) + Send + Sync + 'static,
    {
        self.hooks.lock().unwrap_or_else(|e| e.into_inner()).after_mutate = Some(Arc::new(f));
    }

    fn clear_after_mutate(&self) {
        self.hooks.lock().unwrap_or_else(|e| e.into_inner()).after_mutate = None;
    }

    fn write_value(&self, name: &str, value: &str, kind: EnvValueKind) {
        EnvironmentStore::write(self, name, value, kind).unwrap();
    }

    fn delete_value(&self, name: &str) {
        EnvironmentStore::delete(self, name).unwrap();
    }
}

impl EnvironmentStore for MemoryEnvStore {
    fn read(&self, name: &str) -> io::Result<EnvValue> {
        Ok(self
            .lock_state()
            .values
            .get(&name.to_ascii_lowercase())
            .map(|(_, v)| v.clone())
            .unwrap_or_else(EnvValue::missing))
    }

    fn write(&self, name: &str, value: &str, kind: EnvValueKind) -> io::Result<()> {
        let attempted = EnvValue::of(value, kind);
        let active = self.active_mutations.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active_mutations.fetch_max(active, Ordering::SeqCst);
        let _guard = ActiveGuard(&self.active_mutations);

        let delay = self.write_delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            std::thread::sleep(Duration::from_millis(delay));
        }
        let fail_hook = self
            .hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fail_on_write
            .clone();
        if let Some(cb) = fail_hook {
            if cb(name, &attempted) {
                return Err(io::Error::other(
                    "simulated write failure containing http://u:InjectedDiskPass_555@h",
                ));
            }
        }

        {
            let mut s = self.lock_state();
            let key = name.to_ascii_lowercase();
            let actual = s
                .values
                .get(&key)
                .map(|(a, _)| a.clone())
                .unwrap_or_else(|| name.to_string());
            s.values.insert(key.clone(), (actual, attempted.clone()));
            *s.write_count_by_name.entry(key).or_insert(0) += 1;
            s.write_calls += 1;
        }
        let after = self
            .hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .after_mutate
            .clone();
        if let Some(cb) = after {
            cb(name, &attempted);
        }
        Ok(())
    }

    fn delete(&self, name: &str) -> io::Result<()> {
        let active = self.active_mutations.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active_mutations.fetch_max(active, Ordering::SeqCst);
        let _guard = ActiveGuard(&self.active_mutations);

        let delay = self.write_delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            std::thread::sleep(Duration::from_millis(delay));
        }
        let fail_hook = self
            .hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fail_on_delete
            .clone();
        if let Some(cb) = fail_hook {
            if cb(name) {
                return Err(io::Error::other("delete blocked SecretDelete_777"));
            }
        }

        {
            let mut s = self.lock_state();
            let key = name.to_ascii_lowercase();
            s.values.remove(&key);
            *s.delete_count_by_name.entry(key).or_insert(0) += 1;
            s.delete_calls += 1;
        }
        let after = self
            .hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .after_mutate
            .clone();
        if let Some(cb) = after {
            cb(name, &EnvValue::missing());
        }
        Ok(())
    }
}

#[derive(Clone, Default)]
struct RecordingBroadcaster {
    count: Arc<AtomicI32>,
}

impl RecordingBroadcaster {
    fn count(&self) -> i32 {
        self.count.load(Ordering::SeqCst)
    }
}

impl EnvironmentBroadcaster for RecordingBroadcaster {
    fn broadcast(&self) {
        self.count.fetch_add(1, Ordering::SeqCst);
    }
}

/// Reversible, tamper-evident stand-in for DPAPI so memory-mock engine tests do not touch real DPAPI.
/// Ciphertext is Base64 and never contains plaintext secrets; corrupted ciphertext fails authentication.
#[derive(Clone, Default)]
struct MockProtector;

impl MockProtector {
    fn mask_byte(i: usize) -> u8 {
        (0xA5usize.wrapping_add(i * 37)) as u8
    }

    fn mac(plain: &[u8]) -> [u8; 8] {
        let mut h = Sha256::new();
        h.update(b"ProxyEnvMockProtector.v1|");
        h.update(plain);
        let d = h.finalize();
        d[..8].try_into().unwrap()
    }
}

impl Protector for MockProtector {
    fn protect(&self, plaintext: &str) -> io::Result<String> {
        let p = plaintext.as_bytes();
        let mut raw = Vec::with_capacity(16 + p.len());
        raw.extend_from_slice(b"PM01");
        raw.extend_from_slice(&(p.len() as u32).to_le_bytes());
        for (i, b) in p.iter().enumerate() {
            raw.push(b ^ Self::mask_byte(i));
        }
        raw.extend_from_slice(&Self::mac(p));
        Ok(B64.encode(raw))
    }

    fn unprotect(&self, ciphertext_base64: &str) -> io::Result<String> {
        let raw = B64
            .decode(ciphertext_base64)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad base64"))?;
        if raw.len() < 16 || &raw[..4] != b"PM01" {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad magic"));
        }
        let len = u32::from_le_bytes(raw[4..8].try_into().unwrap()) as usize;
        if raw.len() != 16 + len {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad length"));
        }
        let plain: Vec<u8> = raw[8..8 + len]
            .iter()
            .enumerate()
            .map(|(i, b)| b ^ Self::mask_byte(i))
            .collect();
        if Self::mac(&plain)[..] != raw[8 + len..16 + len] {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad mac"));
        }
        String::from_utf8(plain)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad utf8"))
    }
}

type FailWriteAtomicFn = dyn Fn(&Path, usize) -> bool + Send + Sync;
type FailWriteContentFn = dyn Fn(&Path, &str, usize) -> bool + Send + Sync;
type FailMoveFn = dyn Fn(&Path, &Path) -> bool + Send + Sync;
type AfterMoveFn = dyn Fn(&Path, &Path) -> bool + Send + Sync;

#[derive(Default)]
struct FileHooks {
    fail_on_write_atomic: Option<Arc<FailWriteAtomicFn>>,
    fail_on_write_content: Option<Arc<FailWriteContentFn>>,
    fail_on_move: Option<Arc<FailMoveFn>>,
    after_move: Option<Arc<AfterMoveFn>>,
}

#[derive(Default)]
struct FileState {
    files: BTreeMap<String, (PathBuf, String)>,
    attempts: HashMap<String, usize>,
    written_paths: Vec<PathBuf>,
}

#[derive(Clone, Default)]
struct FaultFileStore {
    state: Arc<Mutex<FileState>>,
    hooks: Arc<Mutex<FileHooks>>,
    state_write_deny_at: Arc<std::sync::atomic::AtomicUsize>,
    state_write_counter: Arc<std::sync::atomic::AtomicUsize>,
}

fn norm_path_key(path: &Path) -> String {
    path.to_string_lossy().replace('/', "\\").to_lowercase()
}

impl FaultFileStore {
    fn lock_state(&self) -> std::sync::MutexGuard<'_, FileState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn exists_path(&self, path: &Path) -> bool {
        self.lock_state().files.contains_key(&norm_path_key(path))
    }

    fn read_text(&self, path: &Path) -> String {
        self.lock_state()
            .files
            .get(&norm_path_key(path))
            .map(|(_, c)| c.clone())
            .unwrap_or_else(|| panic!("test expected mock file to exist: {}", path.display()))
    }

    /// Direct test-side write bypassing engine `write_atomic` counters (like `File.WriteAllText`).
    fn put_raw(&self, path: &Path, content: &str) {
        self.lock_state()
            .files
            .insert(norm_path_key(path), (path.to_path_buf(), content.to_string()));
    }

    fn written_paths(&self) -> Vec<PathBuf> {
        self.lock_state().written_paths.clone()
    }

    fn clear_written_paths(&self) {
        self.lock_state().written_paths.clear();
    }

    fn matching_files(&self, dir: &Path, prefix: &str, suffix: &str) -> Vec<PathBuf> {
        let dir_prefix = norm_path_key(dir) + "\\";
        let mut out: Vec<PathBuf> = self
            .lock_state()
            .files
            .iter()
            .filter(|(k, (p, _))| {
                k.starts_with(&dir_prefix)
                    && !k[dir_prefix.len()..].contains('\\')
                    && p.file_name()
                        .map(|n| {
                            let s = n.to_string_lossy();
                            s.starts_with(prefix) && s.ends_with(suffix)
                        })
                        .unwrap_or(false)
            })
            .map(|(_, (p, _))| p.clone())
            .collect();
        out.sort();
        out
    }

    fn dir_exists(&self, dir: &Path) -> bool {
        let prefix = norm_path_key(dir) + "\\";
        self.lock_state().files.keys().any(|k| k.starts_with(&prefix))
    }

    fn set_fail_on_write_atomic<F>(&self, f: F)
    where
        F: Fn(&Path, usize) -> bool + Send + Sync + 'static,
    {
        self.hooks.lock().unwrap_or_else(|e| e.into_inner()).fail_on_write_atomic = Some(Arc::new(f));
    }

    fn clear_fail_on_write_atomic(&self) {
        self.hooks.lock().unwrap_or_else(|e| e.into_inner()).fail_on_write_atomic = None;
    }

    fn set_fail_on_write_content<F>(&self, f: F)
    where
        F: Fn(&Path, &str, usize) -> bool + Send + Sync + 'static,
    {
        self.hooks.lock().unwrap_or_else(|e| e.into_inner()).fail_on_write_content = Some(Arc::new(f));
    }

    fn clear_fail_on_write_content(&self) {
        self.hooks.lock().unwrap_or_else(|e| e.into_inner()).fail_on_write_content = None;
    }

    fn set_fail_on_move<F>(&self, f: F)
    where
        F: Fn(&Path, &Path) -> bool + Send + Sync + 'static,
    {
        self.hooks.lock().unwrap_or_else(|e| e.into_inner()).fail_on_move = Some(Arc::new(f));
    }

    fn set_after_move<F>(&self, f: F)
    where
        F: Fn(&Path, &Path) -> bool + Send + Sync + 'static,
    {
        self.hooks.lock().unwrap_or_else(|e| e.into_inner()).after_move = Some(Arc::new(f));
    }

    fn set_state_write_deny_at(&self, nth_state_write: usize) {
        self.state_write_counter.store(0, Ordering::SeqCst);
        self.state_write_deny_at.store(nth_state_write, Ordering::SeqCst);
    }
}

impl FileStore for FaultFileStore {
    fn exists(&self, path: &Path) -> bool {
        self.exists_path(path)
    }

    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        self.lock_state()
            .files
            .get(&norm_path_key(path))
            .map(|(_, c)| c.clone())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "file not found"))
    }

    fn write_atomic(&self, path: &Path, content: &str) -> io::Result<()> {
        let deny_at = self.state_write_deny_at.load(Ordering::SeqCst);
        if deny_at != 0 && path.file_name().is_some_and(|n| n == "state.json") {
            let n = self.state_write_counter.fetch_add(1, Ordering::SeqCst) + 1;
            if n as usize == deny_at {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "mock access denied detail secret=AccessDeniedSecret_1",
                ));
            }
        }
        let key = norm_path_key(path);
        let attempt = {
            let mut s = self.lock_state();
            let n = s.attempts.get(&key).copied().unwrap_or(0) + 1;
            s.attempts.insert(key.clone(), n);
            n
        };
        let (fail_a, fail_c) = {
            let h = self.hooks.lock().unwrap_or_else(|e| e.into_inner());
            (h.fail_on_write_atomic.clone(), h.fail_on_write_content.clone())
        };
        if let Some(cb) = &fail_c {
            if cb(path, content, attempt) {
                return Err(io::Error::other("injected content write failure secret=ShouldNeverAppear"));
            }
        }
        if let Some(cb) = &fail_a {
            if cb(path, attempt) {
                return Err(io::Error::other("injected write failure secret=DiskFullSecret_123"));
            }
        }
        let mut s = self.lock_state();
        s.files.insert(key, (path.to_path_buf(), content.to_string()));
        s.written_paths.push(path.to_path_buf());
        Ok(())
    }

    fn delete(&self, path: &Path) -> io::Result<()> {
        self.lock_state().files.remove(&norm_path_key(path));
        Ok(())
    }

    fn move_file(&self, source: &Path, dest: &Path) -> io::Result<()> {
        let before = self
            .hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fail_on_move
            .clone();
        if let Some(cb) = before {
            if cb(source, dest) {
                return Err(io::Error::other("move blocked"));
            }
        }
        {
            let mut s = self.lock_state();
            let sk = norm_path_key(source);
            let dk = norm_path_key(dest);
            if !s.files.contains_key(&sk) {
                return Err(io::Error::new(io::ErrorKind::NotFound, "move source missing"));
            }
            if s.files.contains_key(&dk) {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, "move dest exists"));
            }
            let entry = s.files.remove(&sk).unwrap();
            s.files.insert(dk, (dest.to_path_buf(), entry.1));
        }
        let after = self
            .hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .after_move
            .clone();
        if let Some(cb) = after {
            if cb(source, dest) {
                return Err(io::Error::other("throw after move completed"));
            }
        }
        Ok(())
    }
}

static UNIQUE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_tag() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let n = UNIQUE_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{:x}{:x}{:x}", std::process::id(), nanos & 0xffffffff, n)
}

struct World {
    data_dir: PathBuf,
    env: MemoryEnvStore,
    broadcast: RecordingBroadcaster,
    files: FaultFileStore,
    protector: MockProtector,
    engine: Option<ProxyEngine>,
}

impl World {
    fn new() -> Self {
        Self::with_options(EngineOptions::default())
    }

    fn with_options(options: EngineOptions) -> Self {
        Self::build(options, "Environment")
    }

    fn build(options: EngineOptions, env_sub_key: &str) -> Self {
        let data_dir = PathBuf::from(format!("C:\\ProxyEnvUnitTests\\{}", unique_tag()));
        let mut w = Self {
            data_dir,
            env: MemoryEnvStore::new(),
            broadcast: RecordingBroadcaster::default(),
            files: FaultFileStore::default(),
            protector: MockProtector,
            engine: None,
        };
        w.engine = Some(w.make_engine(env_sub_key, options));
        w
    }

    fn make_engine(&self, env_sub_key: &str, options: EngineOptions) -> ProxyEngine {
        ProxyEngine::new(
            Box::new(self.env.clone()),
            Box::new(self.broadcast.clone()),
            Box::new(self.protector.clone()),
            Box::new(self.files.clone()),
            self.data_dir.clone(),
            env_sub_key,
            options,
        )
    }

    fn e(&self) -> &ProxyEngine {
        self.engine.as_ref().unwrap()
    }

    fn recreate_engine(&mut self) {
        self.engine = None; // drop (Dispose) old engine first
        self.engine = Some(self.make_engine("Environment", EngineOptions::default()));
    }

    fn config_path(&self) -> PathBuf {
        self.data_dir.join("config.json")
    }

    fn state_path(&self) -> PathBuf {
        self.data_dir.join("state.json")
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.engine = None;
    }
}

fn base_config() -> ProxyConfig {
    ProxyConfig::initial()
}

fn cfg_mod(base: &ProxyConfig, f: impl FnOnce(&mut ProxyConfig)) -> ProxyConfig {
    let mut c = base.clone();
    f(&mut c);
    c
}

fn ev(value: &str) -> EnvValue {
    EnvValue::of(value, EnvValueKind::String)
}

fn ev_kind(value: &str, kind: EnvValueKind) -> EnvValue {
    EnvValue::of(value, kind)
}

fn ev_other(label: &str) -> EnvValue {
    EnvValue::with_other_kind(true, "", EnvValueKind::Other, Some(label))
}

fn apply_default(e: &ProxyEngine, draft: &ProxyConfig) -> ApplyResult {
    e.apply(draft, ConflictMode::Fail, false, false, None)
}

fn apply_confirmed(
    engine: &ProxyEngine,
    draft: &ProxyConfig,
    mode: ConflictMode,
    confirm_config_backup: bool,
) -> ApplyResult {
    if mode == ConflictMode::Fail {
        return engine.apply(draft, ConflictMode::Fail, confirm_config_backup, false, None);
    }
    let prompt = engine.apply(draft, ConflictMode::Fail, confirm_config_backup, false, None);
    engine.apply(
        draft,
        mode,
        confirm_config_backup,
        false,
        prompt.token.as_ref(),
    )
}

fn row<'a>(view: &'a proxyenv_core::EngineView, name: &str) -> &'a proxyenv_core::VariableView {
    view.variables
        .iter()
        .find(|v| v.name == name)
        .unwrap_or_else(|| panic!("missing variable row {name}"))
}

fn assert_config_eq(actual: &ProxyConfig, expected: &ProxyConfig, what: &str) {
    // Never Debug-print ProxyConfig (would expose username/password fields on failure).
    assert!(actual == expected, "config mismatch in {what}: {actual}");
}

fn env_read(e: &dyn EnvironmentStore, name: &str) -> EnvValue {
    e.read(name).unwrap()
}

// ---------------------------------------------------------------------------
// Win32 registry helpers (read-only on real keys; isolated keys for writes)
// ---------------------------------------------------------------------------

struct RegKey(HKEY);
impl Drop for RegKey {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn open_key(subkey: &str, access: windows::Win32::System::Registry::REG_SAM_FLAGS, create: bool) -> Option<RegKey> {
    let w = wide(subkey);
    let mut h = HKEY(std::ptr::null_mut());
    unsafe {
        let err = if create {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(w.as_ptr()),
                None,
                None,
                REG_OPTION_NON_VOLATILE,
                access,
                None,
                &mut h,
                None,
            )
        } else {
            RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(w.as_ptr()), None, access, &mut h)
        };
        if err != ERROR_SUCCESS {
            return None;
        }
    }
    Some(RegKey(h))
}

fn set_reg_string(subkey: &str, name: &str, value: &str, expand: bool) {
    let key = open_key(subkey, KEY_WRITE, true).expect("create/open isolated key failed");
    let name_w = wide(name);
    let val_w = wide(value);
    let bytes: &[u8] = unsafe {
        std::slice::from_raw_parts(val_w.as_ptr() as *const u8, val_w.len() * 2)
    };
    let kind = if expand { REG_EXPAND_SZ } else { REG_SZ };
    let err = unsafe { RegSetValueExW(key.0, PCWSTR(name_w.as_ptr()), None, kind, Some(bytes)) };
    assert_eq!(err, ERROR_SUCCESS, "RegSetValueExW failed");
}

fn set_reg_dword(subkey: &str, name: &str, value: u32) {
    let key = open_key(subkey, KEY_WRITE, true).expect("create/open isolated key failed");
    let name_w = wide(name);
    let bytes = value.to_le_bytes();
    let err = unsafe { RegSetValueExW(key.0, PCWSTR(name_w.as_ptr()), None, REG_DWORD, Some(&bytes)) };
    assert_eq!(err, ERROR_SUCCESS);
}

fn enum_value_names(subkey: &str) -> Vec<String> {
    let Some(key) = open_key(subkey, KEY_READ, false) else { return Vec::new() };
    let mut out = Vec::new();
    for index in 0..10000u32 {
        let mut name_buf = vec![0u16; 1024];
        let mut name_len = name_buf.len() as u32;
        let err = unsafe {
            RegEnumValueW(
                key.0,
                index,
                Some(PWSTR(name_buf.as_mut_ptr())),
                &mut name_len,
                None,
                None,
                None,
                None,
            )
        };
        if err == ERROR_NO_MORE_ITEMS {
            break;
        }
        if err != ERROR_SUCCESS {
            break;
        }
        out.push(String::from_utf16_lossy(&name_buf[..name_len as usize]));
    }
    out
}

fn snapshot_key_raw(subkey: &str) -> Vec<(String, u32, Vec<u8>)> {
    let Some(key) = open_key(subkey, KEY_READ, false) else { return Vec::new() };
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
        snapshot_key_raw("Software\\Microsoft\\Windows\\CurrentVersion\\Run"),
    )
}

struct IsolatedRegDirGuard {
    root_subkey: String,
    env_subkey: String,
    data_dir: PathBuf,
    real_before: (Vec<(String, u32, Vec<u8>)>, Vec<(String, u32, Vec<u8>)>),
}

impl IsolatedRegDirGuard {
    fn new(tag: &str) -> Self {
        let id = format!("t2{tag}-{}-{}", std::process::id(), unique_tag());
        let root_subkey = format!("Software\\ProxyEnv2.IsolatedTests\\{id}");
        let env_subkey = format!("{root_subkey}\\Environment");
        let data_dir = std::env::temp_dir().join("ProxyEnv2.IsolatedTests").join(&id);
        let real_before = real_env_and_run_fingerprint();
        let guard = Self { root_subkey, env_subkey, data_dir, real_before };
        // Perform IO after constructing guard so panic unwinding still runs Drop cleanup.
        std::fs::create_dir_all(guard.data_dir.parent().unwrap()).expect("create isolated root parent");
        std::fs::create_dir_all(&guard.data_dir).expect("create isolated data dir");
        let _ = open_key(&guard.env_subkey, KEY_WRITE, true).expect("create isolated env subkey");
        guard
    }

    fn verify_real_untouched(&self) {
        let after = real_env_and_run_fingerprint();
        assert!(self.real_before.0 == after.0, "real HKCU\\Environment changed!");
        assert!(self.real_before.1 == after.1, "real Run key changed!");
    }
}

impl Drop for IsolatedRegDirGuard {
    fn drop(&mut self) {
        // Delete ONLY our own instance subkey tree — never the parent IsolatedTests key.
        let w = wide(&self.root_subkey);
        unsafe {
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(w.as_ptr()));
        }
        let _ = std::fs::remove_dir_all(&self.data_dir);
        if !std::thread::panicking() {
            let after = real_env_and_run_fingerprint();
            assert!(self.real_before.0 == after.0, "real HKCU\\Environment changed (Drop)");
            assert!(self.real_before.1 == after.1, "real Run key changed (Drop)");
        }
    }
}

// ---------------------------------------------------------------------------
// Phase 2 Scenarios 1-8
// ---------------------------------------------------------------------------

/// Phase 2.1: Startup has zero env/file writes, defaults, masked external view.
#[test]
fn scenario_01_startup_has_zero_writes() {
    let mut w = World::new();
    w.env.seed(
        "HTTP_PROXY",
        ev("http://ExternalUser_aaa111:ExtPass_77aa88@external.invalid:3128"),
    );
    w.env.seed("NO_PROXY", ev(""));
    w.env.seed("PATH", ev("C:\\Sentinel"));

    // Decoy legacy config outside our independent data directory must never be read or touched.
    let legacy_dir = PathBuf::from(format!("C:\\LegacyRoamingProxyEnv\\{}", unique_tag()));
    let legacy_file = legacy_dir.join("config.json");
    w.files.put_raw(&legacy_file, "{\"host\":\"legacy-should-never-load\"}");
    let legacy_before = w.files.read_text(&legacy_file);

    assert!(!w.data_dir.exists(), "data dir absent on real FS before startup");
    let view = w.e().refresh(None);
    assert!(!w.files.dir_exists(&w.data_dir), "startup must not create data dir or files");
    assert_eq!(w.env.total_mutations(), 0, "startup env writes/deletes must be 0");
    assert_eq!(w.files.written_paths().len(), 0, "startup file writes must be 0");
    assert_eq!(w.broadcast.count(), 0, "startup broadcast must be 0");
    assert!(view.saved_config == ProxyConfig::initial() && !view.has_saved_config, "first launch uses default config");
    assert_eq!(view.saved_config.http_address.host, "127.0.0.1");

    let http_row = row(&view, "HTTP_PROXY");
    assert!(http_row.current_display.contains("external.invalid:3128"));
    assert!(!http_row.current_display.contains("ExternalUser_aaa111"));
    assert!(!http_row.current_display.contains("ExtPass_77aa88"));
    assert!(http_row.current_display.contains("••••@"), "userinfo replaced by mask marker");
    assert_eq!(row(&view, "NO_PROXY").current_display, "（空值）");
    assert_eq!(row(&view, "HTTPS_PROXY").current_display, "未设置");
    assert!(!row(&view, "HTTP_PROXY").externally_changed);

    assert!(apply_default(w.e(), &base_config()).is_success(), "baseline apply");
    let mutations_before = w.env.total_mutations();
    let broadcasts_before = w.broadcast.count();
    w.files.clear_written_paths();
    w.recreate_engine();
    let restart_view = w.e().refresh(None);
    assert!(restart_view.has_saved_config);
    assert_config_eq(&restart_view.saved_config, &base_config(), "restart loads saved config");
    assert_eq!(w.env.total_mutations(), mutations_before, "restart startup performs no env writes");
    assert_eq!(w.files.written_paths().len(), 0, "restart startup performs no file writes");
    assert_eq!(w.broadcast.count(), broadcasts_before, "restart startup performs no broadcast");
    assert_eq!(w.files.read_text(&legacy_file), legacy_before, "legacy config never read or modified");
    let def_dir = AppRuntimeOptions::default_data_dir();
    assert!(def_dir.to_string_lossy().ends_with("ProxyEnv2"));
    let roaming = std::env::var("APPDATA").unwrap_or_default();
    assert!(!def_dir.to_string_lossy().starts_with(&roaming), "default path is LocalAppData, not Roaming");
}

/// Phase 2.2: Save, restart restore, draft vs saved separation.
#[test]
fn scenario_02_save_restart_and_recovery() {
    let mut w = World::new();
    let c1 = ProxyConfig {
        enabled: true,
        http: true,
        http_address: Endpoint::new("proxy.example.com", "8080"),
        socks: true,
        scheme: "socks5".to_string(),
        reuse: false,
        socks_address: Endpoint::new("socks.example.com", "1080"),
        bypass: "localhost,10.0.0.1".to_string(),
        auth: true,
        username: "AuthUser_9f8e7d".to_string(),
        password: "AuthPass_1a2b3c中文:@/".to_string(),
        theme: "dark".to_string(),
    };

    let r1 = apply_default(w.e(), &c1);
    assert!(r1.is_success(), "apply c1 success: {}", r1.message);
    assert_config_eq(&w.e().refresh(None).saved_config, &c1, "saved config matches applied config immediately");

    let mutations = w.env.total_mutations();
    w.recreate_engine();
    let view2 = w.e().refresh(None);
    assert!(view2.has_saved_config);
    assert_config_eq(&view2.saved_config, &c1, "restart restores full saved config incl. credentials and theme");
    assert!(view2.saved_config.username == c1.username && view2.saved_config.password == c1.password);
    assert_eq!(w.env.total_mutations(), mutations, "restart does not rewrite env");

    let unsaved = cfg_mod(&c1, |c| c.http_address = Endpoint::new("draft-only.local", "9999"));
    let view_draft = w.e().refresh(Some(&unsaved));
    assert_config_eq(&view_draft.saved_config, &c1, "Refresh(draft) keeps saved config separate from draft");
    assert_config_eq(&w.e().get_saved_or_default(), &c1, "Discard source (saved on disk) unchanged by draft edits");
    assert_eq!(w.env.total_mutations(), mutations, "draft edit without Apply does not write env");

    let dis = cfg_mod(&c1, |c| c.enabled = false);
    assert!(apply_default(w.e(), &dis).is_success(), "disable success");
    w.recreate_engine();
    let after_disable = w.e().refresh(None);
    assert!(!after_disable.saved_config.enabled);
    assert_eq!(after_disable.saved_config.http_address.port, "8080");
    assert!(after_disable.saved_config.username == c1.username);
}

/// Phase 2.3: Four-variable write, diff-only update, disable restore.
#[test]
fn scenario_03_four_variables_write_diff_only_disable() {
    let w = World::new();
    w.env.seed("NO_PROXY", ev("localhost"));
    w.env.seed("PATH", ev("C:\\Keep"));

    let c = base_config();
    let r = apply_default(w.e(), &c);
    assert!(r.is_success() && r.env_mutations == 4, "initial enable writes 4 variables");
    assert_eq!(env_read(&w.env, "HTTP_PROXY"), ev("http://127.0.0.1:7890"));
    assert_eq!(env_read(&w.env, "HTTPS_PROXY"), ev("http://127.0.0.1:7890"));
    assert_eq!(env_read(&w.env, "ALL_PROXY"), ev("socks5h://127.0.0.1:7890"));
    assert_eq!(env_read(&w.env, "NO_PROXY"), ev("localhost,127.0.0.1"));
    assert_eq!(env_read(&w.env, "PATH"), ev("C:\\Keep"));
    assert_eq!(w.broadcast.count(), 1, "exactly one broadcast after initial enable");

    let c2 = cfg_mod(&c, |c| c.http_address = Endpoint::new("127.0.0.1", "8080"));
    let no_proxy_writes_before = w.env.write_count("NO_PROXY");
    let http_writes_before = w.env.write_count("HTTP_PROXY");
    let r2 = apply_default(w.e(), &c2);
    assert!(r2.is_success() && r2.env_mutations == 3, "port change updates only 3 proxy vars (diff-only)");
    assert_eq!(w.env.write_count("NO_PROXY"), no_proxy_writes_before, "NO_PROXY not rewritten when unchanged");
    assert_eq!(w.env.write_count("HTTP_PROXY"), http_writes_before + 1, "HTTP_PROXY rewritten once");
    assert_eq!(w.broadcast.count(), 2, "exactly one additional broadcast on update");

    let total_writes = w.env.total_mutations();
    let file_writes = w.files.written_paths().len();
    let r3 = apply_default(w.e(), &c2);
    assert!(r3.is_success() && r3.env_mutations == 0, "idempotent re-apply is no-op");
    assert_eq!(r3.message, "配置与环境变量均已一致，无需写入。");
    assert_eq!(w.env.total_mutations(), total_writes);
    assert_eq!(w.broadcast.count(), 2);
    assert_eq!(w.files.written_paths().len(), file_writes);

    let rdis = apply_default(w.e(), &cfg_mod(&c2, |c| c.enabled = false));
    assert!(rdis.is_success(), "disable success");
    assert!(!env_read(&w.env, "HTTP_PROXY").exists);
    assert!(!env_read(&w.env, "HTTPS_PROXY").exists);
    assert!(!env_read(&w.env, "ALL_PROXY").exists);
    assert_eq!(env_read(&w.env, "NO_PROXY"), ev("localhost"));
    assert_eq!(env_read(&w.env, "PATH"), ev("C:\\Keep"));
    assert_eq!(w.broadcast.count(), 3, "one broadcast on disable");
    assert!(!w.e().refresh(None).owned, "ownership cleared after disable");
    let saved_after = w.e().refresh(None).saved_config;
    assert!(!saved_after.enabled && saved_after.http_address.port == "8080" && saved_after.socks);

    // NO_PROXY blank while enabled restores an owned NO_PROXY rather than leaving stale value.
    w.env.seed("NO_PROXY", ev("orig.bypass"));
    assert!(apply_default(w.e(), &cfg_mod(&c2, |c| c.enabled = true)).is_success());
    assert!(apply_default(w.e(), &cfg_mod(&c2, |c| { c.enabled = true; c.bypass = "  ".to_string(); })).is_success());
    assert_eq!(env_read(&w.env, "NO_PROXY"), ev("orig.bypass"), "blanking bypass restores original NO_PROXY");
    assert!(apply_default(w.e(), &cfg_mod(&c2, |c| c.enabled = false)).is_success());
    assert_eq!(env_read(&w.env, "NO_PROXY"), ev("orig.bypass"));
}

/// Phase 2.4: Original missing/empty/REG_SZ/REG_EXPAND_SZ/case restore + unsupported kind refusal.
#[test]
fn scenario_04_original_kinds_restore_and_unsupported() {
    let permutations: Vec<Vec<(&str, EnvValue)>> = vec![
        vec![
            ("HTTP_PROXY", EnvValue::missing()),
            ("HTTPS_PROXY", ev_kind("", EnvValueKind::String)),
            ("ALL_PROXY", ev_kind("%USERPROFILE%\\proxy", EnvValueKind::ExpandString)),
            ("NO_PROXY", ev(" localhost , example.com ")),
        ],
        vec![
            ("HTTP_PROXY", ev_kind("", EnvValueKind::ExpandString)),
            ("HTTPS_PROXY", ev_kind("%TEMP%\\p1", EnvValueKind::ExpandString)),
            ("ALL_PROXY", ev("http://CaseSensitive:1")),
            ("NO_PROXY", EnvValue::missing()),
        ],
        vec![
            ("HTTP_PROXY", ev("http://CaseSensitive:1")),
            ("HTTPS_PROXY", EnvValue::missing()),
            ("ALL_PROXY", ev_kind("", EnvValueKind::String)),
            ("NO_PROXY", ev_kind("", EnvValueKind::ExpandString)),
        ],
    ];

    for perm in permutations {
        let w = World::new();
        for (name, val) in &perm {
            w.env.seed(name, val.clone());
        }
        assert!(apply_default(w.e(), &base_config()).is_success(), "enable writes over mixed original kinds");
        for name in PROXY_NAMES {
            assert_eq!(env_read(&w.env, name).kind, EnvValueKind::String, "active proxy values written as REG_SZ");
        }

        let socks_only = cfg_mod(&base_config(), |c| {
            c.http = false;
            c.reuse = false;
            c.socks_address = Endpoint::new("s5.local", "1080");
        });
        assert!(apply_default(w.e(), &socks_only).is_success(), "HTTP off while enabled");
        for (name, orig) in &perm {
            if *name == "HTTP_PROXY" || *name == "HTTPS_PROXY" {
                assert_eq!(env_read(&w.env, name), orig.clone(), "channel-off vars restored to exact originals");
            }
        }
        assert!(env_read(&w.env, "ALL_PROXY").value.starts_with("socks5h://"), "SOCKS var still active");

        assert!(apply_default(w.e(), &cfg_mod(&socks_only, |c| c.enabled = false)).is_success(), "disable after partial channel restore");
        for (name, val) in &perm {
            assert_eq!(env_read(&w.env, name), val.clone(), "exact original restoration for {name}");
        }
    }

    // Case sensitivity of values: case-only diff must be written and exact case restored.
    {
        let w = World::new();
        w.env.seed("HTTP_PROXY", ev("http://CaseHost:7890"));
        assert!(apply_default(w.e(), &base_config()).is_success());
        assert_eq!(env_read(&w.env, "HTTP_PROXY").value, "http://127.0.0.1:7890", "value comparison is case-sensitive");
        assert!(apply_default(w.e(), &cfg_mod(&base_config(), |c| c.enabled = false)).is_success());
        assert_eq!(env_read(&w.env, "HTTP_PROXY").value, "http://CaseHost:7890", "original value case preserved");
    }

    // Unsupported registry kinds (REG_DWORD) explicitly refused on first enable, preserved on disable.
    {
        let w = World::new();
        w.env.seed("NO_PROXY", ev_other("REG_DWORD"));
        let writes = w.env.total_mutations();
        let r_en = apply_default(w.e(), &base_config());
        assert!(r_en.status == ApplyStatus::UnsupportedType && r_en.variables.iter().any(|v| v == "NO_PROXY"), "DWord refused on first enable");
        assert!(r_en.message.contains("REG_DWORD"), "error names unsupported kind");
        assert_eq!(w.env.total_mutations(), writes);
        assert_eq!(w.broadcast.count(), 0);
        assert_eq!(env_read(&w.env, "NO_PROXY").kind, EnvValueKind::Other);
        assert!(!w.files.exists_path(&w.state_path()) && !w.files.exists_path(&w.config_path()), "first-enable refusal creates no snapshot/config");

        let r_dis = apply_default(w.e(), &cfg_mod(&base_config(), |c| c.enabled = false));
        assert!(r_dis.is_success(), "disable with unmanaged external DWord succeeds without touching it");
        assert!(env_read(&w.env, "NO_PROXY").kind == EnvValueKind::Other && !env_read(&w.env, "HTTP_PROXY").exists);
    }
}

/// Phase 2.5: External changes preserved, conflicts explicit, never misrecorded.
#[test]
fn scenario_05_external_changes_preserved_and_conflicts() {
    const EXT_URL: &str = "http://ExtUser_11aa22:ExtPass_22cc33@external.local:8888";
    // Direct disable preserves external changes without refusing.
    {
        let w = World::new();
        w.env.seed("NO_PROXY", ev("orig.bypass"));
        assert!(apply_default(w.e(), &base_config()).is_success());
        w.env.write_value("HTTPS_PROXY", EXT_URL, EnvValueKind::String);
        w.env.delete_value("ALL_PROXY");
        let cur_http = env_read(&w.env, "HTTP_PROXY").value;
        w.env.write_value("HTTP_PROXY", &cur_http, EnvValueKind::String); // external write matching ours
        w.env.delete_value("NO_PROXY");

        let engine_writes_before = w.env.total_mutations();
        let view = w.e().refresh(Some(&base_config()));
        assert!(view.has_external_changes, "Refresh detects external changes");
        assert_eq!(w.env.total_mutations(), engine_writes_before, "Refresh performs zero env writes");
        let https_row = row(&view, "HTTPS_PROXY");
        assert!(https_row.externally_changed && !https_row.managed_by_us);
        assert!(!https_row.current_display.contains("ExtUser_11aa22") && !https_row.current_display.contains("ExtPass_22cc33"));
        assert_eq!(w.broadcast.count(), 1, "no extra broadcast from Refresh");

        let r = apply_default(w.e(), &cfg_mod(&base_config(), |c| c.enabled = false));
        assert!(r.is_success(), "disable succeeds despite external changes");
        assert!(!env_read(&w.env, "HTTP_PROXY").exists, "unmodified owned HTTP_PROXY restored (was missing)");
        assert!(!env_read(&w.env, "NO_PROXY").exists, "externally deleted NO_PROXY left missing, original NOT written back");
        assert_eq!(env_read(&w.env, "HTTPS_PROXY").value, EXT_URL);
        assert!(!env_read(&w.env, "ALL_PROXY").exists);
        assert!(r.message.contains("HTTPS_PROXY") && !r.message.contains("ExtPass_22cc33") && !r.message.contains("orig.bypass"));
        assert!(!w.files.read_text(&w.state_path()).contains("ExtPass_22cc33"), "external secret never persisted in state file");
    }

    // Update with conflict: Fail blocks all writes; KeepExternal skips & relinquishes; Overwrite keeps snapshot.
    {
        let w = World::new();
        assert!(apply_default(w.e(), &base_config()).is_success());
        w.env.write_value("HTTPS_PROXY", EXT_URL, EnvValueKind::String);
        w.env.delete_value("ALL_PROXY");
        let baseline_ops = w.env.total_mutations();

        let draft_next = cfg_mod(&base_config(), |c| c.http_address = Endpoint::new("127.0.0.1", "7891"));
        let fail = apply_default(w.e(), &draft_next);
        assert_eq!(fail.status, ApplyStatus::Conflict);
        let mut fv = fail.variables.clone();
        fv.sort();
        assert_eq!(fv, vec!["ALL_PROXY".to_string(), "HTTPS_PROXY".to_string()]);
        assert_eq!(w.env.total_mutations(), baseline_ops);
        assert_eq!(w.broadcast.count(), 1);
        assert_eq!(env_read(&w.env, "HTTPS_PROXY").value, EXT_URL);

        let over = apply_confirmed(w.e(), &draft_next, ConflictMode::Overwrite, false);
        assert!(over.is_success(), "explicit overwrite succeeds: {}", over.message);
        assert_eq!(env_read(&w.env, "HTTP_PROXY").value, "http://127.0.0.1:7891");
        assert_eq!(env_read(&w.env, "HTTPS_PROXY").value, "http://127.0.0.1:7891");
        assert_eq!(env_read(&w.env, "ALL_PROXY").value, "socks5h://127.0.0.1:7891");
        assert_eq!(w.broadcast.count(), 2, "one broadcast for explicit overwrite");

        assert!(apply_default(w.e(), &cfg_mod(&draft_next, |c| c.enabled = false)).is_success(), "disable after overwrite");
        assert!(!env_read(&w.env, "HTTPS_PROXY").exists && !env_read(&w.env, "ALL_PROXY").exists, "original snapshot restored");

        assert!(apply_default(w.e(), &base_config()).is_success(), "re-enable for Case B overwrite");
        w.env.write_value("ALL_PROXY", "http://external.changed:4444", EnvValueKind::String);
        let socks_off = cfg_mod(&base_config(), |c| c.socks = false);
        assert!(apply_confirmed(w.e(), &socks_off, ConflictMode::Overwrite, false).is_success(), "Case B overwrite succeeds");
        assert!(!env_read(&w.env, "ALL_PROXY").exists, "Case B Overwrite restored original missing value for ALL_PROXY");
        assert!(apply_default(w.e(), &cfg_mod(&socks_off, |c| c.enabled = false)).is_success());
    }

    {
        let w = World::new();
        assert!(apply_default(w.e(), &base_config()).is_success());
        w.env.write_value("HTTP_PROXY", EXT_URL, EnvValueKind::String);
        let draft_next = cfg_mod(&base_config(), |c| c.http_address = Endpoint::new("127.0.0.1", "7891"));
        let keep = apply_confirmed(w.e(), &draft_next, ConflictMode::KeepExternal, false);
        assert!(keep.is_success(), "KeepExternal update succeeds: {}", keep.message);
        assert_eq!(env_read(&w.env, "HTTP_PROXY").value, EXT_URL);
        assert_eq!(env_read(&w.env, "HTTPS_PROXY").value, "http://127.0.0.1:7891");
        assert!(!row(&w.e().refresh(Some(&draft_next)), "HTTP_PROXY").managed_by_us, "relinquished var no longer managed after KeepExternal");
        let keep_ops = w.env.total_mutations();
        let after_keep_plain = apply_default(w.e(), &draft_next);
        assert_eq!(after_keep_plain.status, ApplyStatus::Conflict, "plain Apply after KeepExternal still refuses");
        assert_eq!(w.env.total_mutations(), keep_ops);
        assert_eq!(env_read(&w.env, "HTTP_PROXY").value, EXT_URL);
        assert!(apply_default(w.e(), &cfg_mod(&draft_next, |c| c.enabled = false)).is_success());
        assert_eq!(env_read(&w.env, "HTTP_PROXY").value, EXT_URL);
    }
}

/// Phase 2.6: Partial write / rollback failure / pre & post persistence failure / recovery.
#[test]
fn scenario_06_persistence_and_rollback_failures() {
    // 6a: Partial write failure (3rd var fails), rollback restores exact prior state; retry succeeds.
    {
        let w = World::new();
        const ORIG_SECRET_URL: &str = "http://SnapUser_qwerty:SnapPass_zxcvb@orig:111";
        w.env.seed("HTTP_PROXY", ev(ORIG_SECRET_URL));
        let pre = w.env.snapshot_all();
        w.env.set_fail_on_write(|name, _| name == "ALL_PROXY");

        let draft = cfg_mod(&base_config(), |c| {
            c.auth = true;
            c.username = "DraftUser_abc".to_string();
            c.password = "DraftPass_abcXYZ987".to_string();
        });
        let r = apply_default(w.e(), &draft);
        assert!(r.status == ApplyStatus::Failed && r.rolled_back, "partial write failure reported as rolled-back failure: {}", r.message);
        for (k, v) in &pre {
            assert_eq!(env_read(&w.env, k), v.clone(), "env restored after partial write: {k}");
        }
        assert!(!env_read(&w.env, "ALL_PROXY").exists, "failed var never applied");
        assert_eq!(w.env.write_count("NO_PROXY"), 0, "4th var never attempted after 3rd failed");
        assert_eq!(w.broadcast.count(), 1, "one broadcast after rollback of transient mutations");
        assert!(!w.files.exists_path(&w.config_path()), "config.json not saved when env apply failed");
        assert!(!w.e().refresh(None).needs_recovery, "clean rollback leaves no pending recovery");
        assert!(!r.message.contains("SnapPass_zxcvb") && !r.message.contains("DraftPass_abcXYZ987") && !r.message.contains("InjectedDiskPass_555"), "failure message leaks no secrets");
        assert!(r.message.contains("IOException"));

        w.env.clear_fail_on_write();
        let retry = apply_default(w.e(), &draft);
        assert!(retry.is_success());
        assert_config_eq(&w.e().refresh(None).saved_config, &draft, "retry after failure succeeds");

        w.env.seed("NO_PROXY", ev("keep.bypass"));
        let enabled_state = w.env.snapshot_all();
        w.env.set_fail_on_delete(|name| name == "ALL_PROXY");
        let rd = apply_default(w.e(), &cfg_mod(&base_config(), |c| c.enabled = false));
        assert!(rd.status == ApplyStatus::Failed && rd.rolled_back, "partial delete failure rolled back");
        for (k, v) in &enabled_state {
            assert_eq!(env_read(&w.env, k), v.clone(), "env restored after partial delete rollback: {k}");
        }
        assert!(!rd.message.contains("SecretDelete_777"), "delete failure message sanitized");
        w.env.clear_fail_on_delete();
    }

    // 6b: Rollback itself fails -> visible RollbackFailed, recovery info retained, restart no writes, RecoverPending works.
    {
        let mut w = World::new();
        const ORIG_HTTP: &str = "http://SnapUser_55:SnapPass_66Secret@orig:111";
        w.env.seed("HTTP_PROXY", ev(ORIG_HTTP));
        w.env.seed("NO_PROXY", ev("origbypass"));
        let pre = w.env.snapshot_all();
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let fail_c = fail.clone();
        w.env.set_fail_on_write(move |name, val| {
            fail_c.load(Ordering::SeqCst)
                && (name == "ALL_PROXY" || (name == "HTTP_PROXY" && val.value == ORIG_HTTP))
        });

        let r = apply_default(w.e(), &base_config());
        assert_eq!(r.status, ApplyStatus::RollbackFailed, "rollback failure reported as RollbackFailed: {}", r.message);
        assert!(!r.is_success());
        assert!(r.variables.contains(&"HTTP_PROXY".to_string()), "failed rollback variable listed");
        assert!(!r.message.contains("SnapPass_66Secret") && !r.message.contains("SnapUser_55"));

        let ops_before_read = w.env.total_mutations();
        let file_writes_before = w.files.written_paths().len();
        let view = w.e().refresh(None);
        assert!(view.needs_recovery, "NeedsRecovery visible after rollback failure");
        assert_eq!(w.env.total_mutations(), ops_before_read, "Refresh on failed state performs zero env writes");
        assert_eq!(w.files.written_paths().len(), file_writes_before, "Refresh on failed state performs zero file writes");

        let state_text = w.files.read_text(&w.state_path());
        assert!(!state_text.contains("SnapPass_66Secret") && !state_text.contains("SnapUser_55"), "recovery journal snapshot protected on disk");
        let doc: serde_json::Value = serde_json::from_str(&state_text).unwrap();
        assert!(doc.get("pending").is_some_and(|p| p.is_object()), "durable pending transaction retained");
        assert!(doc["pending"].get("preBatch").is_some_and(|m| m.as_object().is_some_and(|o| !o.is_empty())), "preBatch recovery info present");

        w.recreate_engine();
        let before_restart_read = w.env.total_mutations();
        assert!(w.e().refresh(None).needs_recovery, "restart detects pending recovery");
        assert_eq!(w.env.total_mutations(), before_restart_read, "restart with pending recovery performs zero env writes");
        let blocked = apply_default(w.e(), &cfg_mod(&base_config(), |c| c.http_address = Endpoint::new("other.local", "1234")));
        assert_eq!(blocked.status, ApplyStatus::RecoveryRequired, "Apply blocked until pending recovery handled");
        assert_eq!(w.env.total_mutations(), before_restart_read, "blocked Apply writes nothing");

        fail.store(false, Ordering::SeqCst);
        let b_before = w.broadcast.count();
        let rec = w.e().recover_pending();
        assert!(rec.is_success(), "RecoverPending succeeds after fault cleared: {}", rec.message);
        for (k, v) in &pre {
            assert_eq!(env_read(&w.env, k), v.clone(), "recovery restores exact preBatch: {k}");
        }
        assert!(!w.e().refresh(None).needs_recovery, "NeedsRecovery cleared after successful recovery");
        assert_eq!(w.broadcast.count() - b_before, 1, "recovery broadcasts at most once when env restored");
    }

    // 6c: Pre-write journal persistence failure aborts before touching environment at all.
    {
        let w = World::new();
        w.env.seed("HTTP_PROXY", ev("http://keepme:1234"));
        w.files.set_fail_on_write_atomic(|path, _| path.to_string_lossy().ends_with("state.json"));
        let r = apply_default(w.e(), &base_config());
        assert!(r.status == ApplyStatus::Failed && !r.rolled_back, "Phase A persistence failure returns Failed without rollback needed");
        assert_eq!(w.env.total_mutations(), 0);
        assert_eq!(w.broadcast.count(), 0);
        assert!(!w.files.exists_path(&w.state_path()) && !w.files.exists_path(&w.config_path()));
        assert!(!r.message.contains("SecretInError_123") && !r.message.contains("DiskFullSecret_123"));
        w.files.clear_fail_on_write_atomic();
        assert!(apply_default(w.e(), &base_config()).is_success(), "retry after pre-write failure succeeds");
    }

    // 6d-1: Post-write config.json persistence failure rolls back env and restores prior config/journal.
    {
        let w = World::new();
        let c0 = cfg_mod(&base_config(), |c| {
            c.auth = true;
            c.username = "KeepUser_7788".to_string();
            c.password = "PassW0rd_Secret_1".to_string();
        });
        assert!(apply_default(w.e(), &c0).is_success(), "baseline enabled config c0");
        let c1 = cfg_mod(&c0, |c| c.http_address = Endpoint::new("127.0.0.1", "8080"));
        w.files.set_fail_on_write_atomic(|path, _| path.to_string_lossy().ends_with("config.json"));
        let b_before = w.broadcast.count();
        let r = apply_default(w.e(), &c1);
        assert!(r.status == ApplyStatus::Failed && r.rolled_back, "config persist failure reported and rolled back");
        assert_eq!(env_read(&w.env, "HTTP_PROXY").value, c0.http_url());
        assert_eq!(env_read(&w.env, "ALL_PROXY").value, c0.socks_url());
        assert_config_eq(&w.e().refresh(None).saved_config, &c0, "previous saved config on disk unchanged after failed config write");
        assert!(!w.e().refresh(None).needs_recovery && w.e().refresh(None).owned, "journal clean and still owned at previous config");
        assert_eq!(w.broadcast.count() - b_before, 1, "single broadcast after write-and-rollback");
        assert!(!r.message.contains("PassW0rd_Secret_1"));

        w.files.clear_fail_on_write_atomic();
        assert!(apply_default(w.e(), &c1).is_success());
        assert_eq!(env_read(&w.env, "HTTP_PROXY").value, c1.http_url());
    }

    // 6d-2: Final journal write (C2) fails once -> env and config both rolled back cleanly.
    {
        let w = World::new();
        w.env.seed("HTTP_PROXY", ev("http://before:111"));
        let pre = w.env.snapshot_all();
        let fail_c2_once = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let flag = fail_c2_once.clone();
        w.files.set_fail_on_write_content(move |path, content, _| {
            if !path.to_string_lossy().ends_with("state.json") || !flag.load(Ordering::SeqCst) {
                return false;
            }
            let doc: serde_json::Value = match serde_json::from_str(content) {
                Ok(d) => d,
                Err(_) => return false,
            };
            let is_committed_no_pending = doc.get("pending").is_some_and(|p| p.is_null());
            if !is_committed_no_pending {
                return false;
            }
            flag.store(false, Ordering::SeqCst);
            true
        });
        let r = apply_default(w.e(), &base_config());
        assert!(r.status == ApplyStatus::Failed && r.rolled_back, "C2 failure triggers rollback");
        for (k, v) in &pre {
            assert_eq!(env_read(&w.env, k), v.clone(), "C2 rollback restores env");
        }
        assert!(!w.files.exists_path(&w.config_path()), "C2 rollback removes newly written config.json for first enable");
        assert!(!w.e().refresh(None).needs_recovery && !w.e().refresh(None).owned, "C2 rollback journal clean and not owned");
        w.files.clear_fail_on_write_content();
    }

    // 6d-3: Persistent post-Phase-A journal write failure -> durable Pending stays, recovery is idempotent (0 env mutations).
    {
        let mut w = World::new();
        w.env.seed("NO_PROXY", ev("orig"));
        let pre = w.env.snapshot_all();
        let fail_after_first_state = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let state_writes = Arc::new(AtomicI32::new(0));
        let f_flag = fail_after_first_state.clone();
        let sw = state_writes.clone();
        w.files.set_fail_on_write_atomic(move |path, _| {
            if !path.to_string_lossy().ends_with("state.json") {
                return false;
            }
            let n = sw.fetch_add(1, Ordering::SeqCst) + 1;
            f_flag.load(Ordering::SeqCst) && n > 1
        });
        let r = apply_default(w.e(), &base_config());
        assert_eq!(r.status, ApplyStatus::Failed, "persistent post-Phase-A failure visible");
        for (k, v) in &pre {
            assert_eq!(env_read(&w.env, k), v.clone(), "env already rolled back to preBatch");
        }
        assert!(w.e().refresh(None).needs_recovery, "durable Pending record remains on disk when clean write fails");

        fail_after_first_state.store(false, Ordering::SeqCst);
        w.recreate_engine();
        let mutations_before_recover = w.env.total_mutations();
        let broadcasts_before_recover = w.broadcast.count();
        let rec = w.e().recover_pending();
        assert!(rec.is_success() && rec.env_mutations == 0, "idempotent recovery needs zero env mutations when already rolled back");
        assert_eq!(w.env.total_mutations(), mutations_before_recover);
        assert_eq!(w.broadcast.count(), broadcasts_before_recover);
        assert!(!w.e().refresh(None).needs_recovery, "journal Pending cleaned by idempotent recovery");
    }
}

/// Phase 2.7: Concurrency: mutex busy, stale revision, parallel multi-instance.
#[test]
fn scenario_07_concurrency_checks() {
    // 7a: Named mutex held by another thread -> Busy with zero writes; retry after release succeeds.
    {
        let w = World::with_options(EngineOptions { lock_timeout_ms: Some(150) });
        let mname = w.e().mutex_name().to_string();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let wname = wide(&mname);
            let h = unsafe { CreateMutexW(None, false, PCWSTR(wname.as_ptr())) }.unwrap();
            let r = unsafe { WaitForSingleObject(h, 5000) };
            assert!(r == WAIT_OBJECT_0 || r == WAIT_ABANDONED);
            entered_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
            unsafe {
                let _ = ReleaseMutex(h);
                let _ = CloseHandle(h);
            }
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).expect("mutex holder entered");
        {
            let busy = apply_default(w.e(), &base_config());
            assert_eq!(busy.status, ApplyStatus::Busy, "held mutex yields Busy result");
            assert_eq!(busy.message, "另一个应用实例正在修改环境变量或状态，本次未执行写入。请稍后重试。");
            assert_eq!(w.env.total_mutations(), 0);
            assert!(!w.files.exists_path(&w.config_path()) && !w.files.exists_path(&w.state_path()));
        }
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        assert!(apply_default(w.e(), &base_config()).is_success(), "retry succeeds after mutex released");

        // Abandoned mutex: another thread dies without releasing -> engine still recovers safely.
        let mname2 = w.e().mutex_name().to_string();
        let abandoner = std::thread::spawn(move || {
            let wname = wide(&mname2);
            let h = unsafe { CreateMutexW(None, false, PCWSTR(wname.as_ptr())) }.unwrap();
            let r = unsafe { WaitForSingleObject(h, 5000) };
            assert!(r == WAIT_OBJECT_0 || r == WAIT_ABANDONED);
            // Intentionally close handle without ReleaseMutex -> mutex becomes abandoned.
            unsafe {
                let _ = CloseHandle(h);
            }
        });
        abandoner.join().unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let draft = cfg_mod(&base_config(), |c| c.http_address = Endpoint::new("127.0.0.1", "7892"));
        assert!(apply_default(w.e(), &draft).is_success(), "abandoned mutex handled and state re-read safely");
    }

    // 7b: Stale revision across two instances -> refused without writes until refreshed.
    {
        let w = World::new();
        let e1 = w.make_engine("Environment", EngineOptions::default());
        let e2 = w.make_engine("Environment", EngineOptions::default());
        e1.refresh(None);
        e2.refresh(None);
        let draft_a = cfg_mod(&base_config(), |c| c.http_address = Endpoint::new("127.0.0.1", "1111"));
        let draft_b = cfg_mod(&base_config(), |c| c.http_address = Endpoint::new("127.0.0.1", "2222"));
        assert!(apply_default(&e1, &draft_a).is_success(), "instance 1 applies draft A");

        let ops_before_e2 = w.env.total_mutations();
        let stale = apply_default(&e2, &draft_b);
        assert_eq!(stale.status, ApplyStatus::ConcurrentModified, "stale instance 2 refused by optimistic revision check");
        assert_eq!(w.env.total_mutations(), ops_before_e2);
        assert_eq!(env_read(&w.env, "HTTP_PROXY").value, "http://127.0.0.1:1111");

        e2.refresh(Some(&draft_b));
        assert_eq!(apply_default(&e2, &draft_b).status, ApplyStatus::ConcurrentModified, "view Refresh after external instance commit does not silently adopt new revision");

        let reloaded = e2.reload_saved(None);
        assert_config_eq(&reloaded.saved_config, &draft_a, "ReloadSaved returns latest committed config");
        assert!(apply_default(&e2, &draft_b).is_success());
        assert_eq!(env_read(&w.env, "HTTP_PROXY").value, "http://127.0.0.1:2222");

        // allowConcurrentOverwrite = true bypasses stale revision gate (explicit override flag).
        let c_force = cfg_mod(&draft_a, |c| c.http_address = Endpoint::new("127.0.0.1", "3333"));
        let forced = e1.apply(&c_force, ConflictMode::Fail, false, true, None);
        assert!(forced.is_success(), "allowConcurrentOverwrite=true skips stale baseline refusal");
    }

    // 7c: Parallel multi-instance storm -> mutex serializes registry mutations and keeps journal & env consistent.
    {
        let w = World::new();
        w.env.set_write_delay_ms(3);
        std::thread::scope(|s| {
            for index in 0..8u32 {
                let w_ref = &w;
                s.spawn(move || {
                    let engine = ProxyEngine::new(
                        Box::new(w_ref.env.clone()),
                        Box::new(w_ref.broadcast.clone()),
                        Box::new(w_ref.protector.clone()),
                        Box::new(w_ref.files.clone()),
                        w_ref.data_dir.clone(),
                        "Environment",
                        EngineOptions::default(),
                    );
                    for round in 0..6u32 {
                        let enable = (index + round) % 2 == 0;
                        let draft = cfg_mod(&base_config(), |c| {
                            c.enabled = enable;
                            c.http_address = Endpoint::new("127.0.0.1", &(7000 + index * 10 + round).to_string());
                        });
                        engine.refresh(Some(&draft));
                        let _ = apply_default(&engine, &draft);
                    }
                });
            }
        });

        assert_eq!(w.env.max_active_mutations(), 1, "named mutex guarantees at most one thread mutating registry at any time");
        let view = w.e().refresh(None);
        assert!(!view.state_corrupted && !view.config_corrupted && !view.needs_recovery, "journal and config intact after concurrent storm");

        let doc: serde_json::Value = serde_json::from_str(&w.files.read_text(&w.state_path())).unwrap();
        let lw = doc.get("lastWritten").unwrap().as_object().unwrap();
        for (name, entry) in lw {
            let protected_val = entry.get("protectedValue").unwrap().as_str().unwrap();
            let plain = w.protector.unprotect(protected_val).unwrap();
            let actual = env_read(&w.env, name);
            assert!(actual.exists && actual.value == plain, "journal lastWritten matches actual env after concurrency");
        }
        assert!(!view.has_external_changes, "no spurious external conflicts after serialized applies");
    }
}

/// Phase 2.8: DPAPI credential/snapshot encryption and preview/error masking.
#[test]
fn scenario_08_credentials_and_masking() {
    const USER: &str = "SecretUser_77aa88bb";
    const PASS: &str = "SecretPass_99cc00dd中文:@/";
    const SNAP_URL: &str = "http://SnapUser_a1b2c3:SnapPass_d4e5f6@orig:8080";

    let cfg = cfg_mod(&base_config(), |c| {
        c.auth = true;
        c.username = USER.to_string();
        c.password = PASS.to_string();
    });
    let expected_userinfo = "SecretUser_77aa88bb:SecretPass_99cc00dd%E4%B8%AD%E6%96%87%3A%40%2F@";
    assert_eq!(cfg.http_url(), format!("http://{expected_userinfo}127.0.0.1:7890"), "auth URL uses UTF-8 percent-encoded userinfo");
    assert!(!cfg.http_url().contains("中文") && !cfg.http_url().contains(":@/"));

    let w = World::new();
    w.env.seed("HTTP_PROXY", ev(SNAP_URL));
    assert!(apply_default(w.e(), &cfg).is_success(), "apply with credentials and secret snapshot");

    let config_text = w.files.read_text(&w.config_path());
    let state_text = w.files.read_text(&w.state_path());
    for secret in [USER, PASS, "SecretPass_99cc00dd%E4%B8%AD%E6%96%87%3A%40%2F", "SnapUser_a1b2c3", "SnapPass_d4e5f6", "%E4%B8%AD%E6%96%87"] {
        assert!(!config_text.contains(secret), "config.json does not contain plaintext/encoded secret");
        assert!(!state_text.contains(secret), "state.json does not contain plaintext/encoded secret");
    }

    let cdoc: serde_json::Value = serde_json::from_str(&config_text).unwrap();
    let auth_protected = cdoc.get("authProtected").unwrap().as_str().unwrap();
    let plain = w.protector.unprotect(auth_protected).unwrap();
    let cred_doc: serde_json::Value = serde_json::from_str(&plain).unwrap();
    assert_eq!(cred_doc.get("u").unwrap().as_str().unwrap(), USER);
    assert_eq!(cred_doc.get("p").unwrap().as_str().unwrap(), PASS);

    let sdoc: serde_json::Value = serde_json::from_str(&state_text).unwrap();
    let snap_http = sdoc.get("snapshot").unwrap().get("HTTP_PROXY").unwrap();
    let snap_cipher = snap_http.get("protectedValue").unwrap().as_str().unwrap();
    assert_eq!(w.protector.unprotect(snap_cipher).unwrap(), SNAP_URL);

    let mut files_on_disk: Vec<String> = w
        .files
        .matching_files(&w.data_dir, "", "")
        .into_iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    files_on_disk.sort();
    assert_eq!(files_on_disk, vec!["config.json".to_string(), "state.json".to_string()], "no stray logs or temp files in data dir");

    let view = w.e().refresh(Some(&cfg_mod(&cfg, |c| c.http_address = Endpoint::new("127.0.0.1", "7891"))));
    for r in &view.variables {
        assert!(!r.target_display.contains(PASS) && !r.target_display.contains(USER), "TargetDisplay never leaks auth credentials");
        assert!(!r.current_display.contains("SnapPass_d4e5f6"), "CurrentDisplay never leaks snapshot secrets");
    }
    assert!(!cfg.to_string().contains("SecretPass") && !cfg.to_string().contains("SecretUser"), "ProxyConfig Display hides credentials");
    assert!(!EnvValue::of(SNAP_URL, EnvValueKind::String).to_string().contains("SnapPass_d4e5f6"), "EnvValue Display hides value");

    assert_eq!(SecretMask::mask("http://u:secretpw@host:1"), "http://••••@host:1");
    assert_eq!(SecretMask::mask("socks5h://useronly@host:1080"), "socks5h://••••@host:1080");
    assert_eq!(SecretMask::mask("bareuser:barepass@host:1080"), "••••@host:1080");
    assert_eq!(SecretMask::mask("http://host:7890/path?password=TopSecretQuery99&x=1"), "http://host:7890/path?password=••••&x=1");
    assert_eq!(SecretMask::mask("localhost,127.0.0.1"), "localhost,127.0.0.1");

    // Real DPAPI tamper detection & roundtrip edge cases (T1 adapter).
    let dp = DpapiProtector::new();
    assert_eq!(dp.unprotect(&dp.protect("").unwrap()).unwrap(), "");
    let cipher = dp.protect("test-value").unwrap();
    let mut raw_cipher = B64.decode(cipher).unwrap();
    let last = raw_cipher.len() - 1;
    raw_cipher[last] ^= 0x01;
    assert!(dp.unprotect(&B64.encode(raw_cipher)).is_err(), "DPAPI tampered ciphertext rejected");

    // Exceptions carrying secrets from adapters never leak into engine messages (incl. rollback failure).
    let w2 = World::new();
    w2.env.seed("HTTP_PROXY", ev(SNAP_URL));
    let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let f2 = fail.clone();
    w2.env.set_fail_on_write(move |name, val| {
        f2.load(Ordering::SeqCst) && (name == "ALL_PROXY" || (name == "HTTP_PROXY" && val.value == SNAP_URL))
    });
    let r = apply_default(w2.e(), &cfg);
    assert_eq!(r.status, ApplyStatus::RollbackFailed, "setup produced rollback failure");
    assert!(!r.message.contains(PASS) && !r.message.contains("SnapPass_d4e5f6") && !r.message.contains("SecretUser_77aa88bb"));
}

/// Phase 2.9: Corrupted config/snapshot prompt, no silent overwrite, backup.
#[test]
fn scenario_09_corruption_handling() {
    // 9a: Invalid JSON config.json.
    {
        let mut w = World::new();
        let garbage = "{ not valid json, leaked=ShouldNotAppearInError }";
        w.files.put_raw(&w.config_path(), garbage);

        let view = w.e().refresh(None);
        assert!(view.config_corrupted && view.config_warning.as_ref().is_some_and(|s| !s.is_empty()) && !view.has_saved_config);
        assert!(view.config_warning.as_ref().unwrap().contains("损坏"));
        assert!(!view.config_warning.as_ref().unwrap().contains("ShouldNotAppearInError"));
        assert_eq!(w.files.read_text(&w.config_path()), garbage);
        assert_eq!(w.env.total_mutations(), 0);

        let refused = apply_default(w.e(), &base_config());
        assert_eq!(refused.status, ApplyStatus::CorruptedConfig);
        assert_eq!(w.files.read_text(&w.config_path()), garbage);

        let draft = cfg_mod(&base_config(), |c| { c.auth = true; c.username = "u1".into(); c.password = "Pass_9f8e7d6c".into(); });
        let confirmed = w.e().apply(&draft, ConflictMode::Fail, true, false, None);
        assert!(confirmed.is_success(), "confirmed Apply saves new config: {}", confirmed.message);
        let baks = w.files.matching_files(&w.data_dir, "config.json.corrupt-", ".bak");
        assert_eq!(baks.len(), 1);
        assert_eq!(w.files.read_text(&baks[0]), garbage, "corrupted original preserved verbatim in .bak backup");
        assert_eq!(w.e().refresh(None).saved_config.password, "Pass_9f8e7d6c");
        assert!(!w.e().refresh(None).config_corrupted);
        let _ = &mut w;
    }

    // 9b: Tampered DPAPI authProtected -> ConfigCorrupted.
    {
        let mut w = World::new();
        let draft = cfg_mod(&base_config(), |c| { c.auth = true; c.username = "user".into(); c.password = "pass".into(); });
        assert!(apply_default(w.e(), &draft).is_success(), "baseline saved config");
        let mut node: serde_json::Value = serde_json::from_str(&w.files.read_text(&w.config_path())).unwrap();
        node["authProtected"] = serde_json::Value::String(B64.encode([0x5au8; 32]));
        let tampered = serde_json::to_string(&node).unwrap();
        w.files.put_raw(&w.config_path(), &tampered);
        w.recreate_engine();
        assert!(w.e().refresh(None).config_corrupted, "tampered AuthProtected ciphertext detected as corrupted config");
        assert_eq!(apply_default(w.e(), &base_config()).status, ApplyStatus::CorruptedConfig);
        assert_eq!(w.files.read_text(&w.config_path()), tampered, "tampered config never silently overwritten");
    }

    // 9c: Corrupted state.json blocks Apply enable & disable without touching snapshot; explicit backup resets safely.
    {
        let mut w = World::new();
        w.env.seed("HTTP_PROXY", ev("http://existing:7777"));
        assert!(apply_default(w.e(), &base_config()).is_success());
        w.env.write_value("HTTP_PROXY", "http://external-later:9999", EnvValueKind::String);

        let mut snode: serde_json::Value = serde_json::from_str(&w.files.read_text(&w.state_path())).unwrap();
        snode["snapshot"]["HTTP_PROXY"]["protectedValue"] = serde_json::Value::String(B64.encode([0x33u8; 32]));
        let tampered_state = serde_json::to_string(&snode).unwrap();
        w.files.put_raw(&w.state_path(), &tampered_state);

        w.recreate_engine();
        let ops_before = w.env.total_mutations();
        let view = w.e().refresh(None);
        assert!(view.state_corrupted && view.state_warning.as_ref().is_some_and(|s| !s.is_empty()), "corrupted snapshot ciphertext flagged via Refresh");
        assert_eq!(w.env.total_mutations(), ops_before);
        assert_eq!(w.files.read_text(&w.state_path()), tampered_state);

        assert_eq!(apply_default(w.e(), &base_config()).status, ApplyStatus::CorruptedState);
        assert_eq!(apply_default(w.e(), &cfg_mod(&base_config(), |c| c.enabled = false)).status, ApplyStatus::CorruptedState);
        assert_eq!(w.env.total_mutations(), ops_before);
        assert_eq!(w.files.read_text(&w.state_path()), tampered_state);

        let reset = w.e().backup_and_reset_corrupted_state();
        assert!(reset.is_success());
        assert!(!w.files.exists_path(&w.state_path()), "corrupted state file renamed away");
        let baks = w.files.matching_files(&w.data_dir, "state.json.corrupt-", ".bak");
        assert_eq!(baks.len(), 1);
        assert_eq!(w.files.read_text(&baks[0]), tampered_state);
        assert_eq!(w.env.total_mutations(), ops_before);
        assert_eq!(env_read(&w.env, "HTTP_PROXY").value, "http://external-later:9999");
        assert!(!w.e().refresh(None).state_corrupted, "state clean after backup reset");

        // Branch: no state file -> Success without writing.
        let no_state = w.e().backup_and_reset_corrupted_state();
        assert!(no_state.is_success() && no_state.message == "状态文件不存在，无需备份。");
    }
}

fn query_reg_raw(subkey: &str, name: &str) -> Option<(u32, Vec<u8>)> {
    let key = open_key(subkey, KEY_READ, false)?;
    let nw = wide(name);
    let mut vtype = REG_VALUE_TYPE(0);
    let mut data = vec![0u8; 32768];
    let mut len = data.len() as u32;
    let err = unsafe {
        RegQueryValueExW(
            key.0,
            PCWSTR(nw.as_ptr()),
            None,
            Some(&mut vtype),
            Some(data.as_mut_ptr()),
            Some(&mut len),
        )
    };
    if err != ERROR_SUCCESS {
        return None;
    }
    data.truncate(len as usize);
    Some((vtype.0, data))
}

fn reg_string_exact(subkey: &str, name: &str) -> Option<(u32, String)> {
    let (t, raw) = query_reg_raw(subkey, name)?;
    let mut units: Vec<u16> = raw
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    while units.last() == Some(&0) {
        units.pop();
    }
    Some((t, String::from_utf16(&units).ok()?))
}

/// Phase 2.10: Real registry adapter on isolated HKCU subkey.
#[test]
fn scenario_10_isolated_real_registry_adapter() {
    let g = IsolatedRegDirGuard::new("p2s10");
    set_reg_string(&g.env_subkey, "http_proxy", "http://lowercase:111", false);
    set_reg_string(&g.env_subkey, "HTTPS_PROXY", "", false);
    set_reg_string(&g.env_subkey, "ALL_PROXY", "%USERPROFILE%\\proxy", true);
    set_reg_string(&g.env_subkey, "PATH", "C:\\SentinelPath", false);

    let broadcaster = RecordingBroadcaster::default();
    {
        let store = RegistryEnvironmentStore::new(&g.env_subkey).expect("valid isolated subkey");
        let engine = ProxyEngine::new(
            Box::new(store),
            Box::new(broadcaster.clone()),
            Box::new(DpapiProtector::new()),
            Box::new(PhysicalFileStore::new()),
            g.data_dir.clone(),
            &g.env_subkey,
            EngineOptions::default(),
        );

        let startup_view = engine.refresh(None);
        assert!(!startup_view.state_corrupted, "isolated registry startup read ok");
        assert_eq!(
            reg_string_exact(&g.env_subkey, "http_proxy"),
            Some((1, "http://lowercase:111".to_string())),
            "startup did not modify isolated registry"
        );

        let draft = cfg_mod(&base_config(), |c| {
            c.auth = true;
            c.username = "reguser".to_string();
            c.password = "regpass:@".to_string();
            c.bypass = "localhost".to_string();
        });
        let r_en = apply_default(&engine, &draft);
        assert!(r_en.is_success(), "apply enable against real isolated registry key: {}", r_en.message);
        assert_eq!(broadcaster.count(), 1);

        let names = enum_value_names(&g.env_subkey);
        assert_eq!(names.iter().filter(|n| n.eq_ignore_ascii_case("HTTP_PROXY")).count(), 1, "no duplicate differently-cased registry value names created");
        assert!(names.iter().any(|n| n == "http_proxy"), "existing lowercase registry value name casing preserved");
        assert_eq!(reg_string_exact(&g.env_subkey, "http_proxy").unwrap().0, 1, "written kind REG_SZ");
        assert_eq!(
            reg_string_exact(&g.env_subkey, "http_proxy").unwrap().1,
            "http://reguser:regpass%3A%40@127.0.0.1:7890",
            "encoded auth URL written to isolated registry"
        );
        assert_eq!(reg_string_exact(&g.env_subkey, "ALL_PROXY").unwrap().0, 1, "ALL_PROXY overwritten as REG_SZ");
        assert_eq!(reg_string_exact(&g.env_subkey, "PATH").unwrap().1, "C:\\SentinelPath", "PATH value in same subkey untouched");

        assert!(apply_default(&engine, &cfg_mod(&draft, |c| c.enabled = false)).is_success(), "disable against real isolated registry key");
        assert_eq!(reg_string_exact(&g.env_subkey, "http_proxy"), Some((1, "http://lowercase:111".to_string())), "http_proxy restored exact value");
        assert_eq!(reg_string_exact(&g.env_subkey, "HTTPS_PROXY"), Some((1, String::new())), "empty REG_SZ restored as present empty string");
        assert_eq!(reg_string_exact(&g.env_subkey, "ALL_PROXY"), Some((2, "%USERPROFILE%\\proxy".to_string())), "REG_EXPAND_SZ restored with exact kind and unexpanded raw text");
        assert!(query_reg_raw(&g.env_subkey, "NO_PROXY").is_none(), "originally missing NO_PROXY deleted on disable");
        assert_eq!(reg_string_exact(&g.env_subkey, "PATH").unwrap().1, "C:\\SentinelPath", "PATH untouched after disable");

        set_reg_dword(&g.env_subkey, "NO_PROXY", 123);
        let r_dword = apply_default(&engine, &draft);
        assert_eq!(r_dword.status, ApplyStatus::UnsupportedType, "real REG_DWORD in HKCU subkey explicitly refused");
        let (t, raw) = query_reg_raw(&g.env_subkey, "NO_PROXY").unwrap();
        assert_eq!(t, 4, "REG_DWORD type untouched");
        assert_eq!(u32::from_le_bytes(raw[..4].try_into().unwrap()), 123, "REG_DWORD value untouched");
    }
    g.verify_real_untouched();
}

static PROCESS_ENV_TEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

struct EnvVarRestore {
    vars: Vec<(&'static str, Option<String>)>,
}
impl Drop for EnvVarRestore {
    fn drop(&mut self) {
        for (k, v) in &self.vars {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
    }
}

/// Phase 2.11: Isolation options fail-closed pairing/namespace/directory rules + BackupName traversal.
#[test]
fn scenario_11_isolation_fail_closed_and_backup_name() {
    // Part A: 2-argument AppRuntimeOptions::resolve (frozen Rust signature).
    let iso_root = std::env::temp_dir().join("ProxyEnv2.IsolatedTests");
    std::fs::create_dir_all(&iso_root).unwrap();
    let ded_name = format!("t2opt-{}-{}", std::process::id(), unique_tag());
    let ded = iso_root.join(&ded_name);
    struct TempChildGuard(PathBuf);
    impl Drop for TempChildGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let ded_guard = TempChildGuard(ded.clone());
    std::fs::create_dir_all(&ded).unwrap();
    let ded_str = ded.to_string_lossy().to_string();
    let good_key = format!("Software\\ProxyEnv2.IsolatedTests\\{ded_name}\\Environment");

    let prod_opt = AppRuntimeOptions::resolve(None, None);
    assert!(prod_opt.configuration_error.is_none() && !prod_opt.is_isolated && prod_opt.env_sub_key == "Environment");
    let prod = prod_opt.data_dir.to_string_lossy().to_string();
    let ws_opt = AppRuntimeOptions::resolve(Some("  "), Some(""));
    assert!(ws_opt.configuration_error.is_none() && !ws_opt.is_isolated);

    let only_dir = AppRuntimeOptions::resolve(Some(&ded_str), None);
    assert!(only_dir.configuration_error.is_some() && only_dir.env_sub_key != "Environment");
    assert_ne!(only_dir.data_dir.to_string_lossy(), prod);
    let only_key = AppRuntimeOptions::resolve(None, Some(&good_key));
    assert!(only_key.configuration_error.is_some());

    for bad_key in [
        "Environment", "environment", "Environment\\sub",
        "Software\\ProxyEnv2.IsolatedTests", "Software\\ProxyEnv2.IsolatedTests\\",
        "Software\\ProxyEnv2.IsolatedTests\\..\\Other\\Environment",
        "Software\\Other\\Foo", "Software\\ProxyEnv2.IsolatedTests\\A\\\\B",
    ] {
        assert!(AppRuntimeOptions::resolve(Some(&ded_str), Some(bad_key)).configuration_error.is_some(), "bad isolated key accepted: {bad_key}");
    }

    let local_appdata = std::env::var("LOCALAPPDATA").unwrap_or_default();
    let roaming = std::env::var("APPDATA").unwrap_or_default();
    let temp_root = std::env::temp_dir().to_string_lossy().to_string();
    let nested_too_deep = format!("{ded_str}\\TooDeep");
    for bad_dir in [
        prod.clone(),
        prod.to_uppercase(),
        format!("{prod}."),
        format!("{prod} "),
        local_appdata.clone(),
        roaming.clone(),
        temp_root.clone(),
        iso_root.to_string_lossy().to_string(),
        nested_too_deep,
        format!("{ded_str} \\leaf"),
        format!("{}\\RUN1~1", iso_root.to_string_lossy()),
        format!("{ded_str}."),
        "relative\\testdir".to_string(),
    ] {
        assert!(AppRuntimeOptions::resolve(Some(&bad_dir), Some(&good_key)).configuration_error.is_some(), "bad isolated data dir accepted: {bad_dir}");
    }
    assert!(AppRuntimeOptions::resolve(Some(&ded_str.replace('\\', "/")), Some(&good_key)).configuration_error.is_some(), "forward-slash data dir rejected");

    let ok_opt = AppRuntimeOptions::resolve(Some(&format!("{ded_str}\\")), Some(&good_key));
    assert!(ok_opt.configuration_error.is_none() && ok_opt.is_isolated);
    // C# `dirEnv.Trim()` trims outer trailing spaces before segment validation (matches T1).
    let ok_ws = AppRuntimeOptions::resolve(Some(&format!("{ded_str} ")), Some(&good_key));
    assert!(ok_ws.configuration_error.is_none() && ok_ws.is_isolated);
    drop(ded_guard);

    // Part B: FromEnvironment fail-closed + LockedEngine never creates dirs or writes.
    {
        let _guard = PROCESS_ENV_TEST_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(|e| e.into_inner());
        let orig_vars = EnvVarRestore {
            vars: vec![
                ("PROXYENV2_DATA_DIR", std::env::var("PROXYENV2_DATA_DIR").ok()),
                ("PROXYENV2_ENV_KEY", std::env::var("PROXYENV2_ENV_KEY").ok()),
            ],
        };
        let never_created_dir = std::env::temp_dir().join(format!("ProxyEnv2FailClosedNever-{}", unique_tag()));
        let never_str = never_created_dir.to_string_lossy().to_string();

        std::env::set_var("PROXYENV2_DATA_DIR", &never_str);
        std::env::remove_var("PROXYENV2_ENV_KEY");
        let bad1 = AppRuntimeOptions::from_environment();
        assert!(bad1.configuration_error.is_some() && bad1.env_sub_key != "Environment");

        std::env::remove_var("PROXYENV2_DATA_DIR");
        std::env::set_var("PROXYENV2_ENV_KEY", "Software\\ProxyEnv2.IsolatedTests\\Proc\\Environment");
        let bad2 = AppRuntimeOptions::from_environment();
        assert!(bad2.configuration_error.is_some() && bad2.data_dir != AppRuntimeOptions::default_data_dir());

        std::env::set_var("PROXYENV2_ENV_KEY", "Environment");
        std::env::set_var("PROXYENV2_DATA_DIR", &never_str);
        assert!(AppRuntimeOptions::from_environment().configuration_error.is_some());

        let locked_engine = ProxyEngine::new(
            Box::new(LockedEnvironmentStore),
            Box::new(RecordingBroadcaster::default()),
            Box::new(MockProtector),
            Box::new(LockedFileStore),
            bad2.data_dir.clone(),
            &bad2.env_sub_key,
            EngineOptions::default(),
        );
        let apply_bad = apply_default(&locked_engine, &base_config());
        assert!(!apply_bad.is_success());
        assert!(!never_created_dir.exists() && !bad2.data_dir.exists());
        assert_eq!(EnvironmentStore::read(&LockedEnvironmentStore, "HTTP_PROXY").unwrap(), EnvValue::missing());

        // build_engine_for_runtime with locked runtime options also refuses and touches nothing.
        let built = build_engine_for_runtime(&bad2);
        assert!(!apply_default(&built, &base_config()).is_success());
        drop(built);
        drop(orig_vars);
    }

    // Part C: Tampered pending.backupName traversal/absolute/unpatterned names rejected, victim untouched.
    let victim_dir = PathBuf::from(format!("C:\\ProxyEnv2Victim-{}\\", unique_tag()));
    let victim_outside = victim_dir.join("victim.txt");
    for mode in ["relTraverse", "abs", "sub", "plainConfig", "badPattern", "upperHex"] {
        let mut w = World::new();
        w.env.seed("HTTP_PROXY", ev("http://orig:1"));
        w.env.set_fail_on_write(|name, val| {
            name == "ALL_PROXY" || (name == "HTTP_PROXY" && val.value == "http://orig:1")
        });
        assert_eq!(apply_default(w.e(), &base_config()).status, ApplyStatus::RollbackFailed);
        w.env.clear_fail_on_write();

        // Also plant a valid-looking victim .bak outside dataDir so traversal would find it if unprotected.
        w.files.put_raw(&victim_outside, "DO-NOT-MOVE-SENTINEL");
        w.files.put_raw(&victim_dir.join("config.json.corrupt-20261231120000-abcdef.bak"), "DO-NOT-MOVE-SENTINEL");

        let rel = "..\\..\\ProxyEnv2Victim";
        let bad = match mode {
            "relTraverse" => format!("{}\\victim.txt", victim_outside.parent().unwrap().file_name().unwrap().to_string_lossy()),
            "abs" => victim_outside.to_string_lossy().to_string(),
            "sub" => "sub\\config.json.corrupt-20261231120000-abcdef.bak".to_string(),
            "plainConfig" => "config.json".to_string(),
            "badPattern" => "config.json.corrupt-2026-abc.bak".to_string(),
            _ => "config.json.corrupt-20261231120000-ABCDEF.bak".to_string(),
        };
        let _ = rel;

        let mut node: serde_json::Value = serde_json::from_str(&w.files.read_text(&w.state_path())).unwrap();
        node["pending"]["backupName"] = serde_json::Value::String(bad);
        let tampered = serde_json::to_string(&node).unwrap();
        w.files.put_raw(&w.state_path(), &tampered);

        w.recreate_engine();
        assert!(w.e().refresh(None).state_corrupted, "unsafe BackupName ({mode}) treated as corrupted journal on read");
        assert_eq!(w.e().recover_pending().status, ApplyStatus::CorruptedState, "RecoverPending refuses unsafe BackupName ({mode})");
        assert_eq!(apply_default(w.e(), &cfg_mod(&base_config(), |c| c.enabled = false)).status, ApplyStatus::CorruptedState);
        assert!(w.files.exists_path(&victim_outside) && w.files.read_text(&victim_outside) == "DO-NOT-MOVE-SENTINEL");
        assert!(w.files.exists_path(&victim_dir.join("config.json.corrupt-20261231120000-abcdef.bak")));
        assert_eq!(w.files.read_text(&w.state_path()), tampered, "corrupted journal not silently overwritten");
    }
}

/// Phase 2.12: Config-only confirmed corrupted backup & failure recovery.
#[test]
fn scenario_12_config_only_corrupted_backup_flow() {
    const GARBAGE: &str = "{ CORRUPTED_GARBAGE_SENTINEL_9911 : not json";
    let dis_draft = cfg_mod(&base_config(), |c| c.enabled = false);

    // 1) Unconfirmed refused; confirmed config-only disable backs up exact bytes.
    {
        let w = World::new();
        w.files.put_raw(&w.config_path(), GARBAGE);
        let refused = apply_default(w.e(), &dis_draft);
        assert_eq!(refused.status, ApplyStatus::CorruptedConfig);
        assert_eq!(w.files.read_text(&w.config_path()), GARBAGE);
        assert_eq!(w.files.written_paths().len(), 0);
        assert_eq!(w.env.total_mutations(), 0);

        let ok = w.e().apply(&dis_draft, ConflictMode::Fail, true, false, None);
        assert!(ok.is_success(), "confirmed config-only disable apply succeeds: {}", ok.message);
        let bak = w.files.matching_files(&w.data_dir, "config.json.corrupt-", ".bak");
        assert_eq!(bak.len(), 1);
        assert_eq!(w.files.read_text(&bak[0]), GARBAGE);
        assert_config_eq(&w.e().refresh(None).saved_config, &dis_draft, "new config saved and clean");
        assert!(!w.e().refresh(None).config_corrupted);
        assert_eq!(w.env.total_mutations(), 0);
        assert_eq!(w.broadcast.count(), 0);
    }

    // 2) Config-only C1 write failure rolls back backup: original garbage restored byte-identical.
    {
        let w = World::new();
        w.files.put_raw(&w.config_path(), GARBAGE);
        w.files.set_fail_on_write_atomic(|path, _| path.to_string_lossy().ends_with("config.json"));
        let r = w.e().apply(&dis_draft, ConflictMode::Fail, true, false, None);
        assert!(r.status == ApplyStatus::Failed && r.rolled_back);
        assert!(w.files.exists_path(&w.config_path()) && w.files.read_text(&w.config_path()) == GARBAGE);
        assert_eq!(w.files.matching_files(&w.data_dir, "", ".bak").len(), 0, "backup file moved back, none orphaned");
        assert!(!w.e().refresh(None).needs_recovery);
        assert_eq!(w.env.total_mutations(), 0);
        assert_eq!(w.broadcast.count(), 0);
        assert!(!r.message.contains("CORRUPTED_GARBAGE_SENTINEL_9911"));

        w.files.clear_fail_on_write_atomic();
        assert!(w.e().apply(&dis_draft, ConflictMode::Fail, true, false, None).is_success());
        let bak = w.files.matching_files(&w.data_dir, "", ".bak");
        assert_eq!(bak.len(), 1);
        assert_eq!(w.files.read_text(&bak[0]), GARBAGE);
    }

    // 3) Move to backup succeeds but throws afterwards -> backup on disk detected and restored verbatim.
    {
        let w = World::new();
        w.files.put_raw(&w.config_path(), GARBAGE);
        let fail_once = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let flag = fail_once.clone();
        w.files.set_after_move(move |_src, dst| {
            if flag.load(Ordering::SeqCst) && dst.to_string_lossy().ends_with(".bak") {
                flag.store(false, Ordering::SeqCst);
                return true;
            }
            false
        });
        let r = w.e().apply(&dis_draft, ConflictMode::Fail, true, false, None);
        assert!(!r.is_success() && w.files.read_text(&w.config_path()) == GARBAGE, "Move-succeeded-then-threw still restores original config from backup");
        assert_eq!(w.files.matching_files(&w.data_dir, "", ".bak").len(), 0);
        assert!(!w.e().refresh(None).needs_recovery);
    }

    // 4) Rollback move-back fails persistently -> RollbackFailed keeps Pending and .bak; RecoverPending after restart restores bytes.
    {
        let mut w = World::new();
        w.files.put_raw(&w.config_path(), GARBAGE);
        let block_move_back = Arc::new(std::sync::atomic::AtomicBool::new(true));
        w.files.set_fail_on_write_atomic(|path, _| path.to_string_lossy().ends_with("config.json"));
        let bm = block_move_back.clone();
        w.files.set_fail_on_move(move |src, _dst| bm.load(Ordering::SeqCst) && src.to_string_lossy().ends_with(".bak"));

        let r = w.e().apply(&dis_draft, ConflictMode::Fail, true, false, None);
        assert_eq!(r.status, ApplyStatus::RollbackFailed, "move-back failure surfaces RollbackFailed: {}", r.message);
        assert!(w.e().refresh(None).needs_recovery);
        let baks = w.files.matching_files(&w.data_dir, "config.json.corrupt-", ".bak");
        assert_eq!(baks.len(), 1);
        assert_eq!(w.files.read_text(&baks[0]), GARBAGE);
        assert!(!w.files.exists_path(&w.config_path()));

        w.recreate_engine();
        assert!(w.e().refresh(None).needs_recovery, "new instance after restart sees pending recovery");
        assert!(!w.files.read_text(&w.state_path()).contains("CORRUPTED_GARBAGE_SENTINEL_9911"));

        block_move_back.store(false, Ordering::SeqCst);
        w.files.clear_fail_on_write_atomic();
        w.files.hooks.lock().unwrap_or_else(|e| e.into_inner()).fail_on_move = None;
        let rec = w.e().recover_pending();
        assert!(rec.is_success(), "RecoverPending after restart restores original config from backup: {}", rec.message);
        assert!(w.files.exists_path(&w.config_path()) && w.files.read_text(&w.config_path()) == GARBAGE);
        assert_eq!(w.files.matching_files(&w.data_dir, "", ".bak").len(), 0);
        assert!(!w.e().refresh(None).needs_recovery);
    }
}

/// Phase 2.13: Write baseline stability + conflict-only Apply.
#[test]
fn scenario_13_baseline_stability_and_conflict_apply() {
    {
        let w = World::new();
        let e_a = w.make_engine("Environment", EngineOptions::default());
        let e_b = w.make_engine("Environment", EngineOptions::default());
        e_a.reload_saved(None);
        e_b.reload_saved(None);

        let draft_b = cfg_mod(&base_config(), |c| c.http_address = Endpoint::new("127.0.0.1", "8888"));
        e_b.refresh(Some(&draft_b));

        let draft_a = cfg_mod(&base_config(), |c| c.http_address = Endpoint::new("127.0.0.1", "7777"));
        assert!(apply_default(&e_a, &draft_a).is_success(), "A commits draft A");

        let view_b = e_b.refresh(Some(&draft_b));
        assert_config_eq(&view_b.saved_config, &draft_a, "view sees A's saved config on disk while baseline unchanged");
        let _ = e_b.get_saved_or_default();

        let ops_before_b = w.env.total_mutations();
        e_b.refresh(Some(&draft_b));
        let rejected = apply_default(&e_b, &draft_b);
        assert_eq!(rejected.status, ApplyStatus::ConcurrentModified, "B Apply refused after A commit despite B Refresh calls");
        assert_eq!(w.env.total_mutations(), ops_before_b);
        assert_eq!(env_read(&w.env, "HTTP_PROXY").value, "http://127.0.0.1:7777");
        assert_config_eq(&e_a.refresh(None).saved_config, &draft_a, "B refusal leaves A saved config on disk untouched");

        let loaded = e_b.reload_saved(None);
        assert_config_eq(&loaded.saved_config, &draft_a, "explicit ReloadSaved returns A's saved config");
        assert!(apply_default(&e_b, &draft_b).is_success());
        assert_eq!(env_read(&w.env, "HTTP_PROXY").value, "http://127.0.0.1:8888");

        e_a.reload_saved(None);
        assert!(apply_default(&e_a, &cfg_mod(&draft_a, |c| c.http_address = Endpoint::new("127.0.0.1", "6666"))).is_success());
        assert_eq!(apply_default(&e_b, &cfg_mod(&base_config(), |c| c.http_address = Endpoint::new("127.0.0.1", "5555"))).status, ApplyStatus::ConcurrentModified);
        e_b.reload_saved(None);
        assert!(apply_default(&e_b, &cfg_mod(&base_config(), |c| c.http_address = Endpoint::new("127.0.0.1", "5555"))).is_success());
    }

    // External-only conflict with unchanged (non-dirty) draft.
    {
        let w = World::new();
        let c = base_config();
        assert!(apply_default(w.e(), &c).is_success());
        w.env.seed("NO_PROXY", ev("external.only.bypass"));
        let ops_before = w.env.total_mutations();

        let view = w.e().refresh(Some(&c));
        assert_config_eq(&view.saved_config, &c, "draft equals saved config (not dirty)");
        assert_eq!(view.variables.iter().filter(|v| v.would_write).count(), 0, "no preview write rows");
        assert!(view.actionable_conflicts.contains(&"NO_PROXY".to_string()), "ActionableConflicts exposes external conflict");

        let refused = apply_default(w.e(), &c);
        assert_eq!(refused.status, ApplyStatus::Conflict);
        assert!(refused.variables.contains(&"NO_PROXY".to_string()));
        assert_eq!(w.env.total_mutations(), ops_before);
        assert_eq!(env_read(&w.env, "NO_PROXY").value, "external.only.bypass");

        assert!(apply_confirmed(w.e(), &c, ConflictMode::KeepExternal, false).is_success());
        assert_eq!(env_read(&w.env, "NO_PROXY").value, "external.only.bypass");
    }
}

/// Phase 2.14: TOCTOU pre-write re-read abort, written-only rollback, disable races, non-string preserve on disable.
#[test]
fn scenario_14_race_windows_and_non_string_disable() {
    // A. Third party changes item 2 to a different value after item 1 write.
    {
        let w = World::new();
        w.env.seed("HTTP_PROXY", ev("http://orig.http:111"));
        w.env.seed("NO_PROXY", ev("orig.bypass"));
        let injected = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = injected.clone();
        let env_hook = w.env.clone();
        w.env.set_after_mutate(move |name, _val| {
            if !flag.load(Ordering::SeqCst) && name == "HTTP_PROXY" {
                flag.store(true, Ordering::SeqCst);
                env_hook.seed("HTTPS_PROXY", ev("http://thirdparty.external:7777"));
            }
        });
        let r = apply_default(w.e(), &base_config());
        assert!(r.status == ApplyStatus::Failed && r.rolled_back, "mid-batch external change on item 2 aborts and rolls back");
        assert!(r.message.contains("外部并发修改") && r.message.contains("HTTPS_PROXY"));
        assert_eq!(env_read(&w.env, "HTTP_PROXY"), ev("http://orig.http:111"));
        assert_eq!(env_read(&w.env, "HTTPS_PROXY").value, "http://thirdparty.external:7777");
        assert!(!env_read(&w.env, "ALL_PROXY").exists && env_read(&w.env, "NO_PROXY").value == "orig.bypass");
        assert_eq!(w.env.write_count("HTTPS_PROXY"), 0);
        assert_eq!(w.env.write_count("NO_PROXY"), 0);
        assert_eq!(w.broadcast.count(), 1);
        assert!(!w.e().refresh(None).needs_recovery && !w.e().refresh(None).owned);
        assert!(!w.files.exists_path(&w.config_path()));
    }

    // B. Third party changes item 2 to EXACT planned target value after item 1 write.
    {
        let w = World::new();
        w.env.seed("HTTPS_PROXY", ev("http://orig.https:222"));
        let draft = base_config();
        let planned_https = draft.http_url();
        let injected = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = injected.clone();
        let env_hook = w.env.clone();
        let ph = planned_https.clone();
        w.env.set_after_mutate(move |name, _val| {
            if !flag.load(Ordering::SeqCst) && name == "HTTP_PROXY" {
                flag.store(true, Ordering::SeqCst);
                env_hook.seed("HTTPS_PROXY", ev(&ph));
            }
        });
        let r = apply_default(w.e(), &draft);
        assert!(r.status == ApplyStatus::Failed && r.rolled_back, "race to exact target value still aborts batch");
        assert_eq!(env_read(&w.env, "HTTPS_PROXY").value, planned_https);
        assert!(env_read(&w.env, "HTTPS_PROXY").exists);
        assert_eq!(w.env.write_count("HTTPS_PROXY"), 0);
        assert!(!env_read(&w.env, "HTTP_PROXY").exists);
        assert_eq!(w.env.delete_count("HTTP_PROXY"), 1);
    }

    // C. Synchronous failure on item 3 while external writes UNATTEMPTED item 4 to exact planned target.
    {
        let w = World::new();
        w.env.seed("NO_PROXY", ev("original.bypass"));
        let draft = cfg_mod(&base_config(), |c| c.bypass = "planned.bypass.example".to_string());
        let injected = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = injected.clone();
        let env_hook = w.env.clone();
        w.env.set_after_mutate(move |name, _val| {
            if !flag.load(Ordering::SeqCst) && name == "HTTP_PROXY" {
                flag.store(true, Ordering::SeqCst);
                env_hook.seed("NO_PROXY", ev("planned.bypass.example"));
            }
        });
        w.env.set_fail_on_write(|name, _| name == "ALL_PROXY");

        let r = apply_default(w.e(), &draft);
        assert!(r.status == ApplyStatus::Failed && r.rolled_back, "sync item 3 failure rolled back");
        assert!(!env_read(&w.env, "HTTP_PROXY").exists && !env_read(&w.env, "HTTPS_PROXY").exists && !env_read(&w.env, "ALL_PROXY").exists);
        assert_eq!(env_read(&w.env, "NO_PROXY").value, "planned.bypass.example");
        assert_eq!(w.env.write_count("NO_PROXY"), 0);
        assert_eq!(w.env.delete_count("NO_PROXY"), 0);
    }

    // D. External modification during disable -> abort disable, preserve external, roll back partial disable; second disable handles it cleanly.
    {
        let w = World::new();
        w.env.seed("HTTP_PROXY", EnvValue::missing());
        w.env.seed("HTTPS_PROXY", ev("http://orig.https:111"));
        w.env.seed("NO_PROXY", ev("orig.bypass"));
        assert!(apply_default(w.e(), &base_config()).is_success());

        let injected = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = injected.clone();
        let env_hook = w.env.clone();
        w.env.set_after_mutate(move |name, val| {
            if !flag.load(Ordering::SeqCst) && name == "HTTP_PROXY" && !val.exists {
                flag.store(true, Ordering::SeqCst);
                env_hook.seed("HTTPS_PROXY", ev("http://external.in.disable:5555"));
            }
        });
        let dis_draft = cfg_mod(&base_config(), |c| c.enabled = false);
        let b_before = w.broadcast.count();
        let r = apply_default(w.e(), &dis_draft);
        assert!(r.status == ApplyStatus::Failed && r.rolled_back, "external change during disable aborts and rolls back partial disable");
        assert!(r.message.contains("外部并发修改") && r.message.contains("HTTPS_PROXY"));
        assert_eq!(env_read(&w.env, "HTTP_PROXY"), ev("http://127.0.0.1:7890"));
        assert_eq!(env_read(&w.env, "HTTPS_PROXY").value, "http://external.in.disable:5555");
        assert_eq!(env_read(&w.env, "ALL_PROXY").value, base_config().socks_url());
        assert_eq!(env_read(&w.env, "NO_PROXY").value, "localhost,127.0.0.1");
        assert!(w.e().refresh(None).saved_config.enabled, "aborted disable does not persist Enabled=false config");
        assert!(!w.e().refresh(None).needs_recovery);
        assert_eq!(w.broadcast.count() - b_before, 1);

        w.env.clear_after_mutate();
        let retry_dis = apply_default(w.e(), &dis_draft);
        assert!(retry_dis.is_success(), "subsequent disable after race succeeds: {}", retry_dis.message);
        assert!(env_read(&w.env, "HTTPS_PROXY").value == "http://external.in.disable:5555"
            && !env_read(&w.env, "HTTP_PROXY").exists
            && !env_read(&w.env, "ALL_PROXY").exists
            && env_read(&w.env, "NO_PROXY").value == "orig.bypass");
    }

    // E. Managed variable replaced externally by non-string REG_DWORD: disable preserves it and restores other managed vars.
    {
        let w = World::new();
        w.env.seed("NO_PROXY", ev("orig.bypass"));
        assert!(apply_default(w.e(), &base_config()).is_success());
        w.env.seed("HTTPS_PROXY", ev_other("REG_DWORD"));

        let dis_draft = cfg_mod(&base_config(), |c| c.enabled = false);
        let view = w.e().refresh(Some(&dis_draft));
        assert_eq!(view.unsupported_type_vars.len(), 0);
        assert!(row(&view, "HTTPS_PROXY").target_display.contains("保留外部"));

        let r = apply_default(w.e(), &dis_draft);
        assert!(r.is_success(), "disable succeeds when a managed var was externally replaced with REG_DWORD");
        assert!(r.message.contains("HTTPS_PROXY"));
        assert_eq!(env_read(&w.env, "HTTPS_PROXY").kind, EnvValueKind::Other);
        assert_eq!(env_read(&w.env, "HTTPS_PROXY").other_kind.as_deref(), Some("REG_DWORD"));
        assert!(!env_read(&w.env, "HTTP_PROXY").exists && !env_read(&w.env, "ALL_PROXY").exists && env_read(&w.env, "NO_PROXY").value == "orig.bypass");
        assert!(!w.e().refresh(None).owned && !w.e().refresh(None).needs_recovery);
        assert_eq!(w.broadcast.count(), 2);
    }
}

/// Phase 2.15: Conflict confirmation token binds exact set and per-variable external values.
#[test]
fn scenario_15_conflict_token_binding() {
    let w = World::new();
    let base_cfg = base_config();
    assert!(apply_default(w.e(), &base_cfg).is_success());
    w.env.seed("HTTPS_PROXY", ev("http://first.https.external:1001"));
    let draft = cfg_mod(&base_cfg, |c| c.http_address = Endpoint::new("127.0.0.1", "7891"));
    let ops_baseline = w.env.total_mutations();

    let first = apply_default(w.e(), &draft);
    assert!(first.status == ApplyStatus::Conflict && first.token.is_some());
    assert_eq!(first.token.as_ref().unwrap().items.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), vec!["HTTPS_PROXY"]);

    assert_eq!(w.e().apply(&draft, ConflictMode::Overwrite, false, false, None).status, ApplyStatus::Conflict);
    assert_eq!(w.e().apply(&draft, ConflictMode::KeepExternal, false, false, None).status, ApplyStatus::Conflict);

    // A. New conflict on HTTP_PROXY during wait.
    w.env.seed("HTTP_PROXY", ev("http://http.external.during.wait:2002"));
    let second = w.e().apply(&draft, ConflictMode::Overwrite, false, false, first.token.as_ref());
    assert!(second.status == ApplyStatus::Conflict && second.token.is_some());
    assert_eq!(
        second.token.as_ref().unwrap().items.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(),
        vec!["HTTP_PROXY", "HTTPS_PROXY"]
    );
    assert_eq!(env_read(&w.env, "HTTP_PROXY").value, "http://http.external.during.wait:2002");
    assert_eq!(env_read(&w.env, "HTTPS_PROXY").value, "http://first.https.external:1001");
    assert_eq!(w.env.total_mutations(), ops_baseline);

    // B. Same variable value changes again during wait.
    w.env.seed("HTTPS_PROXY", ev("http://second.https.external:1003"));
    let third = w.e().apply(&draft, ConflictMode::Overwrite, false, false, second.token.as_ref());
    assert!(third.status == ApplyStatus::Conflict && third.token.is_some());
    assert_eq!(env_read(&w.env, "HTTPS_PROXY").value, "http://second.https.external:1003");
    assert_eq!(w.e().apply(&draft, ConflictMode::KeepExternal, false, false, second.token.as_ref()).status, ApplyStatus::Conflict);
    assert_eq!(w.env.total_mutations(), ops_baseline);

    // C. Fresh matching token succeeds and restores original snapshot on disable.
    let ok = w.e().apply(&draft, ConflictMode::Overwrite, false, false, third.token.as_ref());
    assert!(ok.is_success(), "Overwrite succeeds once token matches exact current conflict set and values");
    assert_eq!(env_read(&w.env, "HTTP_PROXY").value, draft.http_url());
    assert_eq!(env_read(&w.env, "HTTPS_PROXY").value, draft.http_url());
    assert!(apply_default(w.e(), &cfg_mod(&draft, |c| c.enabled = false)).is_success());
    assert!(!env_read(&w.env, "HTTP_PROXY").exists && !env_read(&w.env, "HTTPS_PROXY").exists);
    assert!(!format!("{:?}", first.token.as_ref().unwrap()).contains("1001"), "ConflictToken Debug/ToString leaks no values");


    // D. Token set shrinks (conflict resolved externally during wait) -> refused with （冲突已变化）.
    let w2 = World::new();
    apply_default(w2.e(), &base_cfg);
    w2.env.seed("NO_PROXY", ev("ext.bypass.only"));
    let p1 = apply_default(w2.e(), &base_cfg);
    assert!(p1.token.is_some() && p1.token.as_ref().unwrap().items.len() == 1);
    w2.env.seed("NO_PROXY", ev(&base_cfg.bypass));
    let after_resolve = w2.e().apply(
        &cfg_mod(&base_cfg, |c| c.http_address = Endpoint::new("127.0.0.1", "7900")),
        ConflictMode::KeepExternal,
        false,
        false,
        p1.token.as_ref(),
    );
    assert_eq!(after_resolve.status, ApplyStatus::Conflict, "conflict set shrinking during wait requires re-evaluation");
    assert!(after_resolve.message.contains("（冲突已变化）"), "empty current conflicts branch text: {}", after_resolve.message);

    // Non-Fail mode with an explicit EMPTY token when there are no conflicts matches and proceeds.
    let ok_empty_tok = w2.e().apply(
        &cfg_mod(&base_cfg, |c| c.http_address = Endpoint::new("127.0.0.1", "7900")),
        ConflictMode::Overwrite,
        false,
        false,
        Some(&ConflictToken { items: Vec::new() }),
    );
    assert!(ok_empty_tok.is_success(), "empty matching token allowed when conflicts resolved");
}

/// Phase 2.16: Durable AttemptedItems gate for post-failure recovery (never-attempted items never restored).
#[test]
fn scenario_16_attempted_items_recovery_gate() {
    // Part 1: item 1 written and rollback fails; item 2 never attempted (external wrote exact planned target).
    {
        let mut w = World::new();
        w.env.seed("HTTP_PROXY", ev("http://orig.first:111"));
        w.env.seed("ALL_PROXY", ev("http://orig.all:333"));
        w.env.seed("NO_PROXY", ev("orig.np"));
        let draft = base_config();
        let planned_target = draft.http_url();

        let inject_external = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let flag = inject_external.clone();
        let env_hook = w.env.clone();
        let pt = planned_target.clone();
        w.env.set_after_mutate(move |name, _val| {
            if flag.load(Ordering::SeqCst) && name == "HTTP_PROXY" {
                flag.store(false, Ordering::SeqCst);
                env_hook.seed("HTTPS_PROXY", ev(&pt));
            }
        });
        w.env.set_fail_on_write(|name, val| name == "HTTP_PROXY" && val.value == "http://orig.first:111");

        let r = apply_default(w.e(), &draft);
        assert_eq!(r.status, ApplyStatus::RollbackFailed, "scenario produces RollbackFailed with durable pending");
        assert_eq!(env_read(&w.env, "HTTP_PROXY").value, planned_target);
        assert_eq!(env_read(&w.env, "HTTPS_PROXY").value, planned_target);

        let doc: serde_json::Value = serde_json::from_str(&w.files.read_text(&w.state_path())).unwrap();
        let pend = &doc["pending"];
        let attempted: Vec<&str> = pend["attemptedItems"].as_array().unwrap().iter().map(|x| x.as_str().unwrap()).collect();
        assert_eq!(attempted, vec!["HTTP_PROXY"], "durable attemptedItems contains ONLY item 1");
        assert!(pend["planned"].as_object().unwrap().contains_key("HTTPS_PROXY"), "planned map still mentions item 2");

        w.recreate_engine();
        let ops_before_startup_read = w.env.total_mutations();
        assert!(w.e().refresh(None).needs_recovery, "restart sees pending recovery");
        assert_eq!(w.env.total_mutations(), ops_before_startup_read, "startup recovery detection performs zero env writes");

        w.env.clear_fail_on_write();
        w.env.clear_after_mutate();
        let http_writes_before_rec = w.env.write_count("HTTP_PROXY");
        let https_writes_before_rec = w.env.write_count("HTTPS_PROXY");
        let https_deletes_before_rec = w.env.delete_count("HTTPS_PROXY");

        let rec = w.e().recover_pending();
        assert!(rec.is_success(), "manual RecoverPending succeeds: {}", rec.message);
        assert_eq!(env_read(&w.env, "HTTP_PROXY"), ev("http://orig.first:111"));
        assert_eq!(env_read(&w.env, "HTTPS_PROXY"), ev(&planned_target));
        assert_eq!(env_read(&w.env, "ALL_PROXY"), ev("http://orig.all:333"));
        assert_eq!(env_read(&w.env, "NO_PROXY"), ev("orig.np"));
        assert_eq!(w.env.write_count("HTTP_PROXY"), http_writes_before_rec + 1);
        assert_eq!(w.env.write_count("HTTPS_PROXY"), https_writes_before_rec);
        assert_eq!(w.env.delete_count("HTTPS_PROXY"), https_deletes_before_rec);
        assert!(!w.e().refresh(None).needs_recovery);
    }

    // Part 2: clean-journal write failure after partial abort -> durable AttemptedItems still gates recovery.
    {
        let w = World::new();
        w.env.seed("HTTP_PROXY", ev("http://orig.h1:55"));
        w.env.seed("HTTPS_PROXY", ev("http://orig.h2:66"));
        let draft = base_config();
        let target_https = draft.http_url();
        let inj = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let flag = inj.clone();
        let env_hook = w.env.clone();
        let th = target_https.clone();
        w.env.set_after_mutate(move |name, _val| {
            if flag.load(Ordering::SeqCst) && name == "HTTP_PROXY" {
                flag.store(false, Ordering::SeqCst);
                env_hook.seed("HTTPS_PROXY", ev(&th));
            }
        });
        let fail_clean_once = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let fc = fail_clean_once.clone();
        w.files.set_fail_on_write_content(move |path, content, _| {
            if !path.to_string_lossy().ends_with("state.json") || !fc.load(Ordering::SeqCst) {
                return false;
            }
            if let Ok(doc) = serde_json::from_str::<serde_json::Value>(content) {
                if doc.get("pending").is_some_and(|p| p.is_null()) {
                    fc.store(false, Ordering::SeqCst);
                    return true;
                }
            }
            false
        });
        let r = apply_default(w.e(), &draft);
        assert!(r.status == ApplyStatus::Failed && !r.is_success(), "abort with failed clean journal save leaves durable pending");
        assert!(w.e().refresh(None).needs_recovery, "NeedsRecovery true after clean journal save failure");
        w.files.clear_fail_on_write_content();
        let rec = w.e().recover_pending();
        assert!(rec.is_success() && rec.env_mutations == 0, "recovery is idempotent for already-restored item 1 and does zero env writes: {}", rec.message);
        assert_eq!(env_read(&w.env, "HTTP_PROXY"), ev("http://orig.h1:55"));
        assert_eq!(env_read(&w.env, "HTTPS_PROXY"), ev(&target_https));
        assert!(!w.e().refresh(None).needs_recovery);
    }

    // Part 3: Tampered AttemptedItems naming an unplanned variable -> treated as corrupted journal, refused without writes.
    {
        let mut w = World::new();
        w.env.seed("HTTP_PROXY", ev("http://orig:1"));
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let flag = fail.clone();
        w.env.set_fail_on_write(move |name, val| {
            flag.load(Ordering::SeqCst) && (name == "ALL_PROXY" || (name == "HTTP_PROXY" && val.value == "http://orig:1"))
        });
        let _ = apply_default(w.e(), &base_config());
        fail.store(false, Ordering::SeqCst);

        let mut node: serde_json::Value = serde_json::from_str(&w.files.read_text(&w.state_path())).unwrap();
        node["pending"]["attemptedItems"] = serde_json::json!(["NO_SUCH_VAR"]);
        w.files.put_raw(&w.state_path(), &serde_json::to_string(&node).unwrap());
        w.recreate_engine();
        assert!(w.e().refresh(None).state_corrupted, "unplanned entry in AttemptedItems rejected as corrupted journal");
        assert_eq!(w.e().recover_pending().status, ApplyStatus::CorruptedState, "RecoverPending refuses tampered AttemptedItems");
    }
}

// ---------------------------------------------------------------------------
// Additional 1:1 strictness coverage (named mutex vector, journal validation matrix, JSON casing)
// ---------------------------------------------------------------------------

#[test]
fn extra_mutex_name_vector_and_normalization() {
    let sub = r"Software\ProxyEnv2.IsolatedTests\Vec\Environment";
    for dir in [
        r"C:\Temp\ProxyEnvVec",
        r"C:\Temp\ProxyEnvVec\",
        r"C:\Temp\.\Sub\..\ProxyEnvVec",
        r"c:\temp\proxyenvvec",
        r"C:/Temp/ProxyEnvVec",
    ] {
        let data_dir = PathBuf::from(dir);
        let engine = ProxyEngine::new(
            Box::new(MemoryEnvStore::new()),
            Box::new(NullEnvironmentBroadcaster),
            Box::new(MockProtector),
            Box::new(FaultFileStore::default()),
            data_dir,
            sub,
            EngineOptions::default(),
        );
        if dir != r"c:\temp\proxyenvvec" {
            assert_eq!(engine.mutex_name(), r"Local\ProxyEnv2_57785A4F4660FFE44DFABFC5", "mutex vector mismatch for {dir}");
        } else {
            // Drive letter case normalized by GetFullPathNameW on Windows too — verify.
            assert_eq!(engine.mutex_name(), r"Local\ProxyEnv2_57785A4F4660FFE44DFABFC5");
        }
        assert!(!Path::new(r"C:\Temp\ProxyEnvVec").exists(), "test vector path must never be written");
    }
}

#[test]
fn extra_journal_validation_matrix_and_json_case_insensitivity() {
    // Build a valid baseline state.json via apply, then mutate specific fields to verify every check.
    let w = World::new();
    w.env.seed("NO_PROXY", ev("localhost"));
    assert!(apply_default(w.e(), &base_config()).is_success());
    let good_state: serde_json::Value =
        serde_json::from_str(&w.files.read_text(&w.state_path())).unwrap();

    let mutations_before = w.env.total_mutations();
    let bad_mutations: Vec<(&str, Box<dyn Fn(&mut serde_json::Value)>)> = vec![
        ("version 2", Box::new(|v| v["version"] = serde_json::json!(2))),
        ("version 0", Box::new(|v| v["version"] = serde_json::json!(0))),
        ("negative revision", Box::new(|v| v["revision"] = serde_json::json!(-1))),
        ("lastWritten null", Box::new(|v| v["lastWritten"] = serde_json::Value::Null)),
        ("lastWritten non-string kind 0", Box::new(|v| {
            for (_, sv) in v["lastWritten"].as_object_mut().unwrap() {
                sv["kind"] = serde_json::json!(0);
            }
        })),
        ("lastWritten kind 3", Box::new(|v| v["lastWritten"]["HTTP_PROXY"]["kind"] = serde_json::json!(3))),
        ("lastWritten missing with protectedValue", Box::new(|v| {
            v["lastWritten"]["HTTP_PROXY"]["exists"] = serde_json::json!(false);
        })),
        ("unknown variable key in lastWritten", Box::new(|v| {
            let lw = v["lastWritten"].as_object_mut().unwrap();
            let entry = lw.remove("NO_PROXY").unwrap();
            lw.insert("PATH".to_string(), entry);
        })),
        ("owned false with non-empty lastWritten", Box::new(|v| v["owned"] = serde_json::json!(false))),
        ("owned true without snapshot", Box::new(|v| v["snapshot"] = serde_json::Value::Null)),
        ("snapshot partial 3 keys", Box::new(|v| {
            v["snapshot"].as_object_mut().unwrap().remove("NO_PROXY");
        })),
        ("protectedValue null when exists true", Box::new(|v| {
            v["lastWritten"]["HTTP_PROXY"]["protectedValue"] = serde_json::Value::Null;
        })),
        ("corrupted UTF8 / invalid JSON", Box::new(|v| { *v = serde_json::Value::String("not-json".into()); })),
    ];

    for (label, f) in bad_mutations {
        let mut v = good_state.clone();
        f(&mut v);
        let text = if label == "corrupted UTF8 / invalid JSON" {
            "{ not valid json".to_string()
        } else {
            serde_json::to_string(&v).unwrap()
        };
        w.files.put_raw(&w.state_path(), &text);
        assert!(w.e().refresh(None).state_corrupted, "journal corruption case NOT detected: {label}");
        assert!(w.e().apply(&base_config(), ConflictMode::Fail, true, true, None).status == ApplyStatus::CorruptedState, "Apply not blocked for: {label}");
        assert!(w.e().apply(&cfg_mod(&base_config(), |c| c.enabled = false), ConflictMode::Fail, true, true, None).status == ApplyStatus::CorruptedState, "disable not blocked for: {label}");
        assert_eq!(w.files.read_text(&w.state_path()), text, "corrupted state must not be overwritten for: {label}");
    }

    // Explicit null vs omitted field defaults and PascalCase / mixed-case keys:
    // Restore lastWritten to {} and owned false -> valid.
    let valid_empty_lw = serde_json::json!({
        "VERSION": 1,
        "Revision": 7,
        "Owned": false,
        "LastWritten": {}
    });
    w.files.put_raw(&w.state_path(), &serde_json::to_string(&valid_empty_lw).unwrap());
    let v1 = w.e().refresh(None);
    assert!(!v1.state_corrupted && v1.revision == 7, "PascalCase/mixed-case JSON fields must deserialize case-insensitively");

    // lastWritten omitted -> C# property initializer `new()` gives empty dictionary -> valid, revision read.
    let omitted_lw = serde_json::json!({ "version": 1, "revision": 9, "owned": false });
    w.files.put_raw(&w.state_path(), &serde_json::to_string(&omitted_lw).unwrap());
    let v2 = w.e().refresh(None);
    assert!(!v2.state_corrupted && v2.revision == 9, "omitted lastWritten uses initializer default empty map");

    // pending: {} -> initializer defaults produce empty preBatch/planned/attemptedItems -> valid pending (NeedsRecovery).
    let empty_pending = serde_json::json!({ "version": 1, "owned": false, "lastWritten": {}, "pending": {} });
    w.files.put_raw(&w.state_path(), &serde_json::to_string(&empty_pending).unwrap());
    let v3 = w.e().refresh(None);
    assert!(!v3.state_corrupted && v3.needs_recovery, "pending empty object uses initializer defaults and sets NeedsRecovery");

    // pending with null attemptedItems -> corrupted.
    let null_attempted = serde_json::json!({ "version": 1, "owned": false, "lastWritten": {}, "pending": { "attemptedItems": null } });
    w.files.put_raw(&w.state_path(), &serde_json::to_string(&null_attempted).unwrap());
    assert!(w.e().refresh(None).state_corrupted, "explicit attemptedItems:null is corrupted");

    // pending preBatch/planned key-set mismatch -> corrupted.
    let mismatched_keys = serde_json::json!({
        "version": 1, "owned": false, "lastWritten": {},
        "pending": { "preBatch": { "HTTP_PROXY": { "exists": false, "kind": 1, "protectedValue": null } }, "planned": {}, "attemptedItems": [] }
    });
    w.files.put_raw(&w.state_path(), &serde_json::to_string(&mismatched_keys).unwrap());
    assert!(w.e().refresh(None).state_corrupted, "preBatch/planned key mismatch is corrupted");

    // Case-variant duplicate keys inside lastWritten that collapse to same canonical var: with owned=false lastWritten must be empty;
    // snapshot allowMissing true and requireAllFour exact 4 canonical keys even when casing differs.
    let lower_keys = serde_json::json!({
        "version": 1, "owned": true, "lastWritten": { "http_proxy": { "exists": true, "kind": 1, "protectedValue": good_state["lastWritten"]["HTTP_PROXY"]["protectedValue"] } },
        "snapshot": {
            "http_proxy": { "exists": false, "kind": 1, "protectedValue": null },
            "https_proxy": { "exists": false, "kind": 2, "protectedValue": null },
            "all_proxy": { "exists": false, "kind": 1, "protectedValue": null },
            "no_proxy": { "exists": true, "kind": 1, "protectedValue": good_state["snapshot"]["NO_PROXY"]["protectedValue"] }
        }
    });
    w.files.put_raw(&w.state_path(), &serde_json::to_string(&lower_keys).unwrap());
    assert!(!w.e().refresh(None).state_corrupted, "lowercase map keys canonicalized case-insensitively");
    assert_eq!(w.env.total_mutations(), mutations_before, "journal validation tests never write env");
}

#[test]
fn extra_config_dto_validation_and_casing() {
    let w = World::new();
    // PascalCase / mixedCase keys accepted, scheme socks5 preserved on load, omitted AuthProtected -> None.
    let mixed = serde_json::json!({
        "Version": 2, "Enabled": true, "HTTP": true, "HttpHost": "127.0.0.1", "httpPort": "7890",
        "Socks": true, "Scheme": "socks5", "REUSE": true, "SocksHost": "localhost", "socksPort": "1080",
        "Bypass": "localhost", "Auth": false, "Theme": "dark"
    });
    w.files.put_raw(&w.config_path(), &mixed.to_string());
    let v = w.e().refresh(None);
    assert!(v.has_saved_config && !v.config_corrupted);
    assert_eq!(v.saved_config.scheme, "socks5");
    assert_eq!(v.saved_config.theme, "dark");
    assert_eq!(v.saved_config.http_address.host, "127.0.0.1");

    // Explicit null on non-nullable string field -> corrupted; omitted -> default "" -> NOT corrupted.
    let null_host = serde_json::json!({ "version": 2, "httpHost": null });
    w.files.put_raw(&w.config_path(), &null_host.to_string());
    assert!(w.e().refresh(None).config_corrupted, "explicit httpHost:null is corrupted");

    let omitted_host = serde_json::json!({ "version": 2 });
    w.files.put_raw(&w.config_path(), &omitted_host.to_string());
    let v2 = w.e().refresh(None);
    assert!(!v2.config_corrupted && v2.has_saved_config, "omitted httpHost defaults to empty string, not null");
    assert_eq!(v2.saved_config.http_address.host, "");

    // Invalid version / scheme / theme -> corrupted.
    for bad in [
        serde_json::json!({ "version": 1 }),
        serde_json::json!({ "version": 3 }),
        serde_json::json!({ "scheme": "SOCKS5H" }),
        serde_json::json!({ "scheme": "socks4" }),
        serde_json::json!({ "theme": "Light" }),
        serde_json::json!({ "version": "2" }),
        serde_json::json!({ "enabled": null }),
        serde_json::Value::Null,
    ] {
        w.files.put_raw(&w.config_path(), &bad.to_string());
        assert!(w.e().refresh(None).config_corrupted, "bad config accepted: {bad}");
    }

    // CredentialsDto initializer defaults: omitted "p" -> "", explicit null "p" -> corrupted; empty authProtected -> skipped.
    let pass_omitted_json = "{\"u\":\"onlyuser\"}";
    let ap_ok = w.protector.protect(pass_omitted_json).unwrap();
    let mut cfg_node = serde_json::json!({ "version": 2 });
    cfg_node["authProtected"] = serde_json::Value::String(ap_ok);
    w.files.put_raw(&w.config_path(), &cfg_node.to_string());
    let vc = w.e().refresh(None);
    assert!(!vc.config_corrupted);
    assert_eq!(vc.saved_config.username, "onlyuser");
    assert_eq!(vc.saved_config.password, "");

    let ap_null_p = w.protector.protect(&"{\"u\":\"x\",\"p\":null}").unwrap();
    cfg_node["authProtected"] = serde_json::Value::String(ap_null_p);
    w.files.put_raw(&w.config_path(), &cfg_node.to_string());
    assert!(w.e().refresh(None).config_corrupted, "credentials p:null rejected");

    cfg_node["authProtected"] = serde_json::Value::String(String::new());
    w.files.put_raw(&w.config_path(), &cfg_node.to_string());
    assert!(!w.e().refresh(None).config_corrupted, "empty authProtected skipped without decrypt");

    // username or password non-empty even when Auth=false still writes authProtected (C# WriteConfigDto).
    let c_noauth_with_user = cfg_mod(&base_config(), |c| {
        c.enabled = false;
        c.auth = false;
        c.username = "SavedUserEvenWhenAuthOff".to_string();
        c.password = String::new();
    });
    assert!(apply_default(w.e(), &c_noauth_with_user).is_success());
    let saved_text = w.files.read_text(&w.config_path());
    let parsed: serde_json::Value = serde_json::from_str(&saved_text).unwrap();
    assert!(parsed["authProtected"].is_string());
    assert!(!saved_text.contains("SavedUserEvenWhenAuthOff"));
    // Strict camelCase keys and 2-space WriteIndented formatting, field order matching C# DTO.
    assert!(saved_text.starts_with("{\r\n  \"version\": 2,\r\n  \"enabled\": false,"), "camelCase + STJ indent + field order: {saved_text}");
}

// ---------------------------------------------------------------------------
// Independent review (Sol high) regression tests — items 1–9
// ---------------------------------------------------------------------------

#[test]
fn review_01_upper_invariant_mutex_vectors_for_sharp_s_dotless_i_and_greek() {
    // Vectors computed live via C# .NET 10 (dir.TrimEnd('\\').ToUpperInvariant() + "|" + key.ToUpperInvariant()):
    // dir=C:\Temp\ProxyEnvßVec key=Software\ProxyEnv2.IsolatedTests\Vec\Environment -> 408E84CD1E166C9463E7F40C
    // dir=C:\Temp\ProxyEnvıVec key=Software\ProxyEnv2.IsolatedTests\ß\ıſ\Environment -> F773140B799915BDEA048813
    // dir=C:\Temp\ProxýΣςVec key=Software\ProxyEnv2.IsolatedTests\Σ\Environment -> 026290C37D5269B345BB921F
    let cases = [
        (
            r"C:\Temp\ProxyEnvßVec",
            r"Software\ProxyEnv2.IsolatedTests\Vec\Environment",
            r"Local\ProxyEnv2_408E84CD1E166C9463E7F40C",
        ),
        (
            r"C:\Temp\ProxyEnvıVec",
            r"Software\ProxyEnv2.IsolatedTests\ß\ıſ\Environment",
            r"Local\ProxyEnv2_F773140B799915BDEA048813",
        ),
        (
            r"C:\Temp\ProxýΣςVec",
            r"Software\ProxyEnv2.IsolatedTests\Σ\Environment",
            r"Local\ProxyEnv2_026290C37D5269B345BB921F",
        ),
    ];
    for (dir, key, expected) in cases {
        let e = ProxyEngine::new(
            Box::new(MemoryEnvStore::new()),
            Box::new(NullEnvironmentBroadcaster),
            Box::new(MockProtector),
            Box::new(FaultFileStore::default()),
            PathBuf::from(dir),
            key,
            EngineOptions::default(),
        );
        assert_eq!(e.mutex_name(), expected, "C# ToUpperInvariant mutex parity for {dir} / {key}");
        assert!(!Path::new(dir).exists(), "pure string vector must not touch disk");
    }

    use proxyenv_core::platform::upper_invariant;
    assert_eq!(upper_invariant("ßıſﬁαςé"), "ßıSﬁΑΣÉ", "C# ToUpperInvariant simple mappings");
}

#[test]
fn review_02_engine_view_debug_never_leaks_credentials() {
    let w = World::new();
    let user = "ReviewDbgUser_7f31_unique";
    let pass = "ReviewDbgPass_9z82_Q_unique!";
    let draft = cfg_mod(&base_config(), |c| {
        c.auth = true;
        c.username = user.to_string();
        c.password = pass.to_string();
    });
    assert!(apply_default(w.e(), &draft).is_success());

    let d1 = format!("{:?}", w.e().refresh(None));
    let d2 = format!("{:?}", w.e().reload_saved(None));
    for dbg in [&d1, &d2] {
        assert!(!dbg.contains(pass), "EngineView Debug leaked password plaintext");
        assert!(!dbg.contains(user), "EngineView Debug leaked username plaintext");
    }
}

#[test]
fn review_03_backup_move_failure_preserves_original_config_and_preexisting_bak() {
    // Case A: pure config-only confirmed backup when Move fails -> original bytes + pre-existing .bak intact.
    let w = World::new();
    const GARBAGE: &str = "{ ORIGINAL_CORRUPTED_CONFIG_BYTES_77 : not json";
    let old_bak = w.data_dir.join("config.json.corrupt-20260101010101-aaaaaa.bak");
    w.files.put_raw(&w.config_path(), GARBAGE);
    w.files.put_raw(&old_bak, "PREEXISTING_OLD_BACKUP_CONTENT_SENTINEL");

    let fail_all_bak_moves = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let fflag = fail_all_bak_moves.clone();
    w.files.set_fail_on_move(move |_src, dst| {
        fflag.load(Ordering::SeqCst) && dst.to_string_lossy().ends_with(".bak")
    });

    let dis_draft = cfg_mod(&base_config(), |c| c.enabled = false);
    let r = w.e().apply(&dis_draft, ConflictMode::Fail, true, false, None);
    assert!(!r.is_success(), "Move failure must not report success");
    assert_eq!(r.status, ApplyStatus::Failed);
    assert_eq!(w.files.read_text(&w.config_path()), GARBAGE, "original corrupted config.json bytes must remain byte-identical");
    assert!(w.files.exists_path(&old_bak), "pre-existing .bak must not be moved away");
    assert_eq!(w.files.read_text(&old_bak), "PREEXISTING_OLD_BACKUP_CONTENT_SENTINEL", "pre-existing .bak must never replace config.json");
    assert_eq!(w.env.total_mutations(), 0);

    // Also non-config-only apply with partial env writes that must roll back cleanly, config + old .bak intact.
    let w2 = World::new();
    w2.files.put_raw(&w2.config_path(), GARBAGE);
    let old_bak2 = w2.data_dir.join("config.json.corrupt-20260101010101-bbbbbb.bak");
    w2.files.put_raw(&old_bak2, "OLD_BAK_2_SENTINEL");
    w2.env.seed("NO_PROXY", ev("orig.np"));
    w2.files.set_fail_on_move(|_src, dst| dst.to_string_lossy().ends_with(".bak"));
    let r2 = w2.e().apply(&cfg_mod(&base_config(), |c| c.enabled = true), ConflictMode::Fail, true, false, None);
    assert_eq!(r2.status, ApplyStatus::Failed);
    assert_eq!(w2.files.read_text(&w2.config_path()), GARBAGE, "enabled draft Move failure still keeps original config.json untouched");
    assert_eq!(w2.files.read_text(&old_bak2), "OLD_BAK_2_SENTINEL");
    assert_eq!(env_read(&w2.env, "NO_PROXY").value, "orig.np", "env restored on rollback");

    // Case B: with move allowed, apply succeeds, pre-existing .bak is never overwritten, and new backup holds exact garbage.
    w.files.hooks.lock().unwrap_or_else(|e| e.into_inner()).fail_on_move = None;
    let ok = w.e().apply(&dis_draft, ConflictMode::Fail, true, false, None);
    assert!(ok.is_success(), "retry after move fault cleared succeeds: {}", ok.message);
    let baks = w.files.matching_files(&w.data_dir, "config.json.corrupt-", ".bak");
    assert_eq!(baks.len(), 2, "new unique backup created alongside pre-existing .bak without collision");
    assert!(baks.iter().any(|p| w.files.read_text(p) == "PREEXISTING_OLD_BACKUP_CONTENT_SENTINEL"));
    assert!(baks.iter().any(|p| w.files.read_text(p) == GARBAGE));
}

#[derive(Clone)]
struct CollisionExistsFileStore {
    inner: FaultFileStore,
    fake_hits_remaining: Arc<std::sync::atomic::AtomicUsize>,
}

impl FileStore for CollisionExistsFileStore {
    fn exists(&self, path: &Path) -> bool {
        // Simulate first N candidate .bak existence probes reporting an existing collision,
        // while all other paths delegate normally.
        let fname = path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        if fname.starts_with("config.json.corrupt-") && fname.ends_with(".bak") {
            let cur = self.fake_hits_remaining.load(Ordering::SeqCst);
            if cur > 0 {
                self.fake_hits_remaining.fetch_sub(1, Ordering::SeqCst);
                return true;
            }
        }
        self.inner.exists(path)
    }
    fn read_to_string(&self, path: &Path) -> io::Result<String> { self.inner.read_to_string(path) }
    fn write_atomic(&self, path: &Path, content: &str) -> io::Result<()> { self.inner.write_atomic(path, content) }
    fn delete(&self, path: &Path) -> io::Result<()> { self.inner.delete(path) }
    fn move_file(&self, source: &Path, dest: &Path) -> io::Result<()> { self.inner.move_file(source, dest) }
}

#[test]
fn review_03a_backup_name_collision_retries_until_unused_name() {
    let files = FaultFileStore::default();
    let dir = PathBuf::from(format!("C:\\ProxyEnvUnitTests\\{}", unique_tag()));
    let cfg_path = dir.join("config.json");
    files.put_raw(&cfg_path, "{ collision-test-garbage }");
    let wrapped = CollisionExistsFileStore {
        inner: files.clone(),
        fake_hits_remaining: Arc::new(std::sync::atomic::AtomicUsize::new(3)),
    };
    let e = ProxyEngine::new(
        Box::new(MemoryEnvStore::new()),
        Box::new(NullEnvironmentBroadcaster),
        Box::new(MockProtector),
        Box::new(wrapped),
        dir.clone(),
        "Environment",
        EngineOptions::default(),
    );
    let dis = cfg_mod(&base_config(), |c| c.enabled = false);
    let r = e.apply(&dis, ConflictMode::Fail, true, false, None);
    assert!(r.is_success(), "collision probing must retry until a fresh backup name: {}", r.message);
    let baks = files.matching_files(&dir, "config.json.corrupt-", ".bak");
    assert_eq!(baks.len(), 1, "exactly one real new backup written");
    assert_eq!(files.read_text(&baks[0]), "{ collision-test-garbage }");
    let new_cfg: serde_json::Value = serde_json::from_str(&files.read_text(&cfg_path)).unwrap();
    assert_eq!(new_cfg["enabled"], serde_json::json!(false), "new config.json holds new config while garbage preserved in new .bak");
}

#[test]
fn review_03c_recover_pending_backup_and_previous_config_branches_match_csharp() {
    // Branch A (C# ProxyEngine.cs:525-533 1:1): pending.backupName != null and .bak exists:
    // restore .bak over config.json (which is the batch's new config in the crash window) and succeed.
    let w = World::new();
    let bak_name = "config.json.corrupt-20261231120000-abcdef.bak";
    let bak_path = w.data_dir.join(bak_name);
    // New valid config.json written by batch before crash (LoadConfig parses it as non-corrupted).
    let new_cfg_json = serde_json::json!({
        "version": 2, "enabled": true, "http": true, "httpHost": "127.0.0.1", "httpPort": "7890",
        "socks": true, "scheme": "socks5h", "reuse": true, "socksHost": "localhost", "socksPort": "7890",
        "bypass": "localhost,127.0.0.1", "auth": false, "theme": "system", "authProtected": null
    })
    .to_string();
    w.files.put_raw(&w.config_path(), &new_cfg_json);
    w.files.put_raw(&bak_path, "ORIGINAL_BACKUP_CONTENT_FROM_BAK");

    let state = serde_json::json!({
        "version": 1, "revision": 5, "owned": false, "snapshot": null,
        "lastWritten": {},
        "pending": {
            "preBatch": {}, "planned": {}, "attemptedItems": [],
            "hadPreviousConfig": false, "previousConfig": null, "backupName": bak_name
        }
    });
    w.files.put_raw(&w.state_path(), &state.to_string());

    let view = w.e().refresh(None);
    assert!(view.needs_recovery && !view.state_corrupted);
    let rec = w.e().recover_pending();
    assert!(rec.is_success(), "C# RecoverPending restores .bak over new config.json and succeeds: {}", rec.message);
    assert_eq!(w.files.read_text(&w.config_path()), "ORIGINAL_BACKUP_CONTENT_FROM_BAK");
    assert!(!w.files.exists_path(&bak_path), ".bak moved back to config.json");
    assert!(!w.e().refresh(None).needs_recovery);

    // Branch B: backupName present but .bak absent on disk -> C# leaves config.json alone and clears Pending.
    let w_b = World::new();
    w_b.files.put_raw(&w_b.config_path(), "CURRENT CONFIG KEPT");
    let mut state_b = state.clone();
    state_b["pending"]["backupName"] = serde_json::json!("config.json.corrupt-20261231120000-bbbbbb.bak");
    w_b.files.put_raw(&w_b.state_path(), &state_b.to_string());
    let rb = w_b.e().recover_pending();
    assert!(rb.is_success());
    assert_eq!(w_b.files.read_text(&w_b.config_path()), "CURRENT CONFIG KEPT");
    assert!(!w_b.e().refresh(None).needs_recovery);

    // Branch C (C# lines 535-540): backupName == null and hadPreviousConfig with previousConfig DTO
    // restores previousConfig even when config.json currently exists with another value.
    let w_c = World::new();
    let prev_dto = serde_json::json!({
        "version": 2, "enabled": false, "http": true, "httpHost": "prev.host.local", "httpPort": "1111",
        "socks": false, "scheme": "socks5h", "reuse": true, "socksHost": "localhost", "socksPort": "1080",
        "bypass": "prev", "auth": false, "theme": "dark", "authProtected": null
    });
    let other_cfg = serde_json::json!({
        "version": 2, "enabled": true, "http": true, "httpHost": "127.0.0.1", "httpPort": "7890",
        "socks": true, "scheme": "socks5h", "reuse": true, "socksHost": "localhost", "socksPort": "7890",
        "bypass": "localhost,127.0.0.1", "auth": false, "theme": "system", "authProtected": null
    });
    w_c.files.put_raw(&w_c.config_path(), &other_cfg.to_string());
    let state_c = serde_json::json!({
        "version": 1, "revision": 9, "owned": false, "snapshot": null,
        "lastWritten": {},
        "pending": {
            "preBatch": {}, "planned": {}, "attemptedItems": [],
            "hadPreviousConfig": true, "previousConfig": prev_dto, "backupName": null
        }
    });
    w_c.files.put_raw(&w_c.state_path(), &state_c.to_string());
    let rc = w_c.e().recover_pending();
    assert!(rc.is_success(), "previousConfig restored over existing new config.json: {}", rc.message);
    let v_after = w_c.e().reload_saved(None);
    assert!(!v_after.state_corrupted && v_after.has_saved_config);
    assert_eq!(v_after.saved_config.http_address.host, "prev.host.local");
    assert_eq!(v_after.saved_config.http_address.port, "1111");
    assert!(!v_after.saved_config.enabled && !v_after.needs_recovery);
}

#[test]
fn review_04_json_maxdepth_64_boundary_and_double_bom_string() {
    let w = World::new();
    // Build state.json with extra array depth: root '{' is depth 1, so N nested '[' -> innermost '[' at depth N+1.
    for (inner_brackets, expect_ok) in [(63usize, true), (64usize, false)] {
        let mut extra = "[".repeat(inner_brackets);
        extra.push_str(&"]".repeat(inner_brackets));
        let s = "{\"version\":1,\"revision\":11,\"owned\":false,\"lastWritten\":{},\"extra\":"
            .to_string()
            + &extra
            + "}";
        w.files.put_raw(&w.state_path(), &s);
        let view = w.e().refresh(None);
        assert_eq!(view.state_corrupted, !expect_ok, "STJ MaxDepth=64 parity for {} nested '[' (innermost depth {})", inner_brackets, inner_brackets + 1);
        assert_eq!(view.revision, if expect_ok { 11 } else { 0 });
    }

    // Strings with many '[' and escaped quotes do not add depth (STJ ignores string contents).
    let tricky = "{\"version\":1,\"revision\":12,\"owned\":false,\"lastWritten\":{},\"extra\":\""
        .to_string()
        + &"[".repeat(300)
        + "\\\"}]"
        + "\"}";
    w.files.put_raw(&w.state_path(), &tricky);
    let v = w.e().refresh(None);
    assert!(!v.state_corrupted && v.revision == 12, "brackets/quotes inside string literal ignored for depth");

    // Leading U+FEFF inside string (e.g. 2nd BOM left after reader consumed 1st BOM) must fail.
    w.files.put_raw(&w.state_path(), "\u{FEFF}{\"version\":1,\"revision\":3,\"lastWritten\":{}}");
    assert!(w.e().refresh(None).state_corrupted, "leading U+FEFF in string rejected");
    w.files.put_raw(&w.state_path(), "{\"version\":1,\"revision\":3,\"lastWritten\":{}}\u{FEFF}");
    assert!(w.e().refresh(None).state_corrupted, "trailing U+FEFF in string rejected");
    w.files.put_raw(&w.config_path(), "\u{FEFF}{\"version\":2}");
    assert!(w.e().refresh(None).config_corrupted, "config.json leading U+FEFF rejected");

    // Credentials JSON inside authProtected also passes through STJ MaxDepth=64.
    let mut deep_inner = "[".repeat(64);
    deep_inner.push_str(&"]".repeat(64)); // root object {=1 + 64 arrays -> innermost depth 65
    let cred_deep65 = "{\"u\":\"a\",\"p\":\"b\",\"extra\":".to_string() + &deep_inner + "}";
    let ap65 = w.protector.protect(&cred_deep65).unwrap();
    let mut cfg65 = serde_json::json!({ "version": 2 });
    cfg65["authProtected"] = serde_json::Value::String(ap65);
    w.files.put_raw(&w.config_path(), &cfg65.to_string());
    assert!(w.e().refresh(None).config_corrupted, "decrypted credentials JSON depth 65 rejected");

    let mut deep64_inner = "[".repeat(63);
    deep64_inner.push_str(&"]".repeat(63)); // innermost depth 64
    let cred_deep64 = "{\"u\":\"okuser\",\"p\":\"\",\"extra\":".to_string() + &deep64_inner + "}";
    let ap64 = w.protector.protect(&cred_deep64).unwrap();
    cfg65["authProtected"] = serde_json::Value::String(ap64);
    w.files.put_raw(&w.config_path(), &cfg65.to_string());
    let vd = w.e().refresh(None);
    assert!(!vd.config_corrupted && vd.saved_config.username == "okuser", "credentials JSON depth 64 accepted");
}

#[test]
fn review_04_real_files_single_vs_double_bom_match_csharp_probe() {
    let g = IsolatedRegDirGuard::new("dblbom");
    let cfg_body = "{\"version\":2,\"enabled\":false,\"http\":true,\"httpHost\":\"127.0.0.1\",\"httpPort\":\"7890\",\"socks\":true,\"scheme\":\"socks5h\",\"reuse\":true,\"socksHost\":\"localhost\",\"socksPort\":\"7890\",\"bypass\":\"localhost\",\"auth\":false,\"theme\":\"system\"}";
    let st_body = "{\"version\":1,\"revision\":5,\"owned\":false,\"lastWritten\":{}}";
    let bom = [0xEFu8, 0xBB, 0xBF];

    // Double BOM files: C# probe gave ConfigCorrupted=True, StateCorrupted=True, Revision=0.
    let mut cfg_bytes = bom.to_vec();
    cfg_bytes.extend_from_slice(&bom);
    cfg_bytes.extend_from_slice(cfg_body.as_bytes());
    let mut st_bytes = bom.to_vec();
    st_bytes.extend_from_slice(&bom);
    st_bytes.extend_from_slice(st_body.as_bytes());
    std::fs::write(g.data_dir.join("config.json"), &cfg_bytes).unwrap();
    std::fs::write(g.data_dir.join("state.json"), &st_bytes).unwrap();

    {
        let e = ProxyEngine::new(
            Box::new(RegistryEnvironmentStore::new(&g.env_subkey).unwrap()),
            Box::new(NullEnvironmentBroadcaster),
            Box::new(DpapiProtector::new()),
            Box::new(PhysicalFileStore::new()),
            g.data_dir.clone(),
            &g.env_subkey,
            EngineOptions::default(),
        );
        let v = e.refresh(None);
        assert!(v.config_corrupted && v.state_corrupted && v.revision == 0, "double-BOM real files must match C# (True, True, 0)");
    }

    // Single BOM files: C# probe gave ConfigCorrupted=False, StateCorrupted=False, Revision=5.
    let mut one_cfg = bom.to_vec();
    one_cfg.extend_from_slice(cfg_body.as_bytes());
    let mut one_st = bom.to_vec();
    one_st.extend_from_slice(st_body.as_bytes());
    std::fs::write(g.data_dir.join("config.json"), &one_cfg).unwrap();
    std::fs::write(g.data_dir.join("state.json"), &one_st).unwrap();

    {
        let e = ProxyEngine::new(
            Box::new(RegistryEnvironmentStore::new(&g.env_subkey).unwrap()),
            Box::new(NullEnvironmentBroadcaster),
            Box::new(DpapiProtector::new()),
            Box::new(PhysicalFileStore::new()),
            g.data_dir.clone(),
            &g.env_subkey,
            EngineOptions::default(),
        );
        let v = e.refresh(None);
        assert!(!v.config_corrupted && !v.state_corrupted && v.revision == 5, "single-BOM real files must match C# (False, False, 5)");
    }
    g.verify_real_untouched();
}

struct ReentrantEnvStore {
    inner: MemoryEnvStore,
    slot: Arc<OnceLock<std::sync::Weak<ProxyEngine>>>,
    fired: Arc<std::sync::atomic::AtomicBool>,
    callback_done: Arc<std::sync::atomic::AtomicBool>,
}

impl EnvironmentStore for ReentrantEnvStore {
    fn read(&self, name: &str) -> io::Result<EnvValue> {
        if !self.fired.swap(true, Ordering::SeqCst) {
            if let Some(engine) = self.slot.get().and_then(|w| w.upgrade()) {
                let view = engine.refresh(None);
                assert!(!view.state_corrupted && !view.config_corrupted, "reentrant refresh view clean");
                self.callback_done.store(true, Ordering::SeqCst);
            }
        }
        self.inner.read(name)
    }
    fn write(&self, name: &str, value: &str, kind: EnvValueKind) -> io::Result<()> {
        self.inner.write(name, value, kind)
    }
    fn delete(&self, name: &str) -> io::Result<()> {
        self.inner.delete(name)
    }
}

#[test]
fn review_05_same_thread_reentrant_refresh_from_env_read_completes_without_deadlock() {
    let slot: Arc<OnceLock<std::sync::Weak<ProxyEngine>>> = Arc::new(OnceLock::new());
    let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cb_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let store = ReentrantEnvStore {
        inner: MemoryEnvStore::new(),
        slot: slot.clone(),
        fired: fired.clone(),
        callback_done: cb_done.clone(),
    };
    let data_dir = PathBuf::from(format!("C:\\ProxyEnvUnitTests\\{}", unique_tag()));
    let engine = Arc::new(ProxyEngine::new(
        Box::new(store),
        Box::new(NullEnvironmentBroadcaster),
        Box::new(MockProtector),
        Box::new(FaultFileStore::default()),
        data_dir,
        "Environment",
        EngineOptions { lock_timeout_ms: Some(0) },
    ));
    slot.set(Arc::downgrade(&engine)).unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let e_worker = engine.clone();
    let handle = std::thread::spawn(move || {
        let r = e_worker.apply(&ProxyConfig::initial(), ConflictMode::Fail, false, false, None);
        let _ = tx.send(r);
    });
    // Must finish within 5s (fails with timeout instead of hanging cargo test if deadlocked).
    let r = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("reentrant Refresh inside EnvironmentStore::read deadlocked (>5s)");
    assert!(r.is_success(), "reentrant apply should succeed like C# Monitor: {}", r.message);
    assert!(fired.load(Ordering::SeqCst) && cb_done.load(Ordering::SeqCst), "callback refresh actually executed and completed");
    handle.join().unwrap();
}

struct BlockingGateEnvStore {
    inner: MemoryEnvStore,
    block_first: Arc<std::sync::atomic::AtomicBool>,
    entered_tx: std::sync::mpsc::Sender<()>,
    release_rx: Arc<Mutex<std::sync::mpsc::Receiver<()>>>,
    active_reads: Arc<AtomicI32>,
    max_active_reads: Arc<AtomicI32>,
}

struct ReadActiveGuard {
    counter: Arc<AtomicI32>,
}
impl Drop for ReadActiveGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}

impl EnvironmentStore for BlockingGateEnvStore {
    fn read(&self, name: &str) -> io::Result<EnvValue> {
        let cur = self.active_reads.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active_reads.fetch_max(cur, Ordering::SeqCst);
        let _g = ReadActiveGuard { counter: self.active_reads.clone() };
        if self.block_first.swap(false, Ordering::SeqCst) {
            let _ = self.entered_tx.send(());
            let rx = self.release_rx.lock().unwrap_or_else(|e| e.into_inner());
            let _ = rx.recv_timeout(Duration::from_secs(3));
        }
        self.inner.read(name)
    }
    fn write(&self, name: &str, value: &str, kind: EnvValueKind) -> io::Result<()> {
        self.inner.write(name, value, kind)
    }
    fn delete(&self, name: &str) -> io::Result<()> {
        self.inner.delete(name)
    }
}

#[test]
fn review_05_cross_thread_gate_mutual_exclusion_and_expected_revision_lock_not_held() {
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let max_active = Arc::new(AtomicI32::new(0));
    let store = BlockingGateEnvStore {
        inner: MemoryEnvStore::new(),
        block_first: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        entered_tx,
        release_rx: Arc::new(Mutex::new(release_rx)),
        active_reads: Arc::new(AtomicI32::new(0)),
        max_active_reads: max_active.clone(),
    };
    let engine = Arc::new(ProxyEngine::new(
        Box::new(store),
        Box::new(NullEnvironmentBroadcaster),
        Box::new(MockProtector),
        Box::new(FaultFileStore::default()),
        PathBuf::from(format!("C:\\ProxyEnvUnitTests\\{}", unique_tag())),
        "Environment",
        EngineOptions::default(),
    ));

    let e1 = engine.clone();
    let t1 = std::thread::spawn(move || { e1.refresh(None) });
    entered_rx.recv_timeout(Duration::from_secs(2)).expect("thread 1 entered env read");

    // While thread 1 holds inner gate, thread 2 must block on gate.
    let e2 = engine.clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let t2 = std::thread::spawn(move || {
        let v = e2.refresh(None);
        let _ = done_tx.send(v.revision);
    });
    assert!(done_rx.recv_timeout(Duration::from_millis(150)).is_err(), "thread 2 must not enter gate concurrently with thread 1");
    assert_eq!(max_active.load(Ordering::SeqCst), 1, "only one thread inside EnvironmentStore::read at a time");

    release_tx.send(()).unwrap();
    t1.join().unwrap();
    done_rx.recv_timeout(Duration::from_secs(3)).expect("thread 2 completes after thread 1 releases gate");
    t2.join().unwrap();
    assert_eq!(max_active.load(Ordering::SeqCst), 1);
}

#[test]
fn review_06_revision_i64_max_never_overflows_or_writes_on_apply_or_recover() {
    // Apply with i64::MAX revision and work to do -> Failed before any env/config/journal write.
    let w = World::new();
    let state_text = "{\"version\":1,\"revision\":9223372036854775807,\"owned\":false,\"snapshot\":null,\"lastWritten\":{},\"pending\":null}";
    w.files.put_raw(&w.state_path(), state_text);
    let v_init = w.e().reload_saved(None);
    assert!(!v_init.state_corrupted && v_init.revision == i64::MAX);

    let r = apply_default(w.e(), &base_config());
    assert_eq!(r.status, ApplyStatus::Failed, "i64::MAX revision apply must fail safely, not wrap negative: {}", r.message);
    assert_eq!(r.env_mutations, 0);
    assert!(!r.rolled_back);
    assert_eq!(w.env.total_mutations(), 0, "zero env mutations on overflow refusal");
    assert_eq!(w.files.read_text(&w.state_path()), state_text, "original state.json unchanged (never negative revision)");
    assert!(!w.files.exists_path(&w.config_path()), "config.json not created on overflow refusal");
    assert!(!w.e().refresh(None).state_corrupted, "journal remains valid and uncorrupted");

    // RecoverPending with an already-persisted legal i64::MAX Pending (round-3 hardening):
    // recovers in one pass with saturating revision = i64::MAX (never negative) and clears Pending.
    let w2 = World::new();
    w2.env.seed("HTTP_PROXY", ev("http://target-equal:1"));
    let protected = w2.protector.protect("http://target-equal:1").unwrap();
    let state2 = serde_json::json!({
        "version": 1, "revision": 9223372036854775807_i64, "owned": false, "snapshot": null,
        "lastWritten": {},
        "pending": {
            "preBatch": { "HTTP_PROXY": { "exists": false, "kind": 1, "protectedValue": null } },
            "planned": { "HTTP_PROXY": { "exists": true, "kind": 1, "protectedValue": protected } },
            "attemptedItems": ["HTTP_PROXY"],
            "hadPreviousConfig": false, "previousConfig": null, "backupName": null
        }
    });
    w2.files.put_raw(&w2.state_path(), &state2.to_string());
    assert!(w2.e().refresh(None).needs_recovery);

    let rec = w2.e().recover_pending();
    assert!(rec.is_success(), "legal MAX Pending recovers to Success via saturating revision: {}", rec.message);
    assert!(!env_read(&w2.env, "HTTP_PROXY").exists, "HTTP_PROXY rolled back to preBatch missing");
    assert!(!w2.e().refresh(None).needs_recovery && !w2.e().refresh(None).state_corrupted);
    let reloaded2 = w2.e().reload_saved(None);
    assert_eq!(reloaded2.revision, i64::MAX);
    let st_after = w2.files.read_text(&w2.state_path());
    assert!(st_after.contains("\"revision\": 9223372036854775807"), "revision stays MAX on disk, never negative");

    // No-op branches that do NOT advance revision still succeed (C# no-op semantics preserved).
    let w3 = World::new();
    w3.files.put_raw(&w3.state_path(), state_text);
    let rec_noop = w3.e().recover_pending();
    assert!(rec_noop.is_success() && rec_noop.message == "当前没有需要恢复的环境更改。");
    // Seed matching disabled config.json and matching env (both missing/unmanaged), reload baseline at i64::MAX:
    let dis = cfg_mod(&base_config(), |c| c.enabled = false);
    let cfg_dto_json = serde_json::json!({
        "version": 2, "enabled": false, "http": true, "httpHost": "127.0.0.1", "httpPort": "7890",
        "socks": true, "scheme": "socks5h", "reuse": true, "socksHost": "localhost", "socksPort": "7890",
        "bypass": "localhost,127.0.0.1", "auth": false, "theme": "system", "authProtected": null
    });
    w3.files.put_raw(&w3.config_path(), &cfg_dto_json.to_string());
    w3.e().reload_saved(None);
    let noop_r = apply_default(w3.e(), &dis);
    assert!(noop_r.is_success() && noop_r.message == "配置与环境变量均已一致，无需写入。", "no-op apply needs no revision bump: {}", noop_r.message);
}

#[test]
fn review_07_json_duplicates_null_semantics_minus_zero_and_1e400() {
    let w = World::new();
    // 7a reference fields: null then valid object -> valid; valid then null -> null (LoadJournal check fails).
    w.files.put_raw(&w.state_path(), "{\"version\":1,\"lastWritten\":null,\"lastWritten\":{},\"owned\":false}");
    assert!(!w.e().refresh(None).state_corrupted, "lastWritten null-then-object keeps later object like C#");
    w.files.put_raw(&w.state_path(), "{\"version\":1,\"lastWritten\":{},\"lastWritten\":null,\"owned\":false}");
    assert!(w.e().refresh(None).state_corrupted, "lastWritten object-then-null ends null -> corrupted");

    // previousConfig (ConfigDto reference) null-then-object vs object-then-null in pending.
    let prev_ok = "{\"version\":2}";
    let p1 = "{\"version\":1,\"owned\":false,\"lastWritten\":{},\"pending\":{\"preBatch\":{},\"planned\":{},\"attemptedItems\":[],\"hadPreviousConfig\":true,\"previousConfig\":null,\"previousConfig\":"
        .to_string() + prev_ok + "}}";
    w.files.put_raw(&w.state_path(), &p1);
    assert!(!w.e().refresh(None).state_corrupted, "pending.previousConfig null-then-object keeps later object");
    let p2 = "{\"version\":1,\"owned\":false,\"lastWritten\":{},\"pending\":{\"preBatch\":{},\"planned\":{},\"attemptedItems\":[],\"hadPreviousConfig\":true,\"previousConfig\":"
        .to_string() + prev_ok + ",\"previousConfig\":null}}";
    w.files.put_raw(&w.state_path(), &p2);
    assert!(w.e().refresh(None).state_corrupted, "pending.previousConfig object-then-null fails hadPreviousConfig non-null check");

    // Value types reject null/wrong type immediately even if a later duplicate is valid.
    for s in [
        "{\"version\":1,\"owned\":null,\"owned\":false,\"lastWritten\":{}}",
        "{\"version\":\"bad\",\"version\":1,\"lastWritten\":{}}",
        "{\"version\":1,\"lastWritten\":5,\"lastWritten\":{},\"owned\":false}",
    ] {
        w.files.put_raw(&w.state_path(), s);
        assert!(w.e().refresh(None).state_corrupted, "immediate STJ type/null rejection failed for: {s}");
    }

    // Config string field null-then-value valid, value-then-null ends null -> corrupted.
    w.files.put_raw(&w.config_path(), "{\"version\":2,\"httpHost\":null,\"httpHost\":\"127.0.0.1\"}");
    assert!(!w.e().refresh(None).config_corrupted && w.e().refresh(None).saved_config.http_address.host == "127.0.0.1");
    w.files.put_raw(&w.config_path(), "{\"version\":2,\"httpHost\":\"127.0.0.1\",\"httpHost\":null}");
    assert!(w.e().refresh(None).config_corrupted);

    // 7b "-0" accepted for revision (-0 -> 0); "1.0"/"1e2" rejected for revision and kind.
    w.files.put_raw(&w.state_path(), "{\"version\":1,\"revision\":-0,\"owned\":false,\"lastWritten\":{}}");
    let vm0 = w.e().refresh(None);
    assert!(!vm0.state_corrupted && vm0.revision == 0, "C# STJ long accepts -0 as 0");
    for bad_rev in ["\"revision\":1.0", "\"revision\":1e2", "\"revision\":1E2", "\"revision\":-0.0"] {
        let s = "{\"version\":1,\"owned\":false,\"lastWritten\":{},".to_string() + bad_rev + "}";
        w.files.put_raw(&w.state_path(), &s);
        assert!(w.e().refresh(None).state_corrupted, "STJ long must reject non-integer token: {bad_rev}");
    }
    // kind tokens tested in pending preBatch/planned (allowMissing=true); kind 1e0/1.0 rejected, kind -0 -> 0 rejected.
    let kind_base = "{\"version\":1,\"revision\":0,\"owned\":false,\"lastWritten\":{},\"pending\":{\"preBatch\":{\"HTTP_PROXY\":{\"exists\":false,\"kind\":KVAL,\"protectedValue\":null}},\"planned\":{\"HTTP_PROXY\":{\"exists\":false,\"kind\":KVAL,\"protectedValue\":null}},\"attemptedItems\":[]}}";
    for (kv, ok) in [("1", true), ("2", true), ("-0", false), ("1.0", false), ("1e0", false)] {
        w.files.put_raw(&w.state_path(), kind_base.replace("KVAL", kv).as_str());
        assert_eq!(!w.e().refresh(None).state_corrupted, ok, "kind token {kv} parity");
    }

    // 7c: quiet revision (JsonDocument) skips unknown 1e400 without failing and is case-sensitive on "revision".
    // Constructor baseline falls back to TryReadJournalRevisionQuietly when named mutex is held by another thread.
    run_with_held_named_mutex_and_check_baseline(
        "{\"version\":1,\"revision\":3,\"owned\":false,\"lastWritten\":{},\"ignored\":1e400}",
        true, // baseline must be 3 -> Apply at revision 3 succeeds (ConcurrentModified would happen if baseline read as 0)
        "quiet revision ignores unknown 1e400 and reads 3",
    );
    // Negative test control: same JSON but only "Revision":3 (uppercase) -> quiet TryGetProperty("revision") is case-sensitive -> baseline 0 -> ConcurrentModified against journal revision 3.
    run_with_held_named_mutex_and_check_baseline(
        "{\"version\":1,\"Revision\":3,\"owned\":false,\"lastWritten\":{},\"ignored\":1e400}",
        false,
        "quiet revision is case-sensitive on exact key revision",
    );
}

fn run_with_held_named_mutex_and_check_baseline(state_json: &str, expect_baseline_match: bool, label: &str) {
    let w = World::new();
    w.files.put_raw(&w.state_path(), state_json);
    // Learn mutex name without holding it.
    let mname = {
        let e0 = w.make_engine("Environment", EngineOptions::default());
        e0.mutex_name().to_string()
    };
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let mn2 = mname.clone();
    let holder = std::thread::spawn(move || {
        let mut wn: Vec<u16> = mn2.encode_utf16().collect();
        wn.push(0);
        let h = unsafe { CreateMutexW(None, false, PCWSTR(wn.as_ptr())) }.unwrap();
        unsafe { WaitForSingleObject(h, 5000) };
        entered_tx.send(()).unwrap();
        let _ = release_rx.recv_timeout(Duration::from_secs(5));
        unsafe {
            let _ = ReleaseMutex(h);
            let _ = CloseHandle(h);
        }
    });
    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    // Constructor cannot enter mutex -> expectedRevision = TryReadJournalRevisionQuietly().
    let e = w.make_engine("Environment", EngineOptions { lock_timeout_ms: Some(40) });
    release_tx.send(()).unwrap();
    holder.join().unwrap();

    // Now re-apply with a fresh no-op journal revision equal to what LoadJournal reads:
    // For the "Revision":3 case LoadJournal reads revision=3 while quiet expectedRevision=0 -> ConcurrentModified.
    let r = apply_default(&e, &cfg_mod(&base_config(), |c| c.enabled = false));
    if expect_baseline_match {
        assert_ne!(r.status, ApplyStatus::ConcurrentModified, "{label}: expected baseline match, got ConcurrentModified");
    } else {
        assert_eq!(r.status, ApplyStatus::ConcurrentModified, "{label}: expected ConcurrentModified due to quiet baseline 0, got {:?} {}", r.status, r.message);
    }
}

#[test]
fn review_09a_lock_timeout_above_i32_max_is_busy_even_when_mutex_free() {
    for tms in [2_147_483_648u64, i32::MAX as u64 + 1, u64::MAX] {
        let w = World::with_options(EngineOptions { lock_timeout_ms: Some(tms) });
        let r = apply_default(w.e(), &base_config());
        assert_eq!(r.status, ApplyStatus::Busy, "timeout {tms} > i32::MAX must yield Busy like C# ArgumentOutOfRangeException");
        assert_eq!(w.env.total_mutations(), 0);
        assert_eq!(w.e().recover_pending().status, ApplyStatus::Busy);
        assert_eq!(w.e().backup_and_reset_corrupted_state().status, ApplyStatus::Busy);
        assert!(!w.e().refresh(None).state_corrupted, "read-only refresh still works");
    }
    // Boundary i32::MAX itself is legal for Mutex.WaitOne(TimeSpan) and succeeds on a free mutex immediately.
    let w_ok = World::with_options(EngineOptions { lock_timeout_ms: Some(i32::MAX as u64) });
    assert!(apply_default(w_ok.e(), &base_config()).is_success(), "lock_timeout_ms == i32::MAX is valid and succeeds on free lock");
}

struct FailProtectOnNthMatch {
    inner: MockProtector,
    target_plain: String,
    fail_on_call: usize,
    calls: std::sync::atomic::AtomicUsize,
}

impl Protector for FailProtectOnNthMatch {
    fn protect(&self, plaintext: &str) -> io::Result<String> {
        if plaintext == self.target_plain {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if n == self.fail_on_call {
                return Err(io::Error::other("simulated DPAPI CryptProtectData failure secret=DoNotLeakMe"));
            }
        }
        self.inner.protect(plaintext)
    }
    fn unprotect(&self, ciphertext_base64: &str) -> io::Result<String> {
        self.inner.unprotect(ciphertext_base64)
    }
}

#[test]
fn review_09b_save_journal_protect_failure_preserves_cryptographic_exception_type_name() {
    // A. Fail during per-item Phase-A+AttemptedItems save_journal (3rd protect of draft.http_url()).
    // In Phase A, draft.http_url() appears in pending.planned for HTTP_PROXY and HTTPS_PROXY = 2 calls;
    // the 3rd call happens in per-item save_journal AFTER item 1 env write -> exercises rollback path type name.
    let env = MemoryEnvStore::new();
    let files = FaultFileStore::default();
    let draft = base_config();
    let target_url = draft.http_url();
    let prot = FailProtectOnNthMatch {
        inner: MockProtector,
        target_plain: target_url,
        fail_on_call: 3,
        calls: std::sync::atomic::AtomicUsize::new(0),
    };
    let data_dir = PathBuf::from(format!("C:\\ProxyEnvUnitTests\\{}", unique_tag()));
    let e = ProxyEngine::new(
        Box::new(env.clone()),
        Box::new(NullEnvironmentBroadcaster),
        Box::new(prot),
        Box::new(files.clone()),
        data_dir.clone(),
        "Environment",
        EngineOptions::default(),
    );
    let r = e.apply(&draft, ConflictMode::Fail, false, false, None);
    assert_eq!(r.status, ApplyStatus::Failed, "per-item SaveJournal protect failure rolls back cleanly: {}", r.message);
    assert!(r.rolled_back);
    assert!(r.message.contains("（CryptographicException）"), "per-item save_journal Crypto error must name CryptographicException, got: {}", r.message);
    assert!(!r.message.contains("DoNotLeakMe"), "never leak raw exception details");
    assert_eq!(env.total_mutations(), 0, "failure on item 1 pre-write registration happens before item 1 env write");
    assert!(!env.read("HTTP_PROXY").unwrap().exists, "HTTP_PROXY remains original missing");

    // A2. Fail on 5th protect call: item 1 registration save (3rd call) succeeds -> item 1 env written ->
    // item 2 registration save (5th call) fails -> item 1 must be rolled back (1 write + 1 delete = 2 ops).
    let env_a2 = MemoryEnvStore::new();
    let files_a2 = FaultFileStore::default();
    let prot_a2 = FailProtectOnNthMatch {
        inner: MockProtector,
        target_plain: draft.http_url(),
        fail_on_call: 5,
        calls: std::sync::atomic::AtomicUsize::new(0),
    };
    let e_a2 = ProxyEngine::new(
        Box::new(env_a2.clone()),
        Box::new(NullEnvironmentBroadcaster),
        Box::new(prot_a2),
        Box::new(files_a2),
        PathBuf::from(format!("C:\\ProxyEnvUnitTests\\{}", unique_tag())),
        "Environment",
        EngineOptions::default(),
    );
    let ra2 = e_a2.apply(&draft, ConflictMode::Fail, false, false, None);
    assert_eq!(ra2.status, ApplyStatus::Failed);
    assert!(ra2.rolled_back && ra2.message.contains("（CryptographicException）"), "item 2 save failure rollback type name: {}", ra2.message);
    assert_eq!(env_a2.total_mutations(), 2, "item 1 written once then rolled back once");
    assert!(!env_a2.read("HTTP_PROXY").unwrap().exists, "original missing HTTP_PROXY restored after partial rollback");

    // B. Fail on 1st protect (Phase A pre-write snapshot save) -> Phase A failure message names CryptographicException, zero env writes.
    let env_b = MemoryEnvStore::new();
    let files_b = FaultFileStore::default();
    let prot_b = FailProtectOnNthMatch {
        inner: MockProtector,
        target_plain: draft.http_url(),
        fail_on_call: 1,
        calls: std::sync::atomic::AtomicUsize::new(0),
    };
    let e_b = ProxyEngine::new(
        Box::new(env_b.clone()),
        Box::new(NullEnvironmentBroadcaster),
        Box::new(prot_b),
        Box::new(files_b.clone()),
        PathBuf::from(format!("C:\\ProxyEnvUnitTests\\{}", unique_tag())),
        "Environment",
        EngineOptions::default(),
    );
    let rb = e_b.apply(&draft, ConflictMode::Fail, false, false, None);
    assert_eq!(rb.status, ApplyStatus::Failed);
    assert!(!rb.rolled_back);
    assert!(rb.message.contains("（CryptographicException）"), "Phase A save protect error must name CryptographicException: {}", rb.message);
    assert_eq!(env_b.total_mutations(), 0);
    assert!(!files_b.exists_path(&data_dir.join("state.json")), "Phase A failure leaves no state.json");

    // C. WriteConfig protect failure (after env applied) -> rollback message also uses CryptographicException.
    let env_c = MemoryEnvStore::new();
    let files_c = FaultFileStore::default();
    let draft_c = cfg_mod(&draft, |c| { c.auth = true; c.username = "cfgUser".into(); c.password = "cfgPass".into(); });
    let dir_c = PathBuf::from(format!("C:\\ProxyEnvUnitTests\\{}", unique_tag()));
    struct FailOnCredProtect {
        inner: MockProtector,
    }
    impl Protector for FailOnCredProtect {
        fn protect(&self, plaintext: &str) -> io::Result<String> {
            // Credentials plaintext is JSON starting with '{'; proxy URL values never start with '{'.
            if plaintext.trim_start().starts_with('{') {
                return Err(io::Error::other("protect credentials failed"));
            }
            self.inner.protect(plaintext)
        }
        fn unprotect(&self, ciphertext_base64: &str) -> io::Result<String> {
            self.inner.unprotect(ciphertext_base64)
        }
    }
    let e_c = ProxyEngine::new(
        Box::new(env_c.clone()),
        Box::new(NullEnvironmentBroadcaster),
        Box::new(FailOnCredProtect { inner: MockProtector }),
        Box::new(files_c.clone()),
        dir_c.clone(),
        "Environment",
        EngineOptions::default(),
    );
    let rc = e_c.apply(&draft_c, ConflictMode::Fail, false, false, None);
    assert_eq!(rc.status, ApplyStatus::Failed);
    assert!(rc.rolled_back);
    assert!(rc.message.contains("（CryptographicException）"), "WriteConfig protect Crypto failure named CryptographicException: {}", rc.message);
    assert!(!files_c.exists_path(&dir_c.join("config.json")), "config.json not saved when WriteConfig fails");
}

// ---------------------------------------------------------------------------
// Third-round independent review regressions (items 1, 2, 4, 5)
// ---------------------------------------------------------------------------

struct CrashAtCommitFileStore {
    inner: PhysicalFileStore,
    armed: Arc<std::sync::atomic::AtomicBool>,
}

impl FileStore for CrashAtCommitFileStore {
    fn exists(&self, path: &Path) -> bool { self.inner.exists(path) }
    fn read_to_string(&self, path: &Path) -> io::Result<String> { self.inner.read_to_string(path) }
    fn write_atomic(&self, path: &Path, content: &str) -> io::Result<()> {
        if self.armed.load(Ordering::SeqCst)
            && path.file_name().is_some_and(|n| n == "state.json")
            && content.contains("\"pending\": null")
        {
            // Simulate power loss / process kill right before final state.json commit:
            // unwinds straight past Apply rollback and drops engine via RAII like an abrupt crash.
            panic!("SIMULATED_POWER_LOSS_AT_FINAL_COMMIT");
        }
        self.inner.write_atomic(path, content)
    }
    fn delete(&self, path: &Path) -> io::Result<()> { self.inner.delete(path) }
    fn move_file(&self, source: &Path, dest: &Path) -> io::Result<()> { self.inner.move_file(source, dest) }
}

#[test]
fn review_r3_01_crash_window_simulated_crash_then_recover_success() {
    let g = IsolatedRegDirGuard::new("crashwin");
    let orig_garbage = b"{ ORIGINAL_CORRUPT_CONFIG_CRASH_WINDOW_99 }".to_vec();
    std::fs::write(g.data_dir.join("config.json"), &orig_garbage).unwrap();

    let env = MemoryEnvStore::new();
    env.seed("HTTP_PROXY", ev("http://orig.http.pre:7777"));
    env.seed("NO_PROXY", ev("orig.np.keep"));

    let armed = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let data_dir = g.data_dir.clone();
    let subkey = g.env_subkey.clone();
    let env_for_crash = env.clone();
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let e = ProxyEngine::new(
            Box::new(env_for_crash),
            Box::new(NullEnvironmentBroadcaster),
            Box::new(MockProtector),
            Box::new(CrashAtCommitFileStore { inner: PhysicalFileStore::new(), armed: armed.clone() }),
            data_dir,
            &subkey,
            EngineOptions::default(),
        );
        let _ = e.apply(&base_config(), ConflictMode::Fail, true, false, None);
    }));
    assert!(crashed.is_err(), "injected crash unwound past Apply rollback into restart simulation");

    // Verify on-disk crash layout: new config.json written, .bak holds original garbage, journal has Pending.
    let after_crash_cfg = std::fs::read(g.data_dir.join("config.json")).unwrap();
    assert_ne!(after_crash_cfg, orig_garbage, "crash window requires new config.json already written");
    let bak_files: Vec<PathBuf> = std::fs::read_dir(&g.data_dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().ends_with(".bak")))
        .collect();
    assert_eq!(bak_files.len(), 1, "one .bak backup exists at crash point");
    assert_eq!(std::fs::read(&bak_files[0]).unwrap(), orig_garbage, ".bak holds exact original corrupted bytes");
    let st_crash: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(g.data_dir.join("state.json")).unwrap(),
    ).unwrap();
    assert!(st_crash["pending"].is_object(), "durable Pending persisted before crash");
    assert_eq!(env_read(&env, "HTTP_PROXY").value, "http://127.0.0.1:7890", "batch already wrote env before crash");

    // Simulate restart with a brand-new engine on the same real directory and same env store.
    let restarted = ProxyEngine::new(
        Box::new(env.clone()),
        Box::new(NullEnvironmentBroadcaster),
        Box::new(MockProtector),
        Box::new(PhysicalFileStore::new()),
        g.data_dir.clone(),
        &g.env_subkey,
        EngineOptions::default(),
    );
    let v_before = restarted.refresh(None);
    assert!(v_before.needs_recovery && !v_before.state_corrupted, "restart sees pending recovery cleanly");

    let rec = restarted.recover_pending();
    assert!(rec.is_success(), "crash-window RecoverPending must return Success (C# 1:1): {} status={:?}", rec.message, rec.status);
    assert_eq!(rec.message, "已完成恢复：环境变量已回滚到更改前状态并广播一次，原配置已恢复。");

    let cfg_after = std::fs::read(g.data_dir.join("config.json")).unwrap();
    assert_eq!(cfg_after, orig_garbage, "original corrupted config bytes restored verbatim from .bak");
    assert_eq!(env_read(&env, "HTTP_PROXY"), ev("http://orig.http.pre:7777"), "env HTTP_PROXY restored to preBatch");
    assert_eq!(env_read(&env, "NO_PROXY"), ev("orig.np.keep"), "env NO_PROXY restored to preBatch");
    assert!(!env_read(&env, "HTTPS_PROXY").exists && !env_read(&env, "ALL_PROXY").exists);

    let v_after = restarted.reload_saved(None);
    assert!(!v_after.needs_recovery && !v_after.state_corrupted, "pending cleared and state.json valid");
    assert!(v_after.config_corrupted, "restored original config was corrupted, matching C# (configCorrupted=True)");
    assert!(v_after.revision >= 2, "recovery advanced revision from pre-crash journal");
    let st_after: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(g.data_dir.join("state.json")).unwrap(),
    ).unwrap();
    assert!(st_after.get("pending").is_some_and(|p| p.is_null()));
    let bak_left = std::fs::read_dir(&g.data_dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().ends_with(".bak")))
        .count();
    assert_eq!(bak_left, 0, "backup file consumed on restore");
    g.verify_real_untouched();
}

#[derive(Clone)]
struct AllBakCandidatesExistStore {
    inner: FaultFileStore,
}

impl FileStore for AllBakCandidatesExistStore {
    fn exists(&self, path: &Path) -> bool {
        let fname = path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        if fname.starts_with("config.json.corrupt-") && fname.ends_with(".bak") {
            return true;
        }
        self.inner.exists(path)
    }
    fn read_to_string(&self, path: &Path) -> io::Result<String> { self.inner.read_to_string(path) }
    fn write_atomic(&self, path: &Path, content: &str) -> io::Result<()> { self.inner.write_atomic(path, content) }
    fn delete(&self, path: &Path) -> io::Result<()> { self.inner.delete(path) }
    fn move_file(&self, source: &Path, dest: &Path) -> io::Result<()> { self.inner.move_file(source, dest) }
}

#[test]
fn review_r3_01_backup_candidate_exhaustion_no_pending_journal() {
    let inner = FaultFileStore::default();
    let dir = PathBuf::from(format!("C:\\ProxyEnvUnitTests\\{}", unique_tag()));
    let cfg_path = dir.join("config.json");
    let st_path = dir.join("state.json");
    let garbage = "{ EXHAUSTION_ORIGINAL_GARBAGE }";
    inner.put_raw(&cfg_path, garbage);

    let e = ProxyEngine::new(
        Box::new(MemoryEnvStore::new()),
        Box::new(NullEnvironmentBroadcaster),
        Box::new(MockProtector),
        Box::new(AllBakCandidatesExistStore { inner: inner.clone() }),
        dir,
        "Environment",
        EngineOptions::default(),
    );
    let dis = cfg_mod(&base_config(), |c| c.enabled = false);
    let r = e.apply(&dis, ConflictMode::Fail, true, false, None);
    assert_eq!(r.status, ApplyStatus::Failed, "candidate retry exhaustion returns Failed");
    assert!(!r.rolled_back && r.env_mutations == 0);
    assert!(!inner.exists_path(&st_path), "NO Phase A pending journal written on exhaustion");
    assert!(inner.written_paths().is_empty(), "zero atomic file writes before pre-journal rejection");
    assert_eq!(inner.read_text(&cfg_path), garbage, "original config untouched");
    assert_eq!(e.refresh(None).needs_recovery, false);
}

fn pending_with_http(rev: i64, pre_val: &str, plan_val: &str, prot: &MockProtector) -> String {
    serde_json::json!({
        "version": 1, "revision": rev, "owned": false, "snapshot": null,
        "lastWritten": {},
        "pending": {
            "preBatch": { "HTTP_PROXY": { "exists": true, "kind": 1, "protectedValue": prot.protect(pre_val).unwrap() } },
            "planned": { "HTTP_PROXY": { "exists": true, "kind": 1, "protectedValue": prot.protect(plan_val).unwrap() } },
            "attemptedItems": ["HTTP_PROXY"],
            "hadPreviousConfig": false, "previousConfig": null, "backupName": null
        }
    })
    .to_string()
}

#[test]
fn review_r3_02_revision_reservation_and_max_pending_recovery() {
    let max_minus_1 = i64::MAX - 1;
    // ① Starting Apply at MAX-1 must refuse BEFORE Phase A journal/env/config writes.
    let w = World::new();
    let st = serde_json::json!({ "version": 1, "revision": max_minus_1, "owned": false, "lastWritten": {} }).to_string();
    w.files.put_raw(&w.state_path(), &st);
    assert_eq!(w.e().reload_saved(None).revision, max_minus_1);
    let r = apply_default(w.e(), &base_config());
    assert_eq!(r.status, ApplyStatus::Failed, "Apply at MAX-1 refuses opening transaction before pending write");
    assert_eq!(r.env_mutations, 0);
    assert_eq!(w.env.total_mutations(), 0);
    assert_eq!(w.files.read_text(&w.state_path()), st, "state.json unchanged on pre-write refusal");
    assert!(!w.files.exists_path(&w.config_path()));
    assert!(!w.e().refresh(None).state_corrupted);

    // ② RecoverPending on a MAX-1 Pending succeeds and commits revision = MAX (saturating, readable).
    let w2 = World::new();
    let pre = "http://pre.maxminus1:1";
    let cur = "http://cur.maxminus1:2";
    w2.env.seed("HTTP_PROXY", ev(cur));
    let st2 = pending_with_http(max_minus_1, pre, cur, &w2.protector);
    w2.files.put_raw(&w2.state_path(), &st2);
    let rec2 = w2.e().recover_pending();
    assert!(rec2.is_success(), "MAX-1 Pending recovers and commits to MAX: {}", rec2.message);
    assert_eq!(env_read(&w2.env, "HTTP_PROXY"), ev(pre), "env restored to preBatch");
    assert!(!w2.e().refresh(None).needs_recovery && !w2.e().refresh(None).state_corrupted);
    let rl2 = w2.e().reload_saved(None);
    assert_eq!(rl2.revision, i64::MAX, "committed revision is exactly i64::MAX");
    assert!(w2.files.read_text(&w2.state_path()).contains("\"revision\": 9223372036854775807"));

    // Subsequent non-no-op apply at MAX returns Failed overflow guard (never ConcurrentModified: expectedRevision == MAX).
    let next_r = apply_default(w2.e(), &base_config());
    assert_eq!(next_r.status, ApplyStatus::Failed);
    assert_ne!(next_r.status, ApplyStatus::ConcurrentModified);

    // ③ Hand-constructed revision=MAX Pending with non-missing preBatch original -> one-pass Success restoring exact original value.
    let w3 = World::new();
    w3.env.seed("HTTP_PROXY", ev("http://cur.maxval:9"));
    let st3 = pending_with_http(i64::MAX, "http://orig.maxval:8", "http://cur.maxval:9", &w3.protector);
    w3.files.put_raw(&w3.state_path(), &st3);
    let rec3 = w3.e().recover_pending();
    assert!(rec3.is_success(), "MAX Pending one-pass recovery Success: {}", rec3.message);
    assert_eq!(env_read(&w3.env, "HTTP_PROXY"), ev("http://orig.maxval:8"));
    let v3 = w3.e().reload_saved(None);
    assert!(!v3.needs_recovery && !v3.state_corrupted && v3.revision == i64::MAX);
}

#[test]
fn review_r3_04_map_entry_duplicate_null_then_object() {
    let w = World::new();
    let sv_missing = "{\"exists\":false,\"kind\":1,\"protectedValue\":null}";
    let entry_pair = format!("\"HTTP_PROXY\":{sv_missing}");

    let base_state = |pre_entries: &str, plan_entries: &str| -> String {
        "{\"version\":1,\"revision\":4,\"owned\":false,\"lastWritten\":{},\"pending\":{\"preBatch\":{"
            .to_string() + pre_entries + "},\"planned\":{" + plan_entries + "},\"attemptedItems\":[]}}"
    };

    // ① preBatch and planned exact same key null then valid object -> accepted like C#.
    let pre_null_first = "\"HTTP_PROXY\":null,".to_string() + &entry_pair;
    for (pre_e, plan_e, label) in [
        (pre_null_first.as_str(), entry_pair.as_str(), "preBatch null-then-obj"),
        (entry_pair.as_str(), pre_null_first.as_str(), "planned null-then-obj"),
    ] {
        w.files.put_raw(&w.state_path(), &base_state(pre_e, plan_e));
        let v = w.e().refresh(None);
        assert!(!v.state_corrupted && v.needs_recovery, "{label} must be accepted (C# StateCorrupted=False)");
    }

    // ② Reverse order in preBatch (object then null) -> rejected like C# probe.
    let pre_null_last = entry_pair.clone() + ",\"HTTP_PROXY\":null";
    w.files.put_raw(&w.state_path(), &base_state(&pre_null_last, &entry_pair));
    assert!(w.e().refresh(None).state_corrupted, "obj-then-null leaves null entry -> rejected (C# StateCorrupted=True)");

    // ③ Different-case keys where lowercase first value is null -> rejected like C# probe.
    let pre_case_distinct = "\"http_proxy\":null,".to_string() + &entry_pair;
    w.files.put_raw(&w.state_path(), &base_state(&pre_case_distinct, &entry_pair));
    assert!(w.e().refresh(None).state_corrupted, "case-distinct lower-null-first rejected like C# probe");
}
struct PermDeniedMoveFileStore {
    inner: FaultFileStore,
    raw_os5: bool,
}

impl FileStore for PermDeniedMoveFileStore {
    fn exists(&self, path: &Path) -> bool { self.inner.exists(path) }
    fn read_to_string(&self, path: &Path) -> io::Result<String> { self.inner.read_to_string(path) }
    fn write_atomic(&self, path: &Path, content: &str) -> io::Result<()> {
        if self.raw_os5 && path.file_name().is_some_and(|n| n == "state.json") {
            return Err(io::Error::from_raw_os_error(5));
        }
        self.inner.write_atomic(path, content)
    }
    fn delete(&self, path: &Path) -> io::Result<()> { self.inner.delete(path) }
    fn move_file(&self, source: &Path, dest: &Path) -> io::Result<()> {
        if !self.raw_os5 {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied move secret"));
        }
        self.inner.move_file(source, dest)
    }
}

#[test]
fn review_r3_05_permission_denied_exception_type_names() {
    // A. Phase A state.json write_atomic PermissionDenied -> exact C# UnauthorizedAccessException message.
    let w = World::new();
    w.files.set_state_write_deny_at(1);
    let r = apply_default(w.e(), &base_config());
    assert_eq!(r.status, ApplyStatus::Failed);
    assert_eq!(
        r.message,
        "写入前保存恢复快照失败，未修改任何环境变量（UnauthorizedAccessException）。请检查磁盘空间与目录权限后重试。"
    );
    assert!(!r.message.contains("AccessDeniedSecret_1"));
    assert_eq!(w.env.total_mutations(), 0);

    // B. Per-item SaveJournal (2nd state.json write) PermissionDenied -> rollback message names UnauthorizedAccessException.
    w.files.set_state_write_deny_at(2);
    let r2 = apply_default(w.e(), &base_config());
    assert_eq!(r2.status, ApplyStatus::Failed);
    assert!(r2.rolled_back);
    assert_eq!(r2.message, "更改未完成，已回滚环境变量与配置（UnauthorizedAccessException）。");
    assert!(!r2.message.contains("AccessDeniedSecret_1"));
    w.files.set_state_write_deny_at(0);

    // C. BackupAndResetCorruptedState Move PermissionDenied -> UnauthorizedAccessException category.
    let inner = FaultFileStore::default();
    let dir = PathBuf::from(format!("C:\\ProxyEnvUnitTests\\{}", unique_tag()));
    inner.put_raw(&dir.join("state.json"), "{ bad state }");
    let e = ProxyEngine::new(
        Box::new(MemoryEnvStore::new()),
        Box::new(NullEnvironmentBroadcaster),
        Box::new(MockProtector),
        Box::new(PermDeniedMoveFileStore { inner: inner.clone(), raw_os5: false }),
        dir.clone(),
        "Environment",
        EngineOptions::default(),
    );
    let rb = e.backup_and_reset_corrupted_state();
    assert_eq!(rb.status, ApplyStatus::Failed);
    assert_eq!(rb.message, "备份状态文件失败（UnauthorizedAccessException），请关闭占用该文件的程序后重试。");
    assert!(inner.exists_path(&dir.join("state.json")));

    // D. Raw OS error code ERROR_ACCESS_DENIED = 5 -> UnauthorizedAccessException too.
    let e5 = ProxyEngine::new(
        Box::new(MemoryEnvStore::new()),
        Box::new(NullEnvironmentBroadcaster),
        Box::new(MockProtector),
        Box::new(PermDeniedMoveFileStore { inner: inner.clone(), raw_os5: true }),
        PathBuf::from(format!("C:\\ProxyEnvUnitTests\\{}", unique_tag())),
        "Environment",
        EngineOptions::default(),
    );
    let r5 = apply_default(&e5, &base_config());
    assert!(r5.message.contains("（UnauthorizedAccessException）"), "raw OS error 5 mapped to UnauthorizedAccessException: {}", r5.message);
}

// ---------------------------------------------------------------------------
// Round-4 review item 1 mock/idempotency & previousConfig/.bak content verification tests
// ---------------------------------------------------------------------------

#[test]
fn review_r4_01_mock_move_before_crash_foreign_bak_idempotent() {
    let w = World::new();
    // Original corrupted config.json bytes still at configPath (Move never happened).
    let orig_cfg = "{ MOCK ORIGINAL CORRUPT CONFIG BEFORE MOVE 4242 }";
    let bak_name = "config.json.corrupt-20261231120000-abc123.bak";
    let bak_path = w.data_dir.join(bak_name);
    w.files.put_raw(&w.config_path(), orig_cfg);
    w.files.put_raw(&bak_path, "FOREIGN MOCK BAK CONTENT — MUST NEVER REPLACE CONFIG");

    // Pending with one env item in AttemptedItems so env rollback is also exercised before config branch.
    let planned_ct = w.protector.protect("http://127.0.0.1:7890").unwrap();
    w.env.seed("HTTP_PROXY", ev("http://127.0.0.1:7890")); // batch had written HTTP_PROXY before crashing? (Simulated state)
    let state = serde_json::json!({
        "version": 1, "revision": 1, "owned": false, "snapshot": null,
        "lastWritten": {},
        "pending": {
            "preBatch": { "HTTP_PROXY": { "exists": false, "kind": 1, "protectedValue": null } },
            "planned": { "HTTP_PROXY": { "exists": true, "kind": 1, "protectedValue": planned_ct } },
            "attemptedItems": ["HTTP_PROXY"],
            "hadPreviousConfig": false, "previousConfig": null, "backupName": bak_name
        }
    });
    w.files.put_raw(&w.state_path(), &state.to_string());
    // Set engine baseline to revision 1 via reload (not needed for RecoverPending but consistent).
    w.e().reload_saved(None);

    let rec1 = w.e().recover_pending();
    assert!(rec1.is_success(), "Move-before crash with foreign .bak recovers with Success: {}", rec1.message);
    assert_eq!(w.files.read_text(&w.config_path()), orig_cfg, "original config.json byte-identical");
    assert!(w.files.exists_path(&bak_path) && w.files.read_text(&bak_path) == "FOREIGN MOCK BAK CONTENT — MUST NEVER REPLACE CONFIG");
    assert!(!env_read(&w.env, "HTTP_PROXY").exists, "attempted env HTTP_PROXY rolled back to preBatch missing");
    assert!(!w.e().refresh(None).needs_recovery && !w.e().refresh(None).state_corrupted);

    // Idempotent second recover: nothing left to recover, files stay unchanged.
    let rec2 = w.e().recover_pending();
    assert!(rec2.is_success() && rec2.message == "当前没有需要恢复的环境更改。");
    assert_eq!(w.files.read_text(&w.config_path()), orig_cfg);
    assert!(w.files.exists_path(&bak_path));
}

#[test]
fn review_r4_01_previous_config_and_bak_matching_rules() {
    // Case 1a: previousConfig matches current config.json semantically (raw formatting preserved, .bak untouched).
    {
        let w = World::new();
        let prev_cfg = cfg_mod(&base_config(), |c| { c.enabled = false; c.theme = "dark".to_string(); });
        // Previous config DTO written via normal engine config first, then build custom raw config.json text.
        assert!(apply_default(w.e(), &cfg_mod(&prev_cfg, |c| c.enabled = false)).is_success());
        // Build pending journal manually via state.json and keep current config.json exact bytes.
        let cur_raw = w.files.read_text(&w.config_path());
        let prev_dto = serde_json::json!({
            "version": 2, "enabled": false, "http": true, "httpHost": "127.0.0.1", "httpPort": "7890",
            "socks": true, "scheme": "socks5h", "reuse": true, "socksHost": "localhost", "socksPort": "7890",
            "bypass": "localhost,127.0.0.1", "auth": false, "theme": "dark", "authProtected": null
        });
        let prev_ap = serde_json::Value::Null;
        let mut prev_dto = prev_dto;
        prev_dto["authProtected"] = prev_ap;
        let bak_name = "config.json.corrupt-20261231120000-123456.bak";
        let bak_path = w.data_dir.join(bak_name);
        w.files.put_raw(&bak_path, "{ FOREIGN BAK THAT MATCHES PATTERN ONLY }");
        let state = serde_json::json!({
            "version": 1, "revision": 1, "owned": false, "lastWritten": {},
            "pending": {
                "preBatch": {}, "planned": {}, "attemptedItems": [],
                "hadPreviousConfig": true, "previousConfig": prev_dto, "backupName": bak_name
            }
        });
        w.files.put_raw(&w.state_path(), &state.to_string());
        let e = w.make_engine("Environment", EngineOptions::default());
        let rec = e.recover_pending();
        assert!(rec.is_success(), "1a recover success: {}", rec.message);
        assert_eq!(w.files.read_text(&w.config_path()), cur_raw, "matching original config.json not rewritten");
        assert_eq!(w.files.read_text(&bak_path), "{ FOREIGN BAK THAT MATCHES PATTERN ONLY }", ".bak not touched");
        assert!(!e.refresh(None).needs_recovery);
        let _ = prev_cfg;
    }

    // Case 1b-A: current config.json is new batch config; .bak exists AND matches previousConfig -> .bak raw bytes moved back.
    {
        let w = World::new();
        let prev_dto = serde_json::json!({
            "version": 2, "enabled": true, "http": true, "httpHost": "orig.example.local", "httpPort": "8081",
            "socks": false, "scheme": "socks5h", "reuse": true, "socksHost": "localhost", "socksPort": "1080",
            "bypass": "localhost", "auth": false, "theme": "system", "authProtected": null
        });
        // Raw .bak text with non-standard whitespace so ConfigMatchesDto matches semantically while bytes are unique.
        let bak_raw = "{\n  \"version\": 2,\n  \"enabled\": true,\n  \"http\": true,\n  \"httpHost\": \"orig.example.local\",\n  \"httpPort\": \"8081\",\n  \"socks\": false,\n  \"scheme\": \"socks5h\",\n  \"reuse\": true,\n  \"socksHost\": \"localhost\",\n  \"socksPort\": \"1080\",\n  \"bypass\": \"localhost\",\n  \"auth\": false,\n  \"theme\": \"system\",\n  \"authProtected\": null\n}";
        // Build exact prev_dto matching bak_raw fields.
        let bak_name = "config.json.corrupt-20261231120000-654321.bak";
        w.files.put_raw(&w.data_dir.join(bak_name), bak_raw);
        let new_cfg_json = serde_json::json!({
            "version": 2, "enabled": true, "http": true, "httpHost": "new.batch.local", "httpPort": "9999",
            "socks": false, "scheme": "socks5h", "reuse": true, "socksHost": "localhost", "socksPort": "1080",
            "bypass": "localhost", "auth": false, "theme": "system", "authProtected": null
        });
        w.files.put_raw(&w.config_path(), &new_cfg_json.to_string());
        let state = serde_json::json!({
            "version": 1, "revision": 2, "owned": false, "lastWritten": {},
            "pending": {
                "preBatch": {}, "planned": {}, "attemptedItems": [],
                "hadPreviousConfig": true, "previousConfig": prev_dto, "backupName": bak_name
            }
        });
        w.files.put_raw(&w.state_path(), &state.to_string());
        let e = w.make_engine("Environment", EngineOptions::default());
        let rec = e.recover_pending();
        assert!(rec.is_success(), "1b verified .bak restore succeeds: {}", rec.message);
        assert_eq!(w.files.read_text(&w.config_path()), bak_raw, "verified .bak restored with exact raw bytes");
        assert!(!w.files.exists_path(&w.data_dir.join(bak_name)), ".bak moved to config.json");
    }

    // Case 1b-B: .bak exists but is FOREIGN (does not match previousConfig) -> atomic WriteConfigDto(previousConfig), foreign .bak untouched.
    {
        let w = World::new();
        let prev_dto = serde_json::json!({
            "version": 2, "enabled": true, "http": true, "httpHost": "orig.example.local", "httpPort": "8081",
            "socks": false, "scheme": "socks5h", "reuse": true, "socksHost": "localhost", "socksPort": "1080",
            "bypass": "localhost", "auth": false, "theme": "system", "authProtected": null
        });
        let bak_name = "config.json.corrupt-20261231120000-777777.bak";
        let bak_path = w.data_dir.join(bak_name);
        w.files.put_raw(&bak_path, "{ CORRUPT OR FOREIGN BAK NOT MATCHING PREV }");
        w.files.put_raw(&w.config_path(), "{ CURRENT NEW CONFIG }");
        let state = serde_json::json!({
            "version": 1, "revision": 2, "owned": false, "lastWritten": {},
            "pending": {
                "preBatch": {}, "planned": {}, "attemptedItems": [],
                "hadPreviousConfig": true, "previousConfig": prev_dto, "backupName": bak_name
            }
        });
        w.files.put_raw(&w.state_path(), &state.to_string());
        let e = w.make_engine("Environment", EngineOptions::default());
        let rec = e.recover_pending();
        assert!(rec.is_success(), "foreign .bak fallback to previousConfig DTO succeeds: {}", rec.message);
        let saved = e.refresh(None);
        assert!(!saved.state_corrupted && saved.has_saved_config);
        assert_eq!(saved.saved_config.http_address.host, "orig.example.local", "previousConfig restored via atomic DTO write");
        assert_eq!(saved.saved_config.http_address.port, "8081");
        assert!(w.files.exists_path(&bak_path), "foreign .bak not consumed");
        assert_eq!(w.files.read_text(&bak_path), "{ CORRUPT OR FOREIGN BAK NOT MATCHING PREV }");
    }
}

// ---------------------------------------------------------------------------
// Final review blocker: real Windows CreateFileW share locks on .bak / config.json
// ---------------------------------------------------------------------------

struct FileShareLockNoDelete {
    handle: Option<windows::Win32::Foundation::HANDLE>,
}

impl FileShareLockNoDelete {
    fn acquire(path: &Path) -> Self {
        let wide: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
        let h = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                0x8000_0000, // GENERIC_READ
                FILE_SHARE_READ | FILE_SHARE_WRITE, // 0x3 — deliberately WITHOUT FILE_SHARE_DELETE (0x4)
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(FILE_ATTRIBUTE_NORMAL.0),
                None,
            )
        }
        .expect("open share-lock handle (CREATE_NO_WINDOW not needed for file API)");
        Self { handle: Some(h) }
    }

    fn release(mut self) {
        if let Some(h) = self.handle.take() {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
    }
}

impl Drop for FileShareLockNoDelete {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
    }
}

fn setup_real_bak_pending(g: &IsolatedRegDirGuard, cur_cfg_bytes: &[u8], bak_bytes: &[u8]) -> (PathBuf, PathBuf, String) {
    let bak_name = "config.json.corrupt-20261231120000-a1b2c3.bak".to_string();
    let cfg_path = g.data_dir.join("config.json");
    let bak_path = g.data_dir.join(&bak_name);
    std::fs::write(&cfg_path, cur_cfg_bytes).unwrap();
    std::fs::write(&bak_path, bak_bytes).unwrap();
    let state = serde_json::json!({
        "version": 1, "revision": 1, "owned": false, "snapshot": null,
        "lastWritten": {},
        "pending": {
            "preBatch": {}, "planned": {}, "attemptedItems": [],
            "hadPreviousConfig": false, "previousConfig": null, "backupName": bak_name
        }
    });
    std::fs::write(g.data_dir.join("state.json"), state.to_string().as_bytes()).unwrap();
    (cfg_path, bak_path, bak_name)
}

fn real_files_engine(g: &IsolatedRegDirGuard) -> ProxyEngine {
    ProxyEngine::new(
        Box::new(RegistryEnvironmentStore::new(&g.env_subkey).unwrap()),
        Box::new(NullEnvironmentBroadcaster),
        Box::new(DpapiProtector::new()),
        Box::new(PhysicalFileStore::new()),
        g.data_dir.clone(),
        &g.env_subkey,
        EngineOptions::default(),
    )
}

#[test]
fn review_r5_01_real_windows_share_lock_on_bak_never_loses_config() {
    let g = IsolatedRegDirGuard::new("shlock-bak");
    let cur_cfg = serde_json::json!({
        "version": 2, "enabled": true, "http": true, "httpHost": "user.edit.local", "httpPort": "8899",
        "socks": false, "scheme": "socks5h", "reuse": true, "socksHost": "localhost", "socksPort": "7890",
        "bypass": "user-edits-only", "auth": false, "theme": "system", "authProtected": null
    })
    .to_string()
    .into_bytes();
    let bak_bytes = b"{ ORIGINAL_BACKUP_RAW_BYTES_SHARE_LOCK_TEST_7f }\n";
    let (cfg_path, bak_path, _bak_name) = setup_real_bak_pending(&g, &cur_cfg, bak_bytes);

    let engine = real_files_engine(&g);
    // Open .bak with GENERIC_READ, share = READ|WRITE (0x3, no FILE_SHARE_DELETE).
    let lock = FileShareLockNoDelete::acquire(&bak_path);

    let rec = engine.recover_pending();
    assert!(!rec.is_success(), "while .bak locked without delete share, recover must not report Success");
    assert_eq!(rec.status, ApplyStatus::RollbackFailed, "expected RollbackFailed on locked .bak: {}", rec.message);
    assert_eq!(std::fs::read(&cfg_path).unwrap(), cur_cfg, "config.json must still exist and be byte-identical while .bak locked");
    assert_eq!(std::fs::read(&bak_path).unwrap(), bak_bytes, ".bak must also still exist with original bytes");
    assert!(engine.refresh(None).needs_recovery, "Pending retained while recovery blocked");
    // Failed first step must not create any staging/.tmp files on disk.
    let files_now: Vec<String> = std::fs::read_dir(&g.data_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(files_now.len(), 3, "no staging/.tmp files left after failed .bak move: {files_now:?}");

    // Release lock -> retry recover succeeds and restores exact .bak bytes, clears Pending, consumes .bak.
    lock.release();
    let rec2 = engine.recover_pending();
    assert!(rec2.is_success(), "after releasing .bak lock recover must succeed: {}", rec2.message);
    assert_eq!(std::fs::read(&cfg_path).unwrap(), bak_bytes, "restored config.json content equals .bak bytes");
    assert!(!bak_path.exists(), "consumed .bak removed");
    let v = engine.reload_saved(None);
    assert!(!v.needs_recovery && !v.state_corrupted);

    // Idempotent third call.
    let rec3 = engine.recover_pending();
    assert!(rec3.is_success() && rec3.message == "当前没有需要恢复的环境更改。");
    assert_eq!(std::fs::read(&cfg_path).unwrap(), bak_bytes);
    g.verify_real_untouched();
}

#[test]
fn review_r5_02_real_windows_target_config_lock_atomic_write_preserves_target_no_tmp() {
    let g = IsolatedRegDirGuard::new("shlock-cfg");
    let cur_cfg = serde_json::json!({
        "version": 2, "enabled": true, "http": true, "httpHost": "target.locked.local", "httpPort": "9123",
        "socks": false, "scheme": "socks5h", "reuse": true, "socksHost": "localhost", "socksPort": "7890",
        "bypass": "target-only-edits", "auth": false, "theme": "system", "authProtected": null
    })
    .to_string()
    .into_bytes();
    let bak_bytes = b"{ ORIGINAL_BACKUP_BYTES_TARGET_LOCK_TEST_8c }\n";
    let (cfg_path, bak_path, bak_name) = setup_real_bak_pending(&g, &cur_cfg, bak_bytes);

    let engine = real_files_engine(&g);
    // Lock target config.json with share = READ|WRITE (0x3, no FILE_SHARE_DELETE).
    let lock = FileShareLockNoDelete::acquire(&cfg_path);

    let rec = engine.recover_pending();
    assert!(!rec.is_success(), "write_atomic replacing locked config.json must fail (recover non-Success)");
    assert_eq!(rec.status, ApplyStatus::RollbackFailed);
    assert_eq!(std::fs::read(&cfg_path).unwrap(), cur_cfg, "locked target config.json content 100% intact and not deleted");
    assert_eq!(std::fs::read(&bak_path).unwrap(), bak_bytes, ".bak restored/preserved intact at original path");

    // Directory must contain ONLY the 3 expected files: zero .tmp and zero .restore- leftovers.
    let mut names: Vec<String> = std::fs::read_dir(&g.data_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let mut expected_names = vec!["config.json".to_string(), "state.json".to_string(), bak_name];
    expected_names.sort();
    assert_eq!(names, expected_names, "no .tmp or staging files may remain after failed write_atomic: {names:?}");

    // Release lock -> retry recovers cleanly with exact .bak bytes and no stray files.
    lock.release();
    let rec2 = engine.recover_pending();
    assert!(rec2.is_success(), "after releasing config.json lock recover must succeed: {}", rec2.message);
    assert_eq!(std::fs::read(&cfg_path).unwrap(), bak_bytes);
    assert!(!bak_path.exists());
    assert!(!engine.refresh(None).needs_recovery);
    g.verify_real_untouched();
}



