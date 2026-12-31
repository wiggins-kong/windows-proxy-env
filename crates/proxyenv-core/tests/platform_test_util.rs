//! Shared helpers for T1 platform tests. Only touches isolated HKCU subkeys and isolated Temp dirs.
//! Note: also named `platform_*.rs` so it complies with T1 file ownership; runs 0 tests as a standalone target.

#![allow(dead_code)]

use std::collections::hash_map::DefaultHasher;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use proxyenv_core::AppRuntimeOptions;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegEnumValueW, RegOpenKeyExW,
    RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE,
    REG_OPTION_NON_VOLATILE, REG_SAM_FLAGS,
};

pub const PROD_RUN_SUB_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

pub fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn unique_id(prefix: &str) -> String {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let n = COUNT.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{prefix}-{}-{nanos:x}-{n:x}", std::process::id())
}

pub struct TestKey(pub HKEY);

impl Drop for TestKey {
    fn drop(&mut self) {
        if !self.0 .0.is_null() {
            unsafe { let _ = RegCloseKey(self.0); };
        }
    }
}

pub fn open_hkcu(sub_key: &str, write: bool) -> Option<TestKey> {
    let wide = wide_null(sub_key);
    let mut h = HKEY(std::ptr::null_mut());
    let access: REG_SAM_FLAGS = if write { KEY_READ | KEY_WRITE } else { KEY_READ };
    let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(wide.as_ptr()), Some(0), access, &mut h) };
    if rc == ERROR_SUCCESS {
        Some(TestKey(h))
    } else if rc == ERROR_FILE_NOT_FOUND || rc == ERROR_PATH_NOT_FOUND {
        None
    } else {
        panic!("open_hkcu failed for isolated/read key with code {}", rc.0);
    }
}

pub fn create_hkcu(sub_key: &str) -> TestKey {
    let wide = wide_null(sub_key);
    let mut h = HKEY(std::ptr::null_mut());
    let rc = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(wide.as_ptr()),
            Some(0),
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_READ | KEY_WRITE,
            None,
            &mut h,
            None,
        )
    };
    assert_eq!(rc, ERROR_SUCCESS, "create_hkcu failed with {}", rc.0);
    TestKey(h)
}

pub fn set_raw_value(hkey: HKEY, name: &str, dw_type: u32, data: &[u8]) {
    let wname = wide_null(name);
    let rc = unsafe {
        RegSetValueExW(hkey, PCWSTR(wname.as_ptr()), Some(0), windows::Win32::System::Registry::REG_VALUE_TYPE(dw_type), Some(data))
    };
    assert_eq!(rc, ERROR_SUCCESS, "set_raw_value failed with {}", rc.0);
}

pub fn set_reg_string_raw(hkey: HKEY, name: &str, value: &str, expand: bool) {
    let wide = wide_null(value);
    let mut bytes = Vec::with_capacity(wide.len() * 2);
    for u in wide {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    set_raw_value(hkey, name, if expand { 2 } else { 1 }, &bytes);
}

pub fn query_raw_value(hkey: HKEY, name: &str) -> Option<(u32, Vec<u8>)> {
    let wname = wide_null(name);
    let mut size = 0u32;
    let mut ty = windows::Win32::System::Registry::REG_VALUE_TYPE(0);
    let rc = unsafe { RegQueryValueExW(hkey, PCWSTR(wname.as_ptr()), None, Some(&mut ty), None, Some(&mut size)) };
    if rc == ERROR_FILE_NOT_FOUND {
        return None;
    }
    assert!(rc == ERROR_SUCCESS || rc == ERROR_MORE_DATA, "RegQueryValueEx size failed {}", rc.0);
    let mut buf = vec![0u8; (size as usize).max(16)];
    loop {
        let mut cb = buf.len() as u32;
        let rc = unsafe {
            RegQueryValueExW(hkey, PCWSTR(wname.as_ptr()), None, Some(&mut ty), Some(buf.as_mut_ptr()), Some(&mut cb))
        };
        if rc == ERROR_MORE_DATA {
            buf.resize(((cb as usize) + 16).max(buf.len() * 2), 0);
            continue;
        }
        if rc == ERROR_FILE_NOT_FOUND {
            return None;
        }
        assert_eq!(rc, ERROR_SUCCESS, "RegQueryValueEx read failed {}", rc.0);
        buf.truncate(cb as usize);
        return Some((ty.0, buf));
    }
}

pub fn delete_raw_value(hkey: HKEY, name: &str) {
    let wname = wide_null(name);
    unsafe { let _ = RegDeleteValueW(hkey, PCWSTR(wname.as_ptr())); };
}

pub fn value_names(hkey: HKEY) -> Vec<String> {
    let mut names = Vec::new();
    let mut i = 0u32;
    loop {
        let mut buf = vec![0u16; 512];
        let mut len = buf.len() as u32;
        let rc = unsafe {
            RegEnumValueW(hkey, i, Some(PWSTR(buf.as_mut_ptr())), &mut len, None, None, None, None)
        };
        if rc == ERROR_NO_MORE_ITEMS {
            break;
        }
        if rc == ERROR_MORE_DATA {
            continue;
        }
        assert_eq!(rc, ERROR_SUCCESS, "RegEnumValueW failed {}", rc.0);
        names.push(String::from_utf16_lossy(&buf[..len as usize]));
        i += 1;
    }
    names
}

/// Snapshot of all values as (name_utf16, dw_type, raw_bytes) sorted by UTF-16 code units.
/// Debug/Display only show count + hash, never raw value contents (protects secrets on failure).
#[derive(Clone, PartialEq, Eq)]
pub struct KeySnapshot(Vec<(Vec<u16>, u32, Vec<u8>)>);

impl fmt::Debug for KeySnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut h = DefaultHasher::new();
        self.0.hash(&mut h);
        write!(f, "KeySnapshot(values={}, hash={:016x})", self.0.len(), h.finish())
    }
}

pub fn snapshot_key(sub_key: &str) -> KeySnapshot {
    let Some(k) = open_hkcu(sub_key, false) else { return KeySnapshot(Vec::new()) };
    let mut items: Vec<(Vec<u16>, u32, Vec<u8>)> = Vec::new();
    let mut i = 0u32;
    loop {
        let mut name_buf = vec![0u16; 512];
        let mut name_len = name_buf.len() as u32;
        let mut data_buf = vec![0u8; 4096];
        let mut data_len = data_buf.len() as u32;
        let mut ty = windows::Win32::System::Registry::REG_VALUE_TYPE(0);
        let rc = unsafe {
            RegEnumValueW(
                k.0,
                i,
                Some(PWSTR(name_buf.as_mut_ptr())),
                &mut name_len,
                None,
                Some(&mut ty.0),
                Some(data_buf.as_mut_ptr()),
                Some(&mut data_len),
            )
        };
        if rc == ERROR_NO_MORE_ITEMS {
            break;
        }
        if rc == ERROR_MORE_DATA {
            // Read value name via query by index not needed; enlarge both buffers and retry same index.
            // name_buf fixed 512 may itself be too small, handled by larger allocation below on repeated retry:
            name_buf.resize(name_len as usize + 64, 0);
            data_buf.resize(data_len as usize + 64, 0);
            // Retry immediately with enlarged buffers without incrementing i:
            loop {
                name_len = name_buf.len() as u32;
                data_len = data_buf.len() as u32;
                let rc2 = unsafe {
                    RegEnumValueW(
                        k.0,
                        i,
                        Some(PWSTR(name_buf.as_mut_ptr())),
                        &mut name_len,
                        None,
                        Some(&mut ty.0),
                        Some(data_buf.as_mut_ptr()),
                        Some(&mut data_len),
                    )
                };
                if rc2 == ERROR_MORE_DATA {
                    name_buf.resize(name_buf.len() * 2, 0);
                    data_buf.resize(data_buf.len() * 2, 0);
                    continue;
                }
                assert_eq!(rc2, ERROR_SUCCESS, "RegEnumValueW retry failed {}", rc2.0);
                break;
            }
        } else {
            assert_eq!(rc, ERROR_SUCCESS, "RegEnumValueW snapshot failed {}", rc.0);
        }
        let name = &name_buf[..name_len as usize];
        let data = &data_buf[..data_len as usize];
        items.push((name.to_vec(), ty.0, data.to_vec()));
        i += 1;
    }
    items.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    KeySnapshot(items)
}

pub struct RealEnvGuard {
    env_before: KeySnapshot,
    run_before: KeySnapshot,
}

impl RealEnvGuard {
    pub fn new() -> Self {
        Self {
            env_before: snapshot_key("Environment"),
            run_before: snapshot_key(PROD_RUN_SUB_KEY),
        }
    }

    pub fn assert_unchanged(&self, context: &str) {
        let env_now = snapshot_key("Environment");
        let run_now = snapshot_key(PROD_RUN_SUB_KEY);
        assert!(self.env_before == env_now, "{context}: real HKCU\\Environment changed!");
        assert!(self.run_before == run_now, "{context}: real HKCU\\...\\Run changed!");
    }
}

impl Drop for RealEnvGuard {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.assert_unchanged("RealEnvGuard Drop");
        }
    }
}

pub struct IsolatedInstance {
    pub id: String,
    pub root_sub_key: String,
    pub env_sub_key: String,
    pub run_sub_key: String,
    pub data_dir: PathBuf,
    pub iso_root: PathBuf,
    pub options: AppRuntimeOptions,
    pub real_guard: RealEnvGuard,
}

impl IsolatedInstance {
    pub fn new(prefix: &str) -> Self {
        let real_guard = RealEnvGuard::new();
        let id = unique_id(prefix);
        let root_sub_key = format!("Software\\ProxyEnv2.IsolatedTests\\{id}");
        let env_sub_key = format!("{root_sub_key}\\Environment");
        let run_sub_key = format!("{root_sub_key}\\Run");
        let iso_root = std::env::temp_dir().join("ProxyEnv2.IsolatedTests");
        let data_dir = iso_root.join(&id);
        std::fs::create_dir_all(&data_dir).expect("create isolated data dir");
        let options = AppRuntimeOptions::resolve(
            Some(&data_dir.to_string_lossy()),
            Some(&env_sub_key),
        );
        assert!(
            options.configuration_error.is_none() && options.is_isolated,
            "fixture isolated options should resolve cleanly: {:?}",
            options.configuration_error
        );
        Self { id, root_sub_key, env_sub_key, run_sub_key, data_dir, iso_root, options, real_guard }
    }

    pub fn assert_real_unchanged(&self) {
        self.real_guard.assert_unchanged("isolated instance check");
    }

    /// Verify our own isolated registry subtree has been removed (after explicit cleanup).
    pub fn assert_registry_cleaned(&self) {
        assert!(open_hkcu(&self.root_sub_key, false).is_none(), "own isolated root subkey must be removed");
        assert!(!self.data_dir.exists(), "own isolated data dir must be removed");
    }

    pub fn cleanup_now(mut self) {
        self.clean_resources();
    }

    fn clean_resources(&mut self) {
        // Delete ONLY our own <instanceId> child subtree under IsolatedTests; never delete the shared parent.
        let parent_sub = r"Software\ProxyEnv2.IsolatedTests";
        let pwide = wide_null(parent_sub);
        let mut ph = HKEY(std::ptr::null_mut());
        const DELETE_ACCESS: u32 = 0x0001_0000;
        let rc = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(pwide.as_ptr()),
                Some(0),
                REG_SAM_FLAGS(KEY_READ.0 | KEY_WRITE.0 | DELETE_ACCESS),
                &mut ph,
            )
        };
        if rc == ERROR_SUCCESS {
            let id_wide = wide_null(&self.id);
            unsafe { let _ = RegDeleteTreeW(ph, PCWSTR(id_wide.as_ptr())); };
            unsafe { let _ = RegCloseKey(ph); };
        }
        // Only remove data_dir when it is directly <TEMP>\ProxyEnv2.IsolatedTests\<our id>.
        if self.data_dir.parent() == Some(self.iso_root.as_path())
            && self.data_dir.file_name().is_some_and(|n| n.to_string_lossy() == self.id)
        {
            if self.data_dir.exists() {
                let _ = std::fs::remove_dir_all(&self.data_dir);
            }
        }
    }
}

impl Drop for IsolatedInstance {
    fn drop(&mut self) {
        self.clean_resources();
    }
}

pub fn make_junction(link: &std::path::Path, target: &std::path::Path) -> bool {
    use std::os::windows::process::CommandExt;
    let status = std::process::Command::new("cmd.exe")
        .arg("/c")
        .arg("mklink")
        .arg("/J")
        .arg(link)
        .arg(target)
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    status.map(|s| s.success()).unwrap_or(false) && link.exists()
}

pub fn remove_junction(link: &std::path::Path) {
    // remove_dir on a junction removes the junction itself, not its target.
    let _ = std::fs::remove_dir(link);
}
