//! Per-session single-instance guard (Rust port of `SingleInstanceScope` in `src/ProxyEnv.App/App.xaml.cs`).
//! Owner: Task T4. Public signatures are FROZEN.

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc::Sender, Arc, Mutex};
use std::thread::JoinHandle;

use proxyenv_core::AppRuntimeOptions;
use sha2::{Digest, Sha256};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, HANDLE, ERROR_ALREADY_EXISTS, WAIT_FAILED, WAIT_OBJECT_0,
};
use windows::Win32::Storage::FileSystem::GetFullPathNameW;
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};

use crate::native::NativeEvent;

pub struct SingleInstanceScope {
    pub is_primary: bool,
    pub(crate) handle: isize,
    pub(crate) stop_flag: Arc<AtomicBool>,
    listener: Mutex<Option<JoinHandle<()>>>,
}

impl SingleInstanceScope {
    /// Win32 `CreateEventW(NULL, FALSE /*auto-reset*/, FALSE /*nonsignaled*/, name)`;
    /// `is_primary = GetLastError() != ERROR_ALREADY_EXISTS`. Must never block or fail window creation on error.
    pub fn new(runtime: &AppRuntimeOptions) -> Self {
        let name = Self::event_name_for(runtime);
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let (handle, is_primary) = unsafe {
            match CreateEventW(None, false, false, PCWSTR(wide.as_ptr())) {
                Ok(h) if !h.0.is_null() => {
                    // Read GetLastError immediately, before any other call can clobber it.
                    let err = GetLastError();
                    (h.0 as isize, err != ERROR_ALREADY_EXISTS)
                }
                _ => (0, true),
            }
        };
        Self {
            is_primary,
            handle,
            stop_flag: Arc::new(AtomicBool::new(false)),
            listener: Mutex::new(None),
        }
    }

    /// Exact C# formula (`App.xaml.cs:88-95`):
    /// `scope` = `runtime.is_isolated` ? `"isolated|" + upper(full_data_dir_without_trailing_backslash) + "|" + upper(env_sub_key)` : `"production"`;
    /// `hash` = UPPERCASE hex of SHA256(UTF8(scope)), first 32 chars;
    /// returns `@"Local\ProxyEnv2.UI.Activate." + hash`.
    pub fn event_name_for(runtime: &AppRuntimeOptions) -> String {
        let scope = if runtime.is_isolated {
            let full = full_path_for_hash(&runtime.data_dir);
            format!(
                "isolated|{}|{}",
                proxyenv_core::platform::upper_invariant(full.trim_end_matches('\\')),
                proxyenv_core::platform::upper_invariant(&runtime.env_sub_key)
            )
        } else {
            "production".to_string()
        };
        let digest = Sha256::digest(scope.as_bytes());
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        let mut name = String::with_capacity(56);
        name.push_str(r"Local\ProxyEnv2.UI.Activate.");
        for b in digest.iter().take(16) {
            name.push(HEX[(b >> 4) as usize] as char);
            name.push(HEX[(b & 0x0F) as usize] as char);
        }
        name
    }

    pub fn signal_existing(&self) -> bool {
        if self.handle == 0 {
            return false;
        }
        unsafe { SetEvent(HANDLE(self.handle as *mut c_void)).is_ok() }
    }

    /// Spawns listener thread waiting on the AutoReset event (with bounded timeout loop so `Drop` stops cleanly);
    /// on signal sends `NativeEvent::ActivateExisting` to `sender`. Returns false if not primary or failed.
    pub fn start_listening(&self, sender: Sender<NativeEvent>) -> bool {
        if !self.is_primary || self.handle == 0 || self.stop_flag.load(Ordering::Acquire) {
            return false;
        }
        let mut guard = self.listener.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_some() {
            return false;
        }
        let handle_val = self.handle;
        let stop_flag = Arc::clone(&self.stop_flag);
        match std::thread::Builder::new()
            .name("proxyenv-single-instance".to_string())
            .spawn(move || {
                let handle = HANDLE(handle_val as *mut c_void);
                loop {
                    if stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                    let rc = unsafe { WaitForSingleObject(handle, 100) };
                    // Stop always wins over a signal that raced with Drop.
                    if stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                    if rc.0 == WAIT_OBJECT_0.0 {
                        if sender.send(NativeEvent::ActivateExisting).is_err() {
                            break;
                        }
                    } else if rc.0 == WAIT_FAILED.0 {
                        break;
                    }
                }
            })
        {
            Ok(join) => {
                *guard = Some(join);
                true
            }
            Err(_) => false,
        }
    }
}

impl Drop for SingleInstanceScope {
    fn drop(&mut self) {
        // Never SetEvent in Drop: on a non-primary instance this handle points to the SHARED named
        // event, so signaling here would wake the primary window (e.g. a dropped --startup duplicate).
        // The listener waits with a 100 ms timeout and polls stop_flag, so join finishes within ~100 ms.
        self.stop_flag.store(true, Ordering::Release);
        let join = self
            .listener
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(join) = join {
            let _ = join.join();
        }
        if self.handle != 0 {
            unsafe {
                let _ = CloseHandle(HANDLE(self.handle as *mut c_void));
            }
            self.handle = 0;
        }
    }
}

/// Equivalent of .NET `Path.GetFullPath(path)` on Windows without `\\?\` extended-length prefix.
fn full_path_for_hash(path: &Path) -> String {
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut buf = vec![0u16; 1024];
    for _ in 0..4 {
        let len = unsafe { GetFullPathNameW(PCWSTR(wide.as_ptr()), Some(&mut buf), None) } as usize;
        if len == 0 {
            break;
        }
        if len < buf.len() {
            return String::from_utf16_lossy(&buf[..len]);
        }
        buf.resize(len + 1, 0);
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    absolute.to_string_lossy().replace('/', "\\")
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn event_name_uses_dotnet_invariant_uppercase_for_non_ascii() {
        // UTF-16 verified .NET vector for C:\Temp\<U+00DF>Dir<U+0131>\ and key <U+00DF><U+0131>.
        let dir = format!(r"C:\Temp\{}Dir{}\", '\u{00DF}', '\u{0131}');
        let key = format!(r"Software\ProxyEnv2.IsolatedTests\{}{}\Environment", '\u{00DF}', '\u{0131}');
        let rt = AppRuntimeOptions {
            data_dir: PathBuf::from(dir),
            env_sub_key: key,
            is_isolated: true,
            configuration_error: None,
        };
        assert_eq!(
            SingleInstanceScope::event_name_for(&rt),
            r"Local\ProxyEnv2.UI.Activate.40A7A84C50854337C58B9CE863CB685C"
        );
    }
}
#[cfg(test)]
mod drop_signal_tests {
    use super::*;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    #[test]
    fn dropping_non_primary_without_signal_never_wakes_primary() {
        let tag = format!("drop-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
        let rt = AppRuntimeOptions {
            data_dir: std::env::temp_dir().join("ProxyEnv2.IsolatedTests").join(format!("drop-dir-{}", tag)),
            env_sub_key: format!(r"Software\ProxyEnv2.IsolatedTests\{}\Environment", tag),
            is_isolated: true,
            configuration_error: None,
        };
        let primary = SingleInstanceScope::new(&rt);
        assert!(primary.is_primary);
        let (tx, rx) = channel();
        assert!(primary.start_listening(tx));

        // Simulate secondary --startup: created, never signals, dropped.
        let secondary = SingleInstanceScope::new(&rt);
        assert!(!secondary.is_primary);
        drop(secondary);
        std::thread::sleep(Duration::from_millis(300));
        assert!(rx.try_recv().is_err(), "dropping non-primary scope must not SetEvent on shared event");

        // Sanity: explicit signal_existing() DOES reach primary listener.
        let secondary2 = SingleInstanceScope::new(&rt);
        assert!(secondary2.signal_existing());
        drop(secondary2); // secondary drop again must not add extra spurious signals beyond explicit one
        let got = rx.recv_timeout(Duration::from_secs(2));
        assert_eq!(got, Ok(NativeEvent::ActivateExisting));
        drop(primary);
    }
}