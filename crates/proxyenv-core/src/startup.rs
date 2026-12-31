//! Port of `src/ProxyEnv.App/Core/StartupRegistration.cs` (1:1 semantics).
//! Owner: Task T1 (platform/config). Public signatures are FROZEN.

use std::io;
use std::path::{Path, PathBuf};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{RegDeleteValueW, KEY_READ, KEY_WRITE, REG_EXPAND_SZ, REG_SZ};

use crate::platform::{
    is_path_fully_qualified_win, reg_create, reg_open, reg_query_raw, reg_set_string, wide_null,
    win_full_path_string, win32_io_err, AppRuntimeOptions,
};

const PRODUCTION_RUN_SUB_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "ProxyEnv2";
const STARTUP_ARGUMENT: &str = "--startup";

const HOST_FILE_NAMES: [&str; 13] = [
    "dotnet.exe", "testhost.exe", "testhost.x86.exe", "vstest.console.exe",
    "powershell.exe", "pwsh.exe", "cmd.exe", "wscript.exe", "cscript.exe",
    "msbuild.exe", "python.exe", "pythonw.exe", "rundll32.exe",
];

pub struct StartupRegistration {
    #[allow(dead_code)]
    pub(crate) options: AppRuntimeOptions,
    #[allow(dead_code)]
    pub(crate) executable_path: Option<PathBuf>,
    pub(crate) run_sub_key: Option<String>,
    pub(crate) command: Option<String>,
    pub(crate) lock_message: String,
}

fn eq_ci(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b) || a.to_lowercase() == b.to_lowercase()
}

fn starts_with_ci(haystack: &str, prefix: &str) -> bool {
    haystack.get(..prefix.len()).is_some_and(|p| eq_ci(p, prefix))
}

impl StartupRegistration {
    /// `executable_path` = current process exe (`std::env::current_exe()`); in valid isolated mode tests
    /// may pass a synthetic `.exe` path. Construction performs ZERO registry I/O.
    pub fn new(options: &AppRuntimeOptions, executable_path: Option<&Path>) -> Self {
        let mut run_sub_key: Option<String> = None;
        let mut command: Option<String> = None;
        let mut lock_message = String::new();

        if !options.is_isolated && options.configuration_error.is_none() && options.env_sub_key == "Environment" {
            run_sub_key = Some(PRODUCTION_RUN_SUB_KEY.to_string());
        } else if options.is_isolated {
            match Self::resolve_isolated_run_sub_key(options) {
                Some(k) => run_sub_key = Some(k),
                None => lock_message = "隔离参数无效，开机自启写入已锁定。".to_string(),
            }
        } else {
            lock_message = "隔离参数无效，开机自启写入已锁定。".to_string();
        }

        if lock_message.is_empty() {
            let normalized_exe = executable_path
                .and_then(Path::to_str)
                .and_then(normalize_executable_path);
            let valid_exe = match &normalized_exe {
                Some(n) => options.is_isolated || is_current_process_executable(n),
                None => false,
            };
            match normalized_exe.filter(|_| valid_exe) {
                Some(n) => command = Some(format!("\"{n}\" {STARTUP_ARGUMENT}")),
                None => lock_message = "开机自启程序路径无效，未修改开机自启。".to_string(),
            }
        }

        Self {
            options: options.clone(),
            executable_path: executable_path.map(Path::to_path_buf),
            run_sub_key,
            command,
            lock_message,
        }
    }

    /// Read-only: true if `ProxyEnv2` exists as string (even stale path); false if missing/locked.
    pub fn read_enabled(&self) -> Result<bool, String> {
        let Some(sub_key) = &self.run_sub_key else { return Ok(false); };
        let inner = (|| -> io::Result<bool> {
            let Some(key) = reg_open(sub_key, KEY_READ)? else { return Ok(false); };
            match reg_query_raw(key.0, VALUE_NAME)? {
                // C# `value is string` matches REG_SZ and REG_EXPAND_SZ values only.
                Some((dw_type, _)) => Ok(dw_type == REG_SZ.0 || dw_type == REG_EXPAND_SZ.0),
                None => Ok(false),
            }
        })();
        inner.map_err(|_| "读取开机自启状态失败，请稍后重试。".to_string())
    }

    /// Explicit opt-in/out; enable checks 260 UTF-16 code-unit limit; disable deletes ONLY `ProxyEnv2`.
    pub fn set_enabled(&self, enabled: bool) -> Result<(), String> {
        if !self.lock_message.is_empty() {
            return Err(self.lock_message.clone());
        }
        let command = self.command.as_deref().unwrap_or("");
        if enabled && command.encode_utf16().count() > 260 {
            return Err("开机自启命令超过 Windows 的 260 字符限制，未写入。请将程序移动到较短的路径后再开启。".to_string());
        }
        let Some(sub_key) = &self.run_sub_key else {
            return Err("保存开机自启设置失败，请稍后重试。".to_string());
        };

        let inner = (|| -> io::Result<()> {
            if enabled {
                let key = reg_create(sub_key, KEY_READ | KEY_WRITE)?;
                reg_set_string(key.0, VALUE_NAME, command, REG_SZ)
            } else {
                let Some(key) = reg_open(sub_key, KEY_READ | KEY_WRITE)? else { return Ok(()); };
                let wname = wide_null(VALUE_NAME);
                let rc = unsafe { RegDeleteValueW(key.0, PCWSTR(wname.as_ptr())) };
                if rc == ERROR_SUCCESS || rc == ERROR_FILE_NOT_FOUND { Ok(()) } else { Err(win32_io_err(rc)) }
            }
        })();
        inner.map_err(|_| "保存开机自启设置失败，请稍后重试。".to_string())
    }

    fn resolve_isolated_run_sub_key(options: &AppRuntimeOptions) -> Option<String> {
        if !options.is_isolated || options.configuration_error.is_some() {
            return None;
        }
        let key = options.env_sub_key.as_str();
        if key.trim().is_empty()
            || !starts_with_ci(key, AppRuntimeOptions::ISOLATED_KEY_PREFIX)
            || key.contains('/')
            || key.contains(':')
        {
            return None;
        }
        for c in key.chars() {
            if c.is_control() {
                return None;
            }
        }

        let suffix = &key[AppRuntimeOptions::ISOLATED_KEY_PREFIX.len()..];
        let segments: Vec<&str> = suffix.split('\\').collect();
        for s in &segments {
            if s.is_empty() || *s == "." || *s == ".." || s.ends_with('.') || s.ends_with(' ') {
                return None;
            }
        }

        let candidate = format!("{}{}\\Run", AppRuntimeOptions::ISOLATED_KEY_PREFIX, segments[0]);
        if eq_ci(key, &candidate)
            || starts_with_ci(key, &format!("{candidate}\\"))
            || starts_with_ci(&candidate, &format!("{key}\\"))
        {
            return None;
        }
        Some(candidate)
    }
}

fn normalize_executable_path(s: &str) -> Option<String> {
    if s.trim().is_empty() || s.trim() != s {
        return None;
    }
    if !is_path_fully_qualified_win(s) {
        return None;
    }
    let full = win_full_path_string(s).ok()?;
    if full.starts_with(r"\\?\") || full.starts_with(r"\\.\") || full.ends_with('\\') || full.ends_with('/') {
        return None;
    }
    for (i, c) in full.chars().enumerate() {
        if matches!(c, '"' | '*' | '?' | '<' | '>' | '|') || c.is_control() || (c == ':' && i >= 2) {
            return None;
        }
    }

    let file_name = full.rsplit(['\\', '/']).next().unwrap_or("");
    let is_exe = file_name
        .get(file_name.len().saturating_sub(4)..)
        .is_some_and(|ext| ext.eq_ignore_ascii_case(".exe"));
    if file_name.encode_utf16().count() <= 4
        || !is_exe
        || HOST_FILE_NAMES.iter().any(|h| file_name.eq_ignore_ascii_case(h))
    {
        return None;
    }
    Some(full)
}

fn is_current_process_executable(normalized_exe: &str) -> bool {
    let Ok(proc_path) = std::env::current_exe() else { return false; };
    let Some(p) = proc_path.to_str() else { return false; };
    if p.trim().is_empty() {
        return false;
    }
    match win_full_path_string(p) {
        Ok(full_p) => eq_ci(normalized_exe, &full_p),
        Err(_) => false,
    }
}

#[cfg(test)]
mod platform_tests {
    use super::*;
    use crate::platform::AppRuntimeOptions;

    fn isolated_opt(env_sub_key: &str) -> AppRuntimeOptions {
        AppRuntimeOptions {
            data_dir: PathBuf::from(r"C:\Temp\ProxyEnv2.IsolatedTests\PureUnit"),
            env_sub_key: env_sub_key.to_string(),
            is_isolated: true,
            configuration_error: None,
        }
    }

    #[test]
    fn platform_startup_options_and_path_gates_pure() {
        let prod = AppRuntimeOptions::resolve(None, None);
        assert!(!prod.is_isolated && prod.configuration_error.is_none());

        // Production options: inspect lock fields ONLY; never call set_enabled on production options.
        let cur_exe = std::env::current_exe().unwrap();
        let prod_fake = StartupRegistration::new(&prod, Some(Path::new(r"C:\FakeFolder\ProxyEnv2.exe")));
        assert_eq!(prod_fake.lock_message, "开机自启程序路径无效，未修改开机自启。");
        assert_eq!(prod_fake.command, None);
        assert!(prod_fake.run_sub_key.is_some());

        let prod_current = StartupRegistration::new(&prod, Some(&cur_exe));
        assert_eq!(prod_current.lock_message, "", "current exe in production is accepted");
        assert_eq!(
            prod_current.command.as_deref(),
            Some(format!("\"{}\" --startup", cur_exe.to_string_lossy()).as_str())
        );

        // Production host-blacklisted exe even when it matches current process name rules.
        let prod_dotnet = StartupRegistration::new(&prod, Some(Path::new(r"C:\Windows\System32\dotnet.exe")));
        assert_eq!(prod_dotnet.lock_message, "开机自启程序路径无效，未修改开机自启。");

        // C# env_sub_key comparison uses Ordinal (case-sensitive "Environment") in non-isolated branch.
        let lower_env = AppRuntimeOptions {
            data_dir: prod.data_dir.clone(),
            env_sub_key: "environment".to_string(),
            is_isolated: false,
            configuration_error: None,
        };
        let r_low = StartupRegistration::new(&lower_env, Some(&cur_exe));
        assert_eq!(r_low.run_sub_key, None);
        assert_eq!(r_low.lock_message, "隔离参数无效，开机自启写入已锁定。");

        // Invalid isolation options -> runSubKey None -> lock message set.
        let bad_opts = [
            AppRuntimeOptions {
                data_dir: PathBuf::from(r"C:\tmp\x"),
                env_sub_key: "Environment".to_string(),
                is_isolated: true,
                configuration_error: None,
            },
            isolated_opt(r"Software\ProxyEnv2.IsolatedTests\Inst\Run"),
            isolated_opt(r"Software\ProxyEnv2.IsolatedTests\Inst\Run\Sub"),
            isolated_opt(r"Software\ProxyEnv2.IsolatedTests\Inst\.\Environment"),
            isolated_opt(r"Software\ProxyEnv2.IsolatedTests\Inst.\Environment"),
            isolated_opt(r"Software\ProxyEnv2.IsolatedTests\Inst\Bad!Space .\Env"),
            AppRuntimeOptions {
                data_dir: PathBuf::from(r"C:\tmp\x"),
                env_sub_key: r"Software\ProxyEnv2.IsolatedTests\Inst\Environment".to_string(),
                is_isolated: true,
                configuration_error: Some("forced error".to_string()),
            },
            AppRuntimeOptions {
                data_dir: PathBuf::from(r"C:\tmp\x"),
                env_sub_key: r"Software\ProxyEnv2.IsolatedTests\Inst\Environment".to_string(),
                is_isolated: true,
                configuration_error: None,
            }, // overlaps? candidate = ...\Inst\Run, key = ...\Inst\Environment -> allowed
        ];
        for opt in &bad_opts[..7] {
            let r = StartupRegistration::new(opt, Some(Path::new(r"C:\Fake\ProxyEnv2.exe")));
            assert_eq!(r.run_sub_key, None, "key {:?} must lock run_sub_key", opt.env_sub_key);
            assert_eq!(r.lock_message, "隔离参数无效，开机自启写入已锁定。");
        }
        // 8th option above is valid (Run sibling of Environment).
        let r8 = StartupRegistration::new(&bad_opts[7], Some(Path::new(r"C:\Fake\ProxyEnv2.exe")));
        assert_eq!(r8.lock_message, "");
        assert_eq!(
            r8.run_sub_key.as_deref(),
            Some(r"Software\ProxyEnv2.IsolatedTests\Inst\Run")
        );

        // Nested env key derives sibling Run under first segment.
        let nested = isolated_opt(r"Software\ProxyEnv2.IsolatedTests\NestedInst\Env\CustomData");
        let r = StartupRegistration::new(&nested, Some(Path::new(r"C:\Fake\ProxyEnv2.exe")));
        assert_eq!(
            r.run_sub_key.as_deref(),
            Some(r"Software\ProxyEnv2.IsolatedTests\NestedInst\Run")
        );
        assert_eq!(r.lock_message, "");

        // Bad exe paths in isolated mode: lock_message path error.
        let good_iso = isolated_opt(r"Software\ProxyEnv2.IsolatedTests\PathCasePure\Environment");
        let bad_paths: Vec<String> = vec![
            r"C:\FakeFolder\".to_string(),
            r"C:\FakeFolder\script.bat".to_string(),
            r"C:\FakeFolder\proxy.dll".to_string(),
            ".exe".to_string(),
            r#"C:\evil.exe" --startup & calc.exe"#.to_string(),
            r#"C:\evil"quoted.exe"#.to_string(),
            "C:\\evil\n\r.exe".to_string(),
            r"C:\wild*card.exe".to_string(),
            r"C:\powershell.exe".to_string(),
            r"C:\dotnet.exe".to_string(),
            r"C:\pwsh.exe".to_string(),
            r"C:\testhost.x86.exe".to_string(),
            r"C:\msbuild.exe".to_string(),
            r"C:\rundll32.exe".to_string(),
            r"\\?\C:\Fake\ProxyEnv2.exe".to_string(),
            r"\\.\C:\Fake\ProxyEnv2.exe".to_string(),
            r"C:\a:b\ProxyEnv2.exe".to_string(),
            r"C:rel.exe".to_string(),
            r"\rooted-not-fully.exe".to_string(),
            "  C:\\Pad.exe  ".to_string(),
            "C:\\Tab\t.exe".to_string(),
            "C:\\Del\u{007f}.exe".to_string(),
        ];
        for bad in &bad_paths {
            let r = StartupRegistration::new(&good_iso, Some(Path::new(bad)));
            assert_eq!(r.lock_message, "开机自启程序路径无效，未修改开机自启。", "bad path should lock: {bad:?}");
        }
        assert_eq!(StartupRegistration::new(&good_iso, None).lock_message, "开机自启程序路径无效，未修改开机自启。");

        // Good synthetic paths in isolated mode accepted (including spaces, &, %, CJK).
        let good = r"C:\Users\test\AppData\Local\Temp\Fake ZIP\Old & 100% Folder\ProxyEnv2 Portable 测试.exe";
        let rg = StartupRegistration::new(&good_iso, Some(Path::new(good)));
        assert_eq!(rg.lock_message, "");
        assert_eq!(rg.command.as_deref(), Some(format!("\"{good}\" --startup").as_str()));
    }

    #[test]
    fn platform_startup_utf16_limit_pure() {
        let iso = isolated_opt(r"Software\ProxyEnv2.IsolatedTests\LimitPure\Environment");
        // Exact 260 UTF-16 units incl. surrogate pair emoji (2 units each).
        let emoji_count = 5; // 10 UTF-16 units, 5 scalar chars
        let base = r"C:\Temp\Lim-";
        let fixed_units = base.encode_utf16().count() + emoji_count * 2 + ".exe".encode_utf16().count() + 12;
        let filler = 260 - fixed_units;
        let exe260 = format!("{}{}{}.exe", base, "a".repeat(filler), "😀".repeat(emoji_count));
        let r260 = StartupRegistration::new(&iso, Some(Path::new(&exe260)));
        assert_eq!(r260.lock_message, "");
        let cmd260 = r260.command.as_deref().unwrap();
        assert_eq!(cmd260.encode_utf16().count(), 260);
        assert_eq!(cmd260.chars().count(), 255);

        let exe261 = format!("{base}{}{}.exe", "a".repeat(261 - fixed_units), "😀".repeat(emoji_count));
        let r261 = StartupRegistration::new(&iso, Some(Path::new(&exe261)));
        assert_eq!(r261.command.as_ref().unwrap().encode_utf16().count(), 261);
        assert_eq!(r261.lock_message, "", "length limit applies at SetEnabled, not ctor");
    }
}
