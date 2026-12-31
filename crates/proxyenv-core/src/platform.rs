//! Port of `src/ProxyEnv.App/Core/PlatformAdapters.cs` (1:1 semantics, plus FileSafety).
//! Owner: Task T1 (platform/config). Trait & type signatures are FROZEN.

use std::ffi::c_void;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use sha2::{Digest, Sha256};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, HANDLE, HLOCAL, HWND, LPARAM, WPARAM, ERROR_FILE_NOT_FOUND,
    ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR,
};
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetFileAttributesW, GetFileInformationByHandle, GetFullPathNameW, GetLongPathNameW,
    MoveFileExW, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, MOVEFILE_REPLACE_EXISTING, MOVE_FILE_FLAGS, OPEN_EXISTING,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegEnumValueW, RegOpenKeyExW, RegQueryValueExW,
    RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE,
    REG_SAM_FLAGS, REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    SendMessageTimeoutW, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE,
};

use crate::config::{EnvValue, EnvValueKind};

mod upper_invariant_table;

/// Exact .NET `string.ToUpperInvariant()` mapping: simple (single-scalar) invariant uppercase.
/// Unlike Rust `str::to_uppercase`, `'ß'` stays `'ß'` and `'ı'` stays `'ı'`.
/// Used for cross-language named mutex / single-instance event hash inputs. Does not trim.
pub fn upper_invariant(s: &str) -> String {
    use upper_invariant_table::{MULTI_UPPER, SIMPLE_UPPER};
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let cp = c as u32;
        if let Ok(i) = SIMPLE_UPPER.binary_search_by_key(&cp, |&(k, _)| k) {
            // Table generated from valid scalar values; from_u32 always succeeds.
            out.push(char::from_u32(SIMPLE_UPPER[i].1).unwrap_or(c));
        } else if let Ok(i) = MULTI_UPPER.binary_search_by_key(&cp, |&(k, _)| k) {
            out.push_str(MULTI_UPPER[i].1);
        } else {
            out.push(c);
        }
    }
    out
}

pub trait EnvironmentStore: Send + Sync {
    fn read(&self, name: &str) -> std::io::Result<EnvValue>;
    fn write(&self, name: &str, value: &str, kind: EnvValueKind) -> std::io::Result<()>;
    fn delete(&self, name: &str) -> std::io::Result<()>;
}

pub trait EnvironmentBroadcaster: Send + Sync {
    fn broadcast(&self);
}

pub trait Protector: Send + Sync {
    fn protect(&self, plaintext: &str) -> std::io::Result<String>;
    fn unprotect(&self, ciphertext_base64: &str) -> std::io::Result<String>;
}

pub trait FileStore: Send + Sync {
    fn exists(&self, path: &Path) -> bool;
    fn read_to_string(&self, path: &Path) -> std::io::Result<String>;
    fn write_atomic(&self, path: &Path, content: &str) -> std::io::Result<()>;
    fn delete(&self, path: &Path) -> std::io::Result<()>;
    fn move_file(&self, source: &Path, dest: &Path) -> std::io::Result<()>;
    /// Atomic move with overwrite (PhysicalFileStore uses single MoveFileExW MOVEFILE_REPLACE_EXISTING):
    /// never deletes `dest` beforehand, preserves exact source bytes, and leaves BOTH files untouched
    /// on failure (e.g. sharing lock on either side). Default impl keeps existing mock FileStore impls compiling.
    fn move_replace(&self, source: &Path, dest: &Path) -> std::io::Result<()> {
        if self.exists(dest) {
            let content = self.read_to_string(source)?;
            self.write_atomic(dest, &content)?;
            self.delete(source)
        } else {
            self.move_file(source, dest)
        }
    }
}

// ---------------------------------------------------------------------------
// Shared Windows helpers (pub(crate) so startup.rs and tests in this crate reuse)
// ---------------------------------------------------------------------------

pub(crate) fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn wide_path(p: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

pub(crate) fn win32_io_err(rc: WIN32_ERROR) -> io::Error {
    io::Error::from_raw_os_error(rc.0 as i32)
}

pub(crate) fn is_path_rooted_win(s: &str) -> bool {
    if s.starts_with('\\') || s.starts_with('/') {
        return true;
    }
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

pub(crate) fn is_path_fully_qualified_win(s: &str) -> bool {
    if s.starts_with("\\\\") {
        return true;
    }
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

/// Equivalent of .NET Path.GetFullPath on Windows (lexical normalization, no symlink resolution).
pub(crate) fn win_full_path_string(s: &str) -> io::Result<String> {
    let wide = wide_null(s);
    let mut buf = vec![0u16; 512];
    loop {
        let n = unsafe { GetFullPathNameW(PCWSTR(wide.as_ptr()), Some(&mut buf), None) };
        if n == 0 {
            return Err(io::Error::last_os_error());
        }
        if (n as usize) < buf.len() {
            return Ok(String::from_utf16_lossy(&buf[..n as usize]));
        }
        buf.resize(n as usize + 1, 0);
    }
}

fn norm_full(s: &str) -> io::Result<String> {
    win_full_path_string(s).map(|p| p.trim_end_matches(['\\', '/']).to_string())
}

pub(crate) struct RegKeyGuard(pub HKEY);

impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        if !self.0 .0.is_null() {
            unsafe { let _ = RegCloseKey(self.0); };
        }
    }
}

pub(crate) fn reg_open(sub_key: &str, access: REG_SAM_FLAGS) -> io::Result<Option<RegKeyGuard>> {
    let wide = wide_null(sub_key);
    let mut h = HKEY(std::ptr::null_mut());
    let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(wide.as_ptr()), Some(0), access, &mut h) };
    if rc == ERROR_SUCCESS {
        Ok(Some(RegKeyGuard(h)))
    } else if rc == ERROR_FILE_NOT_FOUND || rc == ERROR_PATH_NOT_FOUND {
        Ok(None)
    } else {
        Err(win32_io_err(rc))
    }
}

pub(crate) fn reg_create(sub_key: &str, access: REG_SAM_FLAGS) -> io::Result<RegKeyGuard> {
    let wide = wide_null(sub_key);
    let mut h = HKEY(std::ptr::null_mut());
    let rc = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(wide.as_ptr()),
            Some(0),
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            access,
            None,
            &mut h,
            None,
        )
    };
    if rc == ERROR_SUCCESS {
        Ok(RegKeyGuard(h))
    } else {
        Err(win32_io_err(rc))
    }
}

/// Raw RegQueryValueExW: (dwType, bytes), or None if value not found.
pub(crate) fn reg_query_raw(hkey: HKEY, name: &str) -> io::Result<Option<(u32, Vec<u8>)>> {
    let wname = wide_null(name);
    let mut ty = REG_VALUE_TYPE(0);
    let mut size = 0u32;
    let rc = unsafe { RegQueryValueExW(hkey, PCWSTR(wname.as_ptr()), None, Some(&mut ty), None, Some(&mut size)) };
    if rc == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if rc != ERROR_SUCCESS && rc != ERROR_MORE_DATA {
        return Err(win32_io_err(rc));
    }
    let mut buf = vec![0u8; (size as usize).max(16)];
    loop {
        let mut cb = buf.len() as u32;
        let rc = unsafe {
            RegQueryValueExW(
                hkey,
                PCWSTR(wname.as_ptr()),
                None,
                Some(&mut ty),
                Some(buf.as_mut_ptr()),
                Some(&mut cb),
            )
        };
        if rc == ERROR_MORE_DATA {
            buf.resize(((cb as usize) + 16).max(buf.len() * 2), 0);
            continue;
        }
        if rc == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if rc != ERROR_SUCCESS {
            return Err(win32_io_err(rc));
        }
        buf.truncate(cb as usize);
        return Ok(Some((ty.0, buf)));
    }
}

pub(crate) fn decode_reg_string(bytes: &[u8]) -> String {
    let n = bytes.len() / 2;
    let mut units: Vec<u16> = (0..n).map(|i| u16::from_le_bytes([bytes[2 * i], bytes[2 * i + 1]])).collect();
    // Matches .NET RegistryKey.GetValue: removes at most one trailing NUL.
    if units.last() == Some(&0) {
        units.pop();
    }
    String::from_utf16_lossy(&units)
}

pub(crate) fn encode_reg_string(value: &str) -> Vec<u8> {
    let wide = wide_null(value);
    let mut out = Vec::with_capacity(wide.len() * 2);
    for u in wide {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

pub(crate) fn reg_set_string(hkey: HKEY, name: &str, value: &str, kind: REG_VALUE_TYPE) -> io::Result<()> {
    let wname = wide_null(name);
    let data = encode_reg_string(value);
    let rc = unsafe { RegSetValueExW(hkey, PCWSTR(wname.as_ptr()), Some(0), kind, Some(&data)) };
    if rc == ERROR_SUCCESS { Ok(()) } else { Err(win32_io_err(rc)) }
}

fn reg_enum_names(hkey: HKEY) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    let mut index = 0u32;
    loop {
        let mut buf = vec![0u16; 256];
        loop {
            let mut len = buf.len() as u32;
            let rc = unsafe {
                RegEnumValueW(hkey, index, Some(PWSTR(buf.as_mut_ptr())), &mut len, None, None, None, None)
            };
            if rc == ERROR_MORE_DATA {
                let new_len = ((len as usize) + 2).max(buf.len() * 2);
                buf.resize(new_len, 0);
                continue;
            }
            if rc == ERROR_SUCCESS {
                names.push(String::from_utf16_lossy(&buf[..len as usize]));
                index += 1;
                break;
            } else if rc == ERROR_NO_MORE_ITEMS {
                return Ok(names);
            } else {
                return Err(win32_io_err(rc));
            }
        }
    }
}

fn eq_ordinal_ignore_case(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b) || a.to_lowercase() == b.to_lowercase()
}

fn find_actual_name(hkey: HKEY, name: &str) -> io::Result<Option<String>> {
    let names = reg_enum_names(hkey)?;
    Ok(names.into_iter().find(|n| eq_ordinal_ignore_case(n, name)))
}

fn kind_label_of_reg(dw_type: u32) -> String {
    // .NET GetValueKind maps REG_NONE(0)->None(-1) and unrecognized types->Unknown(0).
    match dw_type {
        0 => "REG_NONE".to_string(),
        3 => "REG_BINARY".to_string(),
        4 => "REG_DWORD".to_string(),
        7 => "REG_MULTI_SZ".to_string(),
        11 => "REG_QWORD".to_string(),
        _ => "Unknown".to_string(),
    }
}

fn get_file_attributes(path: &Path) -> Option<u32> {
    let wide = wide_path(path);
    let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    if attrs == u32::MAX { None } else { Some(attrs) }
}

struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0 .0.is_null() {
            unsafe { let _ = CloseHandle(self.0); };
        }
    }
}

// ---------------------------------------------------------------------------
// DPAPI
// ---------------------------------------------------------------------------

pub struct DpapiProtector;

impl DpapiProtector {
    pub fn new() -> Self { Self }
}

impl Default for DpapiProtector {
    fn default() -> Self { Self::new() }
}

struct LocalBlobGuard {
    ptr: *mut u8,
    len: usize,
}

impl Drop for LocalBlobGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                if self.len > 0 {
                    std::ptr::write_bytes(self.ptr, 0, self.len);
                }
                LocalFree(Some(HLOCAL(self.ptr as *mut c_void)));
            }
        }
    }
}

fn dpapi_run(input: &[u8], protect: bool) -> io::Result<Vec<u8>> {
    // Non-null buffer even for empty plaintext/ciphertext (matches C# AllocHGlobal(Max(1, len))).
    let mut in_buf = vec![0u8; input.len().max(1)];
    in_buf[..input.len()].copy_from_slice(input);
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: input.len() as u32,
        pbData: in_buf.as_mut_ptr(),
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();

    let res = unsafe {
        if protect {
            CryptProtectData(
                &in_blob,
                PCWSTR::null(),
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        } else {
            CryptUnprotectData(
                &in_blob,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        }
    };

    // Always zero temporary input buffer before release.
    in_buf.fill(0);

    let guard = LocalBlobGuard { ptr: out_blob.pbData, len: if res.is_ok() { out_blob.cbData as usize } else { 0 } };

    if let Err(err) = res {
        let win32 = io::Error::last_os_error().raw_os_error().unwrap_or(0);
        let code = if win32 != 0 { win32 } else { err.code().0 & 0xFFFF };
        drop(guard);
        return Err(io::Error::other(format!(
            "DPAPI {}失败 (Win32 {code})",
            if protect { "加密" } else { "解密" }
        )));
    }

    let len = out_blob.cbData as usize;
    let out = if len == 0 || out_blob.pbData.is_null() {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(out_blob.pbData, len).to_vec() }
    };
    drop(guard);
    Ok(out)
}

impl Protector for DpapiProtector {
    fn protect(&self, plaintext: &str) -> std::io::Result<String> {
        let raw = dpapi_run(plaintext.as_bytes(), true)?;
        Ok(STANDARD.encode(raw))
    }

    fn unprotect(&self, ciphertext_base64: &str) -> std::io::Result<String> {
        // Convert.FromBase64String ignores space, tab, CR and LF.
        let compact: Vec<u8> = ciphertext_base64
            .bytes()
            .filter(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
            .collect();
        let bytes = STANDARD
            .decode(&compact)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "密文不是有效的 Base64 字符串。"))?;
        let plain = dpapi_run(&bytes, false)?;
        String::from_utf8(plain)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "解密结果不是有效的 UTF-8 字符串。"))
    }
}

// ---------------------------------------------------------------------------
// RegistryEnvironmentStore
// ---------------------------------------------------------------------------

pub struct RegistryEnvironmentStore {
    pub(crate) sub_key_path: String,
}

impl RegistryEnvironmentStore {
    pub fn new(sub_key_path: &str) -> Result<Self, String> {
        let lower_prefix_hkey = sub_key_path.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("HKEY"));
        let lower_prefix_hkcu = sub_key_path.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("HKCU"));
        if sub_key_path.trim().is_empty()
            || is_path_rooted_win(sub_key_path)
            || lower_prefix_hkey
            || lower_prefix_hkcu
        {
            return Err("注册表路径必须是 HKCU 下的相对子键路径。".to_string());
        }
        Ok(Self { sub_key_path: sub_key_path.to_string() })
    }

    pub fn sub_key_path(&self) -> &str { &self.sub_key_path }
}

impl EnvironmentStore for RegistryEnvironmentStore {
    fn read(&self, name: &str) -> std::io::Result<EnvValue> {
        let Some(key) = reg_open(&self.sub_key_path, KEY_READ)? else {
            return Ok(EnvValue::missing());
        };
        let Some(actual) = find_actual_name(key.0, name)? else {
            return Ok(EnvValue::missing());
        };
        let Some((dw_type, data)) = reg_query_raw(key.0, &actual)? else {
            return Ok(EnvValue::missing());
        };
        if dw_type == REG_SZ.0 {
            Ok(EnvValue::of(&decode_reg_string(&data), EnvValueKind::String))
        } else if dw_type == REG_EXPAND_SZ.0 {
            Ok(EnvValue::of(&decode_reg_string(&data), EnvValueKind::ExpandString))
        } else {
            Ok(EnvValue::with_other_kind(
                true,
                "",
                EnvValueKind::Other,
                Some(&kind_label_of_reg(dw_type)),
            ))
        }
    }

    fn write(&self, name: &str, value: &str, kind: EnvValueKind) -> std::io::Result<()> {
        if kind == EnvValueKind::Other {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "不支持写入非字符串注册表类型。"));
        }
        let key = reg_create(&self.sub_key_path, KEY_READ | KEY_WRITE)?;
        let target = find_actual_name(key.0, name)?.unwrap_or_else(|| name.to_string());
        let reg_type = if kind == EnvValueKind::ExpandString { REG_EXPAND_SZ } else { REG_SZ };
        reg_set_string(key.0, &target, value, reg_type)
    }

    fn delete(&self, name: &str) -> std::io::Result<()> {
        let Some(key) = reg_open(&self.sub_key_path, KEY_READ | KEY_WRITE)? else {
            return Ok(());
        };
        if let Some(actual) = find_actual_name(key.0, name)? {
            let wname = wide_null(&actual);
            let rc = unsafe { RegDeleteValueW(key.0, PCWSTR(wname.as_ptr())) };
            if rc != ERROR_SUCCESS && rc != ERROR_FILE_NOT_FOUND {
                return Err(win32_io_err(rc));
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Broadcasters
// ---------------------------------------------------------------------------

pub struct WindowsEnvironmentBroadcaster;

impl WindowsEnvironmentBroadcaster {
    pub fn new() -> Self { Self }
}

impl Default for WindowsEnvironmentBroadcaster {
    fn default() -> Self { Self::new() }
}

impl EnvironmentBroadcaster for WindowsEnvironmentBroadcaster {
    fn broadcast(&self) {
        let param = wide_null("Environment");
        let mut result: usize = 0;
        // Best-effort notification; ignore return value and any errors.
        unsafe {
            SendMessageTimeoutW(
                HWND(0xFFFFusize as *mut c_void),
                WM_SETTINGCHANGE,
                WPARAM(0),
                LPARAM(param.as_ptr() as isize),
                SMTO_ABORTIFHUNG,
                5000,
                Some(&mut result),
            );
        }
    }
}

pub struct NullEnvironmentBroadcaster;

impl EnvironmentBroadcaster for NullEnvironmentBroadcaster {
    fn broadcast(&self) {}
}

// ---------------------------------------------------------------------------
// PhysicalFileStore & FileSafety
// ---------------------------------------------------------------------------

pub struct PhysicalFileStore;

impl PhysicalFileStore {
    pub fn new() -> Self { Self }
}

impl Default for PhysicalFileStore {
    fn default() -> Self { Self::new() }
}

fn random_hex32() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let addr = (&COUNTER as *const AtomicU64 as usize) as u64;
    let digest = Sha256::digest(format!("{pid}:{now}:{n}:{addr}").as_bytes());
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(32);
    for &b in &digest[..16] {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

fn decode_utf16_units(bytes: &[u8], little_endian: bool) -> String {
    let pairs = bytes.len() / 2;
    let units: Vec<u16> = (0..pairs)
        .map(|i| {
            let a = bytes[2 * i];
            let b = bytes[2 * i + 1];
            if little_endian { u16::from_le_bytes([a, b]) } else { u16::from_be_bytes([a, b]) }
        })
        .collect();
    let mut s = String::from_utf16_lossy(&units);
    if bytes.len() % 2 != 0 {
        s.push('\u{FFFD}');
    }
    s
}

fn decode_utf32_units(bytes: &[u8], little_endian: bool) -> String {
    let quads = bytes.len() / 4;
    let mut s = String::new();
    for i in 0..quads {
        let raw = [bytes[4 * i], bytes[4 * i + 1], bytes[4 * i + 2], bytes[4 * i + 3]];
        let v = if little_endian { u32::from_le_bytes(raw) } else { u32::from_be_bytes(raw) };
        s.push(char::from_u32(v).unwrap_or('\u{FFFD}'));
    }
    if bytes.len() % 4 != 0 {
        s.push('\u{FFFD}');
    }
    s
}

/// Matches .NET `File.ReadAllText(path, Encoding.UTF8)` (StreamReader with BOM auto-detection and
/// U+FFFD replacement fallback): BOM order UTF-8, UTF-32LE, UTF-32BE, UTF-16LE, UTF-16BE, then UTF-8 lossy.
fn decode_dotnet_text(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        String::from_utf8_lossy(&bytes[3..]).into_owned()
    } else if bytes.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) {
        decode_utf32_units(&bytes[4..], true)
    } else if bytes.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) {
        decode_utf32_units(&bytes[4..], false)
    } else if bytes.starts_with(&[0xFF, 0xFE]) {
        decode_utf16_units(&bytes[2..], true)
    } else if bytes.starts_with(&[0xFE, 0xFF]) {
        decode_utf16_units(&bytes[2..], false)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

fn move_file_ex(src: &Path, dst: &Path, flags: MOVE_FILE_FLAGS) -> io::Result<()> {
    let src_w = wide_path(src);
    let dst_w = wide_path(dst);
    unsafe { MoveFileExW(PCWSTR(src_w.as_ptr()), PCWSTR(dst_w.as_ptr()), flags) }
        .map_err(|_| io::Error::last_os_error())
}

impl FileStore for PhysicalFileStore {
    fn exists(&self, path: &Path) -> bool { path.is_file() }

    fn read_to_string(&self, path: &Path) -> std::io::Result<String> {
        FileSafety::ensure_regular_unlinked_file_or_missing(path)?;
        let bytes = std::fs::read(path)?;
        Ok(decode_dotnet_text(&bytes))
    }

    fn write_atomic(&self, path: &Path, content: &str) -> std::io::Result<()> {
        if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            FileSafety::ensure_directory_not_reparse(dir)?;
            FileSafety::ensure_regular_unlinked_file_or_missing(path)?;
            std::fs::create_dir_all(dir)?;
            FileSafety::ensure_directory_not_reparse(dir)?;
        } else {
            FileSafety::ensure_regular_unlinked_file_or_missing(path)?;
        }

        let mut tmp_path = PathBuf::new();
        let mut tmp_created = false;
        let result: io::Result<()> = (|| {
            let mut file_opt = None;
            for _ in 0..32 {
                let mut os = path.as_os_str().to_os_string();
                os.push(format!(".{}.tmp", random_hex32()));
                let candidate = PathBuf::from(os);
                match std::fs::OpenOptions::new().write(true).create_new(true).open(&candidate) {
                    Ok(f) => {
                        tmp_path = candidate;
                        tmp_created = true;
                        file_opt = Some(f);
                        break;
                    }
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(e),
                }
            }
            let mut f = file_opt.ok_or_else(|| io::Error::new(io::ErrorKind::AlreadyExists, "无法创建唯一临时文件。"))?;
            f.write_all(content.as_bytes())?;
            f.flush()?;
            f.sync_all()?;
            drop(f);
            move_file_ex(&tmp_path, path, MOVEFILE_REPLACE_EXISTING)
        })();

        if result.is_err() && tmp_created {
            let _ = std::fs::remove_file(&tmp_path);
        }
        result
    }

    fn delete(&self, path: &Path) -> std::io::Result<()> {
        FileSafety::ensure_regular_unlinked_file_or_missing(path)?;
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn move_file(&self, source: &Path, dest: &Path) -> std::io::Result<()> {
        FileSafety::ensure_regular_unlinked_file_or_missing(source)?;
        FileSafety::ensure_regular_unlinked_file_or_missing(dest)?;
        if let Some(dir) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
            FileSafety::ensure_directory_not_reparse(dir)?;
            std::fs::create_dir_all(dir)?;
        }
        // overwrite = false: fail if destination exists.
        move_file_ex(source, dest, MOVE_FILE_FLAGS(0))
    }

    fn move_replace(&self, source: &Path, dest: &Path) -> std::io::Result<()> {
        FileSafety::ensure_regular_unlinked_file_or_missing(source)?;
        FileSafety::ensure_regular_unlinked_file_or_missing(dest)?;
        if let Some(dir) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
            FileSafety::ensure_directory_not_reparse(dir)?;
        }
        // Single atomic NTFS rename+replace: raw bytes preserved, no delete-first window, no intermediate staging.
        // Fails cleanly (leaving both source and dest untouched) if either side is share-locked without DELETE.
        move_file_ex(source, dest, MOVEFILE_REPLACE_EXISTING)
    }
}

pub struct FileSafety;

impl FileSafety {
    pub fn ensure_directory_not_reparse(dir: &Path) -> std::io::Result<()> {
        let full_str = win_full_path_string(&dir.to_string_lossy())?;
        let full = PathBuf::from(&full_str);
        if let Some(attrs) = get_file_attributes(&full) {
            if attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
                return Err(io::Error::other(format!("拒绝通过符号链接或 junction 目录写入: {full_str}")));
            }
        }
        if let Some(parent) = full.parent() {
            if let Some(attrs) = get_file_attributes(parent) {
                if attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
                    return Err(io::Error::other(format!("上级目录为链接/junction，拒绝写入: {full_str}")));
                }
            }
        }
        Ok(())
    }

    pub fn ensure_regular_unlinked_file_or_missing(path: &Path) -> std::io::Result<()> {
        let wide = wide_path(path);
        let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
        if attrs == u32::MAX {
            let err = unsafe { GetLastError() };
            if err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND {
                return Ok(());
            }
            return Err(win32_io_err(err));
        }
        if attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err(io::Error::other("拒绝通过符号链接/reparse 文件读写配置。"));
        }
        if attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
            return Err(io::Error::other("路径是目录而非文件。"));
        }

        let h = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                0x8000_0000, // GENERIC_READ
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(FILE_ATTRIBUTE_NORMAL.0),
                None,
            )
        };
        let h = match h {
            Ok(h) => HandleGuard(h),
            Err(_) => {
                let code = io::Error::last_os_error().raw_os_error().unwrap_or(-1);
                return Err(io::Error::other(format!("无法检查配置文件句柄 (Win32 {code})")));
            }
        };
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(h.0, &mut info) }.is_ok() && info.nNumberOfLinks > 1 {
            return Err(io::Error::other("配置文件存在多重硬链接，拒绝读写以防影响其他位置文件。"));
        }
        Ok(())
    }

    pub fn has_reparse_point_in_chain(full_path: &Path) -> bool {
        let full_str = match win_full_path_string(&full_path.to_string_lossy()) {
            Ok(s) => s,
            Err(_) => full_path.to_string_lossy().replace('/', "\\"),
        };
        let bytes = full_str.as_bytes();
        let root_len = if full_str.starts_with("\\\\") {
            // UNC root \\server\share\
            let after = &full_str[2..];
            match after.find('\\') {
                Some(i1) => match full_str[2 + i1 + 1..].find('\\') {
                    Some(i2) => 2 + i1 + 1 + i2 + 1,
                    None => full_str.len(),
                },
                None => full_str.len(),
            }
        } else if bytes.len() >= 3 && bytes[1] == b':' && bytes[2] == b'\\' {
            3
        } else if full_str.starts_with('\\') {
            1
        } else {
            0
        };

        let mut current = PathBuf::from(&full_str[..root_len]);
        for seg in full_str[root_len..].split(['\\', '/']).filter(|s| !s.is_empty()) {
            current.push(seg);
            if let Some(attrs) = get_file_attributes(&current) {
                if attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
                    return true;
                }
            }
        }
        false
    }

    pub fn expand_long_path(full_path: &Path) -> Option<PathBuf> {
        if !full_path.is_dir() {
            return Some(full_path.to_path_buf());
        }
        let wide = wide_path(full_path);
        let mut buf = vec![0u16; 1024];
        let n = unsafe { GetLongPathNameW(PCWSTR(wide.as_ptr()), Some(&mut buf)) };
        if n == 0 || n as usize >= buf.len() {
            return None;
        }
        let s = String::from_utf16_lossy(&buf[..n as usize]);
        win_full_path_string(&s).ok().map(PathBuf::from)
    }

    pub fn has_linked_or_special_entries(full_dir: &Path) -> bool {
        if !full_dir.is_dir() {
            return false;
        }
        let rd = match std::fs::read_dir(full_dir) {
            Ok(rd) => rd,
            Err(_) => return true,
        };
        for entry in rd {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => return true,
            };
            let path = entry.path();
            let Some(attrs) = get_file_attributes(&path) else {
                return true;
            };
            if attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
                return true;
            }
            if attrs & FILE_ATTRIBUTE_DIRECTORY.0 == 0
                && Self::ensure_regular_unlinked_file_or_missing(&path).is_err()
            {
                return true;
            }
        }
        false
    }
}

// ---------------------------------------------------------------------------
// AppRuntimeOptions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppRuntimeOptions {
    pub data_dir: PathBuf,
    pub env_sub_key: String,
    pub is_isolated: bool,
    pub configuration_error: Option<String>,
}

fn folder_env(name: &str) -> String {
    match std::env::var(name) {
        Ok(v) if !v.is_empty() => v,
        _ => String::new(),
    }
}

fn local_app_data() -> String {
    let la = folder_env("LOCALAPPDATA");
    if !la.is_empty() {
        la
    } else {
        let up = folder_env("USERPROFILE");
        if up.is_empty() { String::new() } else { PathBuf::from(up).join("AppData\\Local").to_string_lossy().into_owned() }
    }
}

impl AppRuntimeOptions {
    pub const DATA_DIR_ENV_VAR: &'static str = "PROXYENV2_DATA_DIR";
    pub const ENV_KEY_ENV_VAR: &'static str = "PROXYENV2_ENV_KEY";
    pub const ISOLATED_KEY_PREFIX: &'static str = "Software\\ProxyEnv2.IsolatedTests\\";
    pub const ISOLATED_ROOT_FOLDER_NAME: &'static str = "ProxyEnv2.IsolatedTests";

    pub fn default_data_dir() -> PathBuf {
        PathBuf::from(local_app_data()).join("ProxyEnv2")
    }

    pub fn from_environment() -> Self {
        // var_os: set-but-non-Unicode must NOT be mistaken for unset (fail closed, never fall to production).
        let dir = std::env::var_os(Self::DATA_DIR_ENV_VAR).map(|s| s.to_string_lossy().into_owned());
        let key = std::env::var_os(Self::ENV_KEY_ENV_VAR).map(|s| s.to_string_lossy().into_owned());
        Self::resolve(dir.as_deref(), key.as_deref())
    }

    pub fn resolve(dir_env: Option<&str>, key_env: Option<&str>) -> Self {
        let la = local_app_data();
        let ra = folder_env("APPDATA");
        let up = folder_env("USERPROFILE");
        let tp = std::env::temp_dir().to_string_lossy().into_owned();

        let prod_dir = norm_full(&PathBuf::from(&la).join("ProxyEnv2").to_string_lossy())
            .unwrap_or_else(|_| PathBuf::from(&la).join("ProxyEnv2").to_string_lossy().into_owned());
        let prod_dir_buf = PathBuf::from(&prod_dir);

        let invalid = |reason: &str| Self {
            data_dir: PathBuf::from(&la).join("ProxyEnv2-InvalidIsolationConfig-DoNotUse"),
            env_sub_key: format!("{}InvalidConfig\\Environment", Self::ISOLATED_KEY_PREFIX),
            is_isolated: true,
            configuration_error: Some(reason.to_string()),
        };

        let has_dir = dir_env.is_some_and(|s| !s.trim().is_empty());
        let has_key = key_env.is_some_and(|s| !s.trim().is_empty());
        if !has_dir && !has_key {
            return Self {
                data_dir: prod_dir_buf,
                env_sub_key: "Environment".to_string(),
                is_isolated: false,
                configuration_error: None,
            };
        }

        if has_dir != has_key {
            return invalid("隔离验证参数必须成对设置：PROXYENV2_DATA_DIR 与 PROXYENV2_ENV_KEY 必须同时设置或同时不设置。已锁定一切写入，未访问真实环境变量或文件。");
        }

        let key = key_env.unwrap_or("").trim();
        let suffix = key
            .get(..Self::ISOLATED_KEY_PREFIX.len())
            .filter(|p| p.eq_ignore_ascii_case(Self::ISOLATED_KEY_PREFIX))
            .map(|_| &key[Self::ISOLATED_KEY_PREFIX.len()..])
            .unwrap_or("");
        if suffix.is_empty()
            || eq_ordinal_ignore_case(key, "Environment")
            || key.contains('/')
            || key.contains(':')
            || suffix.split('\\').any(|s| s.is_empty() || s == "." || s == "..")
        {
            return invalid(&format!(
                "隔离验证注册表键必须位于专用命名空间 {} 下的具体子键，不能指向真实 Environment 或其他键。已锁定写入。",
                Self::ISOLATED_KEY_PREFIX
            ));
        }

        let raw_dir = dir_env.unwrap_or("").trim();
        if !is_path_rooted_win(raw_dir) || raw_dir.contains('/') || raw_dir.contains('~') {
            return invalid("隔离验证数据目录必须是无短名(~)的规范绝对路径。已锁定写入。");
        }

        let raw_trimmed = raw_dir.trim_end_matches('\\');
        for (i, s) in raw_trimmed.split('\\').enumerate() {
            if i == 0 {
                continue; // drive designator "C:"
            }
            if s.is_empty() || s == "." || s == ".." || s.ends_with('.') || s.ends_with(' ') || s.contains(':') {
                return invalid("隔离验证数据目录含有 ..、点/空格结尾、空段或流名等不安全路径段。已锁定写入。");
            }
        }

        let iso_root_raw = norm_full(&PathBuf::from(&tp).join(Self::ISOLATED_ROOT_FOLDER_NAME).to_string_lossy());
        let full_dir_norm = norm_full(raw_dir).and_then(|fd| {
            let expanded = FileSafety::expand_long_path(Path::new(&fd));
            match expanded {
                Some(p) => norm_full(&p.to_string_lossy()),
                None => Ok(fd),
            }
        });
        let (iso_root, full_dir) = match (iso_root_raw, full_dir_norm) {
            (Ok(r), Ok(f)) => (r, f),
            _ => return invalid("隔离验证数据目录路径无效。已锁定写入。"),
        };

        let parent_ok = Path::new(&full_dir)
            .parent()
            .and_then(|p| norm_full(&p.to_string_lossy()).ok())
            .is_some_and(|pn| eq_ordinal_ignore_case(&pn, &iso_root));
        if !parent_ok {
            return invalid(&format!(
                "隔离验证数据目录必须是专用隔离根 {iso_root} 下的单级子目录（不能使用其他任意目录）。已锁定写入。"
            ));
        }

        let root_norm = if full_dir.len() >= 3 && full_dir.as_bytes()[1] == b':' {
            full_dir[..3].to_string()
        } else {
            Path::new(&full_dir)
                .ancestors()
                .last()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        let norm_or_raw = |s: &str| norm_full(s).unwrap_or_else(|_| s.to_string());
        let forbidden = [
            norm_or_raw(&prod_dir),
            norm_or_raw(&PathBuf::from(&ra).join("ProxyEnv").to_string_lossy()),
            norm_or_raw(&PathBuf::from(&ra).join("com.proxyenv.portable").to_string_lossy()),
            norm_or_raw(&PathBuf::from(&la).join("com.proxyenv.portable").to_string_lossy()),
            norm_or_raw(&la),
            norm_or_raw(&ra),
            norm_or_raw(&up),
            norm_or_raw(&tp),
            iso_root.clone(),
            norm_or_raw(&root_norm),
        ];
        if forbidden.iter().any(|f| eq_ordinal_ignore_case(f, &full_dir)) {
            return invalid("隔离验证数据目录与受保护目录重叠。已锁定写入。");
        }

        if FileSafety::has_reparse_point_in_chain(Path::new(&full_dir)) {
            return invalid("隔离验证路径链中存在符号链接或 junction（含中间父级或隔离根本身），无法证明目录独立。已锁定写入。");
        }

        if FileSafety::has_linked_or_special_entries(Path::new(&full_dir)) {
            return invalid("隔离验证数据目录内已存在链接/reparse 项或硬链接文件，拒绝读写以防影响外部文件。已锁定写入。");
        }

        Self {
            data_dir: PathBuf::from(full_dir),
            env_sub_key: key.to_string(),
            is_isolated: true,
            configuration_error: None,
        }
    }
}

pub struct LockedEnvironmentStore;

impl EnvironmentStore for LockedEnvironmentStore {
    fn read(&self, _name: &str) -> std::io::Result<EnvValue> { Ok(EnvValue::missing()) }
    fn write(&self, _name: &str, _value: &str, _kind: EnvValueKind) -> std::io::Result<()> {
        Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "隔离参数无效，环境写入已锁定。"))
    }
    fn delete(&self, _name: &str) -> std::io::Result<()> {
        Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "隔离参数无效，环境删除已锁定。"))
    }
}

pub struct LockedFileStore;

impl FileStore for LockedFileStore {
    fn exists(&self, _path: &Path) -> bool { false }
    fn read_to_string(&self, _path: &Path) -> std::io::Result<String> {
        Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "隔离参数无效，文件读取已锁定。"))
    }
    fn write_atomic(&self, _path: &Path, _content: &str) -> std::io::Result<()> {
        Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "隔离参数无效，文件写入已锁定。"))
    }
    fn delete(&self, _path: &Path) -> std::io::Result<()> {
        Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "隔离参数无效，文件删除已锁定。"))
    }
    fn move_file(&self, _source: &Path, _dest: &Path) -> std::io::Result<()> {
        Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "隔离参数无效，文件移动已锁定。"))
    }
}

#[cfg(test)]
mod platform_tests {
    use super::*;

    #[test]
    fn platform_dpapi_roundtrip_and_tamper() {
        let dp = DpapiProtector::new();
        assert_eq!(dp.unprotect(&dp.protect("").unwrap()).unwrap(), "");
        assert_eq!(dp.unprotect(&dp.protect("test-value").unwrap()).unwrap(), "test-value");
        let sample = "用户名中文:@/😀 secret token";
        let cipher = dp.protect(sample).unwrap();
        assert_ne!(cipher, sample);
        assert!(!cipher.contains("用户名"));
        assert_eq!(dp.unprotect(&cipher).unwrap(), sample);

        // Whitespace in base64 accepted like Convert.FromBase64String.
        let wrapped = format!("{} \r\n\t {}", &cipher[..4], &cipher[4..]);
        assert_eq!(dp.unprotect(&wrapped).unwrap(), sample);

        let mut raw_cipher = STANDARD.decode(&cipher).unwrap();
        let last = raw_cipher.len() - 1;
        raw_cipher[last] ^= 0x01;
        assert!(dp.unprotect(&STANDARD.encode(&raw_cipher)).is_err());
        assert!(dp.unprotect("not-valid-base64!!!").is_err());
        assert!(dp.unprotect("").is_err());
        // Random non-DPAPI blob fails cleanly.
        assert!(dp.unprotect(&STANDARD.encode([42u8; 64])).is_err());
    }

    #[test]
    fn platform_files_safety_and_atomic() {
        let tmp = tempfile::tempdir().unwrap();
        let pfs = PhysicalFileStore::new();
        let f1 = tmp.path().join("sub").join("config.json");
        assert!(!pfs.exists(&f1));
        // Read missing -> Err, delete missing -> Ok, ensure missing -> Ok.
        assert!(pfs.read_to_string(&f1).is_err());
        assert!(pfs.delete(&f1).is_ok());
        FileSafety::ensure_regular_unlinked_file_or_missing(&f1).unwrap();

        pfs.write_atomic(&f1, "hello 中文").unwrap();
        assert!(pfs.exists(&f1));
        let raw = std::fs::read(&f1).unwrap();
        assert_eq!(raw, "hello 中文".as_bytes()); // UTF-8 no BOM
        assert_eq!(pfs.read_to_string(&f1).unwrap(), "hello 中文");
        assert!(FileSafety::ensure_regular_unlinked_file_or_missing(&f1).is_ok());

        // BOM stripped on read.
        let bom_file = tmp.path().join("bom.json");
        let mut bom_bytes = vec![0xEF, 0xBB, 0xBF];
        bom_bytes.extend_from_slice(b"{\"a\":1}");
        std::fs::write(&bom_file, &bom_bytes).unwrap();
        assert_eq!(pfs.read_to_string(&bom_file).unwrap(), "{\"a\":1}");
        // BOM-less file still no BOM after rewrite.
        pfs.write_atomic(&bom_file, "重写").unwrap();
        assert_eq!(std::fs::read(&bom_file).unwrap(), "重写".as_bytes());

        // Lossy fallback matches File.ReadAllText(path, Encoding.UTF8): no InvalidData Err on bad bytes.
        let lossy_utf16 = tmp.path().join("lossy16.json");
        std::fs::write(&lossy_utf16, [0xFF, 0xFE, 0x80]).unwrap();
        assert_eq!(pfs.read_to_string(&lossy_utf16).unwrap(), "\u{FFFD}");
        let trunc_utf8 = tmp.path().join("trunc8.json");
        std::fs::write(&trunc_utf8, [0xE4, 0xB8]).unwrap();
        assert_eq!(pfs.read_to_string(&trunc_utf8).unwrap(), "\u{FFFD}");

        // Atomic overwrite and no leftover tmp files.
        pfs.write_atomic(&f1, "second").unwrap();
        assert_eq!(pfs.read_to_string(&f1).unwrap(), "second");
        let entries: Vec<_> = std::fs::read_dir(f1.parent().unwrap()).unwrap().collect();
        assert_eq!(entries.len(), 1, "no .tmp leftovers");

        // Move fails when destination exists, keeps both intact.
        let src = tmp.path().join("src.json");
        let dst = tmp.path().join("moved").join("dst.json");
        pfs.write_atomic(&src, "SRC").unwrap();
        assert!(pfs.move_file(&src, &dst).is_ok());
        assert!(!src.exists());
        assert_eq!(pfs.read_to_string(&dst).unwrap(), "SRC");
        pfs.write_atomic(&src, "SRC2").unwrap();
        assert!(pfs.move_file(&src, &dst).is_err(), "move must fail when dest exists");
        assert_eq!(pfs.read_to_string(&src).unwrap(), "SRC2");
        assert_eq!(pfs.read_to_string(&dst).unwrap(), "SRC");

        // Directory treated as file rejected.
        assert!(pfs.write_atomic(tmp.path(), "x").is_err());
        assert!(pfs.read_to_string(tmp.path()).is_err());
        assert!(pfs.delete(tmp.path()).is_err());

        // Hardlink refusal on all operations, victim untouched.
        let victim = tmp.path().join("victim.txt");
        std::fs::write(&victim, "VICTIM").unwrap();
        let hard = tmp.path().join("hard.json");
        std::fs::hard_link(&victim, &hard).unwrap();
        assert!(pfs.read_to_string(&hard).is_err());
        assert!(pfs.write_atomic(&hard, "OVERWRITE").is_err());
        assert!(pfs.delete(&hard).is_err());
        assert!(pfs.move_file(&hard, &tmp.path().join("hard_move.json")).is_err());
        assert!(pfs.write_atomic(&src, "x").is_ok());
        assert!(pfs.move_file(&src, &hard).is_err());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "VICTIM");
        assert!(FileSafety::has_linked_or_special_entries(tmp.path()));

        // Remove hardlink name (not victim) then dir clean of hardlinks.
        std::fs::remove_file(&hard).unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "VICTIM");

        // Write failure mid-way (after tmp written) preserves original file and cleans temp.
        // Share read/write (so pre-check open succeeds) but NOT delete (so rename/replace fails).
        let lock_target = tmp.path().join("locked.json");
        pfs.write_atomic(&lock_target, "ORIGINAL").unwrap();
        let lw = wide_path(&lock_target);
        let exclusive = unsafe {
            CreateFileW(
                PCWSTR(lw.as_ptr()),
                0x8000_0000,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        }.expect("open share-no-delete handle");
        let guard = HandleGuard(exclusive);
        assert!(pfs.write_atomic(&lock_target, "SHOULD FAIL").is_err());
        drop(guard);
        assert_eq!(pfs.read_to_string(&lock_target).unwrap(), "ORIGINAL");
        let leftovers: Vec<_> = std::fs::read_dir(tmp.path()).unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "failed atomic write must clean .tmp");
    }

    #[cfg(windows)]
    #[test]
    fn platform_file_links_and_reparse() {
        use std::os::windows::fs::{symlink_dir, symlink_file};
        let tmp = tempfile::tempdir().unwrap();
        let real_dir = tmp.path().join("real_dir");
        std::fs::create_dir(&real_dir).unwrap();
        std::fs::write(real_dir.join("keep.txt"), "keep").unwrap();

        // Symlink file.
        let target_file = tmp.path().join("target.txt");
        std::fs::write(&target_file, "TGT").unwrap();
        let link_file = tmp.path().join("link.json");
        match symlink_file(&target_file, &link_file) {
            Ok(()) => {
                let pfs = PhysicalFileStore::new();
                assert!(pfs.read_to_string(&link_file).is_err());
                assert!(pfs.write_atomic(&link_file, "x").is_err());
                assert!(pfs.delete(&link_file).is_err());
                assert_eq!(std::fs::read_to_string(&target_file).unwrap(), "TGT");
                assert!(FileSafety::has_linked_or_special_entries(tmp.path()));
            }
            Err(e) => println!("symlink_file privilege unavailable, skipping symlink asserts: {e}"),
        }

        // Directory junction/symlink chain checks.
        let link_dir = tmp.path().join("link_dir");
        let mut dir_link_ok = symlink_dir(&real_dir, &link_dir).is_ok();
        if !dir_link_ok {
            // Fallback to junction via cmd mklink /J (no console window, no privilege needed).
            use std::os::windows::process::CommandExt;
            let status = std::process::Command::new("cmd.exe")
                .args(["/c", "mklink", "/J"])
                .arg(&link_dir)
                .arg(&real_dir)
                .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            dir_link_ok = status.map(|s| s.success()).unwrap_or(false);
        }
        if dir_link_ok {
            assert!(FileSafety::has_reparse_point_in_chain(&link_dir.join("nonexistent_leaf.txt")));
            assert!(FileSafety::ensure_directory_not_reparse(&link_dir).is_err());
            assert!(FileSafety::has_linked_or_special_entries(tmp.path()));
            assert!(!FileSafety::has_reparse_point_in_chain(&real_dir.join("sub2")));
            // Remove link without touching target.
            let _ = std::fs::remove_dir(&link_dir);
        } else {
            println!("could not create dir symlink or junction, skipping dir reparse asserts");
        }
        assert!(real_dir.join("keep.txt").exists());

        // ExpandLongPath non-existent returns input unchanged.
        let missing = tmp.path().join("not_here");
        assert_eq!(FileSafety::expand_long_path(&missing), Some(missing));
    }

    #[test]
    fn platform_ctor_and_locked_stores() {
        assert!(RegistryEnvironmentStore::new("Environment").is_ok());
        for bad in ["", "   ", r"\Environment", "HKCU\\Environment", "hkcu", "HKEY_CURRENT_USER\\Environment"] {
            assert!(RegistryEnvironmentStore::new(bad).is_err(), "should reject {bad}");
        }
        let le = LockedEnvironmentStore;
        assert_eq!(le.read("HTTP_PROXY").unwrap(), EnvValue::missing());
        assert!(le.write("HTTP_PROXY", "x", EnvValueKind::String).is_err());
        assert!(le.delete("HTTP_PROXY").is_err());
        let lf = LockedFileStore;
        let p = Path::new("x");
        assert!(!lf.exists(p));
        assert!(lf.read_to_string(p).is_err());
        assert!(lf.write_atomic(p, "x").is_err());
        assert!(lf.delete(p).is_err());
        assert!(lf.move_file(p, p).is_err());

        // Null broadcaster and Windows broadcaster are non-panicking.
        NullEnvironmentBroadcaster.broadcast();
    }

    fn unhex(s: &str) -> String {
        assert!(s.len() % 2 == 0, "hex length even");
        let bytes: Vec<u8> = (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("valid hex"))
            .collect();
        String::from_utf8(bytes).expect("valid utf8")
    }

    fn unhex_opt(s: &str) -> Option<String> {
        if s == "NULL" { None } else { Some(unhex(s)) }
    }

    #[test]
    fn platform_csharp_authority_parity_vectors() {
        use crate::config::{Endpoint, ProxyConfig, SecretMask};
        use crate::startup::StartupRegistration;

        let data = include_str!("platform/parity_cases.txt");
        let mut counts = (0usize, 0usize, 0usize, 0usize, 0usize);
        let mut skipped_host_specific = 0usize;
        for line in data.lines().filter(|l| !l.trim().is_empty()) {
            let parts: Vec<&str> = line.split('\t').collect();
            match parts[0] {
                "mask" => {
                    assert_eq!(SecretMask::mask(&unhex(parts[1])), unhex(parts[2]), "SecretMask.Mask parity");
                    counts.0 += 1;
                }
                "ep" => {
                    let e = Endpoint::new(&unhex(parts[1]), &unhex(parts[2]));
                    assert_eq!(e.is_host_valid(), unhex(parts[3]) == "1", "HostValid parity for {:?}", e.host);
                    assert_eq!(e.is_port_valid(), unhex(parts[4]) == "1", "PortValid parity for {:?}", e.port);
                    counts.1 += 1;
                }
                "cfg" => {
                    let f: Vec<String> = parts[1..].iter().map(|s| unhex(s)).collect();
                    let cfg = ProxyConfig {
                        enabled: f[0] == "1",
                        http: f[1] == "1",
                        http_address: Endpoint::new(&f[2], &f[3]),
                        socks: f[4] == "1",
                        scheme: f[5].clone(),
                        reuse: f[6] == "1",
                        socks_address: Endpoint::new(&f[7], &f[8]),
                        bypass: f[9].clone(),
                        auth: f[10] == "1",
                        username: f[11].clone(),
                        password: f[12].clone(),
                        theme: f[13].clone(),
                    };
                    assert_eq!(cfg.uses_http_address(), f[14] == "1");
                    assert_eq!(cfg.is_bypass_valid(), f[15] == "1");
                    assert_eq!(cfg.is_valid(), f[16] == "1");
                    assert_eq!(cfg.scheme_normalized(), f[17]);
                    assert_eq!(cfg.user_info(), f[18], "user_info parity");
                    assert_eq!(cfg.http_url(), f[19], "http_url parity");
                    assert_eq!(cfg.socks_url(), f[20], "socks_url parity");
                    assert_eq!(cfg.values().join("\n"), f[21], "values parity");
                    counts.2 += 1;
                }
                "resolve" => {
                    let d_raw = unhex(parts[1]);
                    let k_raw = unhex(parts[2]);
                    let d = if d_raw == "<NULL>" { None } else { Some(d_raw.as_str()) };
                    let k = if k_raw == "<NULL>" { None } else { Some(k_raw.as_str()) };
                    let o = AppRuntimeOptions::resolve(d, k);
                    assert_eq!(o.data_dir.to_string_lossy(), unhex(parts[3]), "Resolve DataDir parity for dir={d_raw:?} key={k_raw:?}");
                    assert_eq!(o.env_sub_key, unhex(parts[4]), "Resolve EnvSubKey parity");
                    assert_eq!(o.is_isolated, unhex(parts[5]) == "1", "Resolve IsIsolated parity");
                    assert_eq!(o.configuration_error, unhex_opt(parts[6]), "Resolve ConfigurationError parity for dir={d_raw:?} key={k_raw:?}");
                    counts.3 += 1;
                }
                "startup" => {
                    let mode_or_custom = unhex(parts[1]);
                    let exe_s = unhex_opt(parts[2]);
                    let opt = if let Some(rest) = mode_or_custom.strip_prefix("custom|") {
                        let f: Vec<&str> = rest.split('|').collect();
                        assert_eq!(f.len(), 4);
                        AppRuntimeOptions {
                            data_dir: std::path::PathBuf::from(unhex(f[0])),
                            env_sub_key: unhex(f[1]),
                            is_isolated: f[2] == "1",
                            configuration_error: unhex_opt(f[3]),
                        }
                    } else if mode_or_custom == "prod" {
                        AppRuntimeOptions::resolve(None, None)
                    } else {
                        let iso_root = std::env::temp_dir().join("ProxyEnv2.IsolatedTests");
                        let good_leaf = iso_root.join("ParityProbeLeafT1");
                        AppRuntimeOptions::resolve(
                            Some(&good_leaf.to_string_lossy()),
                            Some(r"Software\ProxyEnv2.IsolatedTests\ParityProbe\Environment"),
                        )
                    };
                    // Skip the 2 prod rows embedding the C# host process's own exe path (different binary from Rust test binary);
                    // prod current-exe acceptance is verified with std::env::current_exe() in startup unit tests and below.
                    if mode_or_custom == "prod" {
                        if let Some(es) = &exe_s {
                            if es.to_lowercase().contains("gen_parity") {
                                skipped_host_specific += 1;
                                continue;
                            }
                        }
                    }
                    let r = StartupRegistration::new(&opt, exe_s.as_deref().map(std::path::Path::new));
                    let ctx = format!("mode={} exe={exe_s:?}", if mode_or_custom.starts_with("custom|") { "custom" } else { &mode_or_custom });
                    assert_eq!(r.run_sub_key, unhex_opt(parts[3]), "runSubKey parity {ctx}");
                    assert_eq!(r.command, unhex_opt(parts[4]), "command parity {ctx}");
                    assert_eq!(r.lock_message, unhex(parts[5]), "lockMessage parity {ctx}");
                    counts.4 += 1;
                }
                other => panic!("unknown parity group {other}"),
            }
        }
        println!("C# parity vectors verified: mask={} ep={} cfg={} resolve={} startup={}", counts.0, counts.1, counts.2, counts.3, counts.4);
        assert_eq!(skipped_host_specific, 2);
        assert_eq!(counts.0 + counts.1 + counts.2 + counts.3 + counts.4 + skipped_host_specific, 203);

        // Prod current-exe positive case using Rust's own current_exe (no set_enabled called on prod options).
        let cur = std::env::current_exe().unwrap();
        let prod_cur = StartupRegistration::new(&AppRuntimeOptions::resolve(None, None), Some(&cur));
        assert_eq!(prod_cur.lock_message, "");
        assert_eq!(prod_cur.command.as_deref(), Some(format!("\"{}\" --startup", cur.to_string_lossy()).as_str()));
    }

    #[test]
    fn platform_upper_invariant_dotnet_vectors() {
        use upper_invariant_table::{MULTI_UPPER, SIMPLE_UPPER};

        // Table invariants: sorted strictly ascending, no duplicate keys.
        assert!(SIMPLE_UPPER.windows(2).all(|w| w[0].0 < w[1].0), "SIMPLE_UPPER sorted ascending");
        assert!(MULTI_UPPER.windows(2).all(|w| w[0].0 < w[1].0), "MULTI_UPPER sorted ascending");

        // (input utf8 hex, expected utf8 hex) computed directly by .NET ToUpperInvariant().
        let vectors = [
            ("61", "41"),             // 'a' -> 'A'
            ("7A", "5A"),             // 'z' -> 'Z'
            ("41", "41"),             // 'A' unchanged
            ("5A", "5A"),             // 'Z' unchanged
            ("30", "30"),             // '0' unchanged
            ("20", "20"),             // space unchanged
            ("C39F", "C39F"),         // 'ß' stays 'ß' (Rust to_uppercase gives "SS")
            ("C4B1", "C4B1"),         // 'ı' stays 'ı' (Rust to_uppercase gives "I")
            ("C4B0", "C4B0"),         // 'İ' unchanged
            ("C5BF", "53"),           // 'ſ' -> 'S'
            ("EFAC80", "EFAC80"),     // 'ﬀ' stays 'ﬀ' (Rust gives "FF")
            ("EFAC81", "EFAC81"),     // 'ﬁ' stays 'ﬁ'
            ("EFAC82", "EFAC82"),     // 'ﬂ' stays 'ﬂ'
            ("CF82", "CEA3"),         // 'ς' -> 'Σ'
            ("CF83", "CEA3"),         // 'σ' -> 'Σ'
            ("CEA3", "CEA3"),         // 'Σ' unchanged
            ("E4B8AD", "E4B8AD"),     // '中' unchanged
            ("C3A9", "C389"),         // 'é' -> 'É'
            ("C3A0", "C380"),         // 'à' -> 'À'
            ("C3B8", "C398"),         // 'ø' -> 'Ø'
            ("C3A6", "C386"),         // 'æ' -> 'Æ'
            ("C2B5", "CE9C"),         // 'µ' -> 'Μ'
            ("F09F9880", "F09F9880"), // '😀' unchanged
            ("F09090A8", "F0909080"), // Deseret U+10428 -> U+10400 (non-BMP 1->1)
            ("F0909080", "F0909080"), // Deseret capital unchanged
            ("E284AA", "E284AA"),     // Kelvin sign 'K' unchanged
            ("E284AB", "E284AB"),     // Angstrom sign 'Å' unchanged
            ("E1BE80", "E1BE88"),     // Greek with psili -> simple title form
            ("CE90", "CE90"),         // Greek dialytika tonos unchanged under simple mapping
            ("C7B0", "C7B0"),         // 'ǰ' unchanged (expanding uppercase not applied)
        ];
        assert!(vectors.len() >= 20);
        for (in_hex, out_hex) in vectors {
            let input = unhex(in_hex);
            let expected = unhex(out_hex);
            assert_eq!(upper_invariant(&input), expected, "upper_invariant({input:?}) parity");
            // Single char function matches whole-string on concatenation.
            assert_eq!(upper_invariant(&format!(" {input} ")), format!(" {expected} "), "no trim / boundary behavior");
        }
        assert_eq!(upper_invariant(""), "");
        assert_eq!(upper_invariant("  aBßıſ  "), "  ABßıS  ");
    }
}


#[cfg(test)]
mod move_replace_tests {
    use super::*;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Storage::FileSystem::{CreateFileW, FILE_ATTRIBUTE_NORMAL};

    struct DirGuard(PathBuf);
    impl Drop for DirGuard {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    fn lock_no_delete(path: &Path) -> windows::Win32::Foundation::HANDLE {
        let w: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            CreateFileW(
                PCWSTR(w.as_ptr()),
                0x8000_0000, // GENERIC_READ
                FILE_SHARE_READ | FILE_SHARE_WRITE, // no FILE_SHARE_DELETE!
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
            .expect("open lock handle")
        }
    }

    #[test]
    fn physical_move_replace_preserves_raw_bytes_and_never_deletes_on_lock() {
        let root = std::env::temp_dir().join("ProxyEnv2.IsolatedTests").join(format!("mr-{}-{}", std::process::id(), random_hex32()));
        std::fs::create_dir_all(&root).unwrap();
        let _g = DirGuard(root.clone());
        let store = PhysicalFileStore;
        let cfg = root.join("config.json");
        let bak = root.join("config.json.corrupt-test.bak");

        let raw_orig: Vec<u8> = vec![0xFF, 0xFE, 0x7B, 0x00, 0xFF, 0xC0, 0x00];
        std::fs::write(&cfg, b"NEW_CONFIG_BYTES").unwrap();
        std::fs::write(&bak, &raw_orig).unwrap();

        // 1. Source .bak share-locked without DELETE -> Err, both files unchanged.
        let h_src = lock_no_delete(&bak);
        assert!(store.move_replace(&bak, &cfg).is_err());
        unsafe { let _ = CloseHandle(h_src); }
        assert_eq!(std::fs::read(&cfg).unwrap(), b"NEW_CONFIG_BYTES");
        assert_eq!(std::fs::read(&bak).unwrap(), raw_orig);

        // 2. Target config.json share-locked without DELETE -> Err, both files unchanged (no pre-delete!).
        let h_dst = lock_no_delete(&cfg);
        assert!(store.move_replace(&bak, &cfg).is_err());
        unsafe { let _ = CloseHandle(h_dst); }
        assert_eq!(std::fs::read(&cfg).unwrap(), b"NEW_CONFIG_BYTES");
        assert_eq!(std::fs::read(&bak).unwrap(), raw_orig);

        // 3. Unlocked -> single atomic replace, exact raw bytes preserved, .bak consumed.
        store.move_replace(&bak, &cfg).unwrap();
        assert_eq!(std::fs::read(&cfg).unwrap(), raw_orig);
        assert!(!bak.exists());
        let entries: Vec<_> = std::fs::read_dir(&root).unwrap().collect();
        assert_eq!(entries.len(), 1, "only config.json should remain (no tmp/staging leftovers)");
    }
}