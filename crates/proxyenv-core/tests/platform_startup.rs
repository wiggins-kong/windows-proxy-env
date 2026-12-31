//! Port of tests/ProxyEnv.Startup.Check.cs scenarios against isolated HKCU Run subkeys.

#[path = "platform_test_util.rs"]
mod util;

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};

use proxyenv_core::{AppRuntimeOptions, StartupRegistration};
use util::{
    create_hkcu, delete_raw_value, open_hkcu, query_raw_value, set_raw_value, set_reg_string_raw,
    snapshot_key, value_names, IsolatedInstance, RealEnvGuard,
};

const VALUE_NAME: &str = "ProxyEnv2";
const LEAK_SENTINEL: &str = "SecretSentinel98765";

fn raw_string_value(sub_key: &str, name: &str) -> Option<String> {
    let k = open_hkcu(sub_key, false)?;
    let (ty, bytes) = query_raw_value(k.0, name)?;
    if ty != 1 && ty != 2 {
        return None;
    }
    let n = bytes.len() / 2;
    let mut units: Vec<u16> = (0..n).map(|i| u16::from_le_bytes([bytes[2 * i], bytes[2 * i + 1]])).collect();
    if units.last() == Some(&0) {
        units.pop();
    }
    Some(String::from_utf16_lossy(&units))
}

fn raw_kind(sub_key: &str, name: &str) -> Option<u32> {
    let k = open_hkcu(sub_key, false)?;
    query_raw_value(k.0, name).map(|(ty, _)| ty)
}

fn expect_clean_refusal(result: Result<(), String>, forbidden_token: &str, required_text: Option<&str>) -> String {
    let msg = result.expect_err("expected refusal");
    assert!(!msg.trim().is_empty(), "non-empty friendly message");
    if let Some(req) = required_text {
        assert!(msg.contains(req), "message must include {req}: {msg}");
    }
    assert!(!msg.contains(forbidden_token), "message must not contain forbidden token");
    assert!(!msg.contains("ProxyEnv2.IsolatedTests"), "no raw registry path in message: {msg}");
    assert!(!msg.to_lowercase().contains("hkey_"), "no HKEY_ in message");
    assert!(!msg.contains("System."), "no exception type in message: {msg}");
    msg
}

fn make_exe_for_command_units(units: usize, marker: &str, file_name: &str, with_emoji: bool) -> String {
    let mut root = std::env::temp_dir().to_string_lossy().replace('/', "\\");
    if !root.ends_with('\\') {
        root.push('\\');
    }
    // Matches C# MakeExeForCommandLength: root + marker + "-" + filler (+ emoji) + "\\" + fileName.
    // command = `"` + exe + `"` + ` ` + `--startup` = 12 extra UTF-16 units.
    let overhead = 12;
    let emoji_units = if with_emoji { 2 } else { 0 };
    let base_fixed = root.encode_utf16().count()
        + marker.encode_utf16().count()
        + 1 // '-'
        + emoji_units
        + 1 // '\' before file name
        + file_name.encode_utf16().count()
        + overhead;
    let filler_count = units.checked_sub(base_fixed).expect("units large enough");
    let emoji = if with_emoji { "😀" } else { "" };
    let exe = format!("{root}{marker}-{}{emoji}\\{file_name}", "a".repeat(filler_count));
    assert_eq!(format!("\"{exe}\" --startup").encode_utf16().count(), units, "exact command UTF-16 length");
    assert!(exe.ends_with(file_name));
    exe
}

#[test]
fn platform_startup_check_cs_full_port() {
    let inst = IsolatedInstance::new("StartupChk");
    let options = inst.options.clone();
    let env_sub_key = inst.env_sub_key.clone();
    let run_sub_key = inst.run_sub_key.clone();
    let root_sub_key = inst.root_sub_key.clone();

    let fake_exe_a = PathBuf::from(std::env::temp_dir()).join(format!("Fake ZIP {LEAK_SENTINEL} {}", inst.id))
        .join("Old & 100% Folder").join("ProxyEnv2 Portable 测试.exe");
    let fake_exe_b = PathBuf::from(std::env::temp_dir()).join(format!("Relocated ZIP {}", inst.id))
        .join("New Folder (Moved)").join("ProxyEnv2 Moved.exe");
    let expected_cmd_a = format!("\"{}\" --startup", fake_exe_a.display());
    let expected_cmd_b = format!("\"{}\" --startup", fake_exe_b.display());

    // Seed sentinel values in isolated Environment data key.
    {
        let k = create_hkcu(&env_sub_key);
        set_reg_string_raw(k.0, "PATH", r"C:\SentinelEnvPath", false);
        set_reg_string_raw(k.0, "HTTP_PROXY", "http://127.0.0.1:9", false);
    }
    let env_key_before = snapshot_key(&env_sub_key);
    let real_guard = RealEnvGuard::new();

    // 1. Constructor and default-off read are zero-write.
    {
        let reg = StartupRegistration::new(&options, Some(&fake_exe_a));
        assert!(!reg.read_enabled().unwrap(), "default off");
        assert!(open_hkcu(&run_sub_key, false).is_none(), "neither ctor nor read creates isolated Run key");
        assert!(snapshot_key(&env_sub_key) == env_key_before, "env data values untouched");
        reg.set_enabled(false).unwrap();
        assert!(open_hkcu(&run_sub_key, false).is_none(), "SetEnabled(false) on missing key does not create key");
    }

    // 2. Enable writes exact quoted REG_SZ and keeps legacy/other names (inside isolated Run key).
    {
        let k = create_hkcu(&run_sub_key);
        set_reg_string_raw(k.0, "ProxyEnv", r#""C:\Legacy\ProxyEnv.exe" --legacy"#, false);
        set_reg_string_raw(k.0, "OtherApp", "other-value", false);
        set_reg_string_raw(k.0, "", "default-value-sentinel", false);
        drop(k);

        let reg = StartupRegistration::new(&options, Some(&fake_exe_a));
        reg.set_enabled(true).unwrap();
        assert!(reg.read_enabled().unwrap(), "ReadEnabled true after enable");
        assert_eq!(raw_string_value(&run_sub_key, VALUE_NAME).as_deref(), Some(expected_cmd_a.as_str()),
            "exact quoted exe + --startup, unexpanded literal (spaces, &, %, CJK)");
        assert_eq!(raw_kind(&run_sub_key, VALUE_NAME), Some(1), "value kind REG_SZ");
        let k = open_hkcu(&run_sub_key, false).unwrap();
        let names = value_names(k.0);
        assert_eq!(names.iter().filter(|n| n.eq_ignore_ascii_case(VALUE_NAME)).count(), 1);
        drop(k);
        assert_eq!(raw_string_value(&run_sub_key, "ProxyEnv").as_deref(), Some(r#""C:\Legacy\ProxyEnv.exe" --legacy"#));
        assert_eq!(raw_string_value(&run_sub_key, "OtherApp").as_deref(), Some("other-value"));
        assert_eq!(raw_string_value(&run_sub_key, "").as_deref(), Some("default-value-sentinel"));
        assert!(snapshot_key(&env_sub_key) == env_key_before, "Environment key still untouched");
        assert!(open_hkcu(&format!("{env_sub_key}\\Run"), false).is_none(), "no Run subkey nested under Environment data key");
    }

    // 3. ReadEnabled is read-only, never auto-heals stale path or rewrites non-strings.
    {
        let stale = r#""C:\Old Moved Place\ProxyEnv2.exe" --startup"#;
        {
            let w = open_hkcu(&run_sub_key, true).unwrap();
            set_reg_string_raw(w.0, VALUE_NAME, stale, false);
        }
        let reg = StartupRegistration::new(&options, Some(&fake_exe_b));
        assert!(reg.read_enabled().unwrap());
        assert!(reg.read_enabled().unwrap());
        assert_eq!(raw_string_value(&run_sub_key, VALUE_NAME).as_deref(), Some(stale), "stale command not rewritten");

        {
            let w = open_hkcu(&run_sub_key, true).unwrap();
            set_raw_value(w.0, VALUE_NAME, 4, &123u32.to_le_bytes());
        }
        assert!(!reg.read_enabled().unwrap(), "REG_DWORD ProxyEnv2 does not read as enabled");
        assert_eq!(raw_kind(&run_sub_key, VALUE_NAME), Some(4), "non-string untouched");
        let w = open_hkcu(&run_sub_key, true).unwrap();
        assert_eq!(query_raw_value(w.0, VALUE_NAME).unwrap().1, 123u32.to_le_bytes());

        // REG_EXPAND_SZ is also a string (`value is string` in C#).
        set_reg_string_raw(w.0, VALUE_NAME, r"%TEMP%\ProxyEnv2.exe --startup", true);
        drop(w);
        assert!(reg.read_enabled().unwrap(), "REG_EXPAND_SZ value is a string in .NET GetValue");
        reg.set_enabled(true).unwrap();
    }

    // 4. Moved ZIP path is rewritten only on explicit enable.
    {
        StartupRegistration::new(&options, Some(&fake_exe_a)).set_enabled(true).unwrap();
        let moved = StartupRegistration::new(&options, Some(&fake_exe_b));
        assert!(moved.read_enabled().unwrap());
        assert_eq!(raw_string_value(&run_sub_key, VALUE_NAME).as_deref(), Some(expected_cmd_a.as_str()));
        moved.set_enabled(true).unwrap();
        assert_eq!(raw_string_value(&run_sub_key, VALUE_NAME).as_deref(), Some(expected_cmd_b.as_str()));
        assert!(moved.read_enabled().unwrap());
    }

    // 5. Disable deletes only ProxyEnv2, never legacy/other/default values or Run key.
    {
        let reg = StartupRegistration::new(&options, Some(&fake_exe_b));
        reg.set_enabled(false).unwrap();
        assert!(!reg.read_enabled().unwrap());
        assert!(open_hkcu(&run_sub_key, false).is_some(), "Run key itself preserved");
        assert_eq!(raw_kind(&run_sub_key, VALUE_NAME), None);
        let names = value_names(open_hkcu(&run_sub_key, false).unwrap().0);
        assert!(!names.iter().any(|n| n.eq_ignore_ascii_case(VALUE_NAME)));
        assert_eq!(raw_string_value(&run_sub_key, "ProxyEnv").as_deref(), Some(r#""C:\Legacy\ProxyEnv.exe" --legacy"#));
        assert_eq!(raw_string_value(&run_sub_key, "OtherApp").as_deref(), Some("other-value"));
        assert_eq!(raw_string_value(&run_sub_key, "").as_deref(), Some("default-value-sentinel"));
        reg.set_enabled(false).unwrap();
        assert!(!reg.read_enabled().unwrap(), "repeated disable idempotent");
    }

    // 6. Different isolated instances and nested Environment subkeys stay separate.
    {
        let first = StartupRegistration::new(&options, Some(&fake_exe_a));
        first.set_enabled(true).unwrap();

        let other_inst = IsolatedInstance::new("StartupOther");
        let other = StartupRegistration::new(&other_inst.options, Some(&fake_exe_a));
        assert!(!other.read_enabled().unwrap(), "other instance unaffected");
        assert!(open_hkcu(&other_inst.run_sub_key, false).is_none());

        // Nested env key under the SAME instance root: Run is sibling of instance root segment.
        let nested_env = format!(r"{root_sub_key}\Env\CustomData");
        let nested_opt = AppRuntimeOptions::resolve(Some(&inst.data_dir.to_string_lossy()), Some(&nested_env));
        assert_eq!(nested_opt.configuration_error, None);
        let nested = StartupRegistration::new(&nested_opt, Some(&fake_exe_a));
        nested.set_enabled(true).unwrap();
        assert_eq!(raw_string_value(&inst.run_sub_key, VALUE_NAME).as_deref(), Some(expected_cmd_a.as_str()),
            "derived under instance root sibling Run");
        assert!(open_hkcu(&nested_env, false).is_none(), "nested EnvSubKey itself never created by startup registration");

        // Cleanup nested baseline in inst run (other_inst cleans itself via Drop).
        let k = open_hkcu(&inst.run_sub_key, true).unwrap();
        delete_raw_value(k.0, VALUE_NAME);
    }

    // 7. Invalid isolation options (isolated=true or configuration_error set) lock all writes with zero registry I/O.
    {
        let bad_options = [
            AppRuntimeOptions::resolve(Some(&inst.data_dir.to_string_lossy()), None),
            AppRuntimeOptions::resolve(None, Some(&env_sub_key)),
            AppRuntimeOptions::resolve(Some(&inst.data_dir.to_string_lossy()), Some("Environment")),
            AppRuntimeOptions::resolve(Some(&inst.data_dir.to_string_lossy()), Some(r"Software\Other\Nope")),
            AppRuntimeOptions {
                data_dir: inst.data_dir.clone(),
                env_sub_key: "Environment".to_string(),
                is_isolated: true,
                configuration_error: None,
            },
            AppRuntimeOptions {
                data_dir: inst.data_dir.clone(),
                env_sub_key: env_sub_key.clone(),
                is_isolated: false,
                configuration_error: Some("forced error".to_string()),
            },
            AppRuntimeOptions {
                data_dir: inst.data_dir.clone(),
                env_sub_key: format!("{root_sub_key}\\Run"),
                is_isolated: true,
                configuration_error: None,
            },
        ];
        let run_before = snapshot_key(&run_sub_key);
        for bad in &bad_options {
            for exe in [Some(fake_exe_a.as_path()), std::env::current_exe().ok().as_deref()] {
                let reg = StartupRegistration::new(bad, exe);
                assert_eq!(reg.read_enabled(), Ok(false), "invalid options read false without touching registry");
                expect_clean_refusal(reg.set_enabled(true), LEAK_SENTINEL, None);
                expect_clean_refusal(reg.set_enabled(false), LEAK_SENTINEL, None);
            }
        }
        assert!(snapshot_key(&run_sub_key) == run_before, "invalid options left isolated Run key untouched");
        assert!(open_hkcu(r"Software\ProxyEnv2.IsolatedTests\InvalidConfig\Environment", false).is_none(),
            "InvalidConfig registry key never created");
    }

    // 8. Bad/quote-injection/relative/host exe paths refused without writes (isolated options).
    {
        let host_dir = PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string())).join("System32");
        let bad_paths: Vec<Option<String>> = vec![
            None, Some(String::new()), Some("   ".into()), Some("ProxyEnv2.exe".into()),
            Some(r"C:relative.exe".into()), Some(r"relative\fake.exe".into()),
            Some(r"C:\FakeFolder\".into()), Some(r"C:\FakeFolder\script.bat".into()),
            Some(r"C:\FakeFolder\proxy.dll".into()), Some(".exe".into()),
            Some(format!(r#"C:\{LEAK_SENTINEL}\evil.exe" --startup & calc.exe"#)),
            Some(format!(r#"C:\{LEAK_SENTINEL}\evil"quoted.exe"#)),
            Some(format!("C:\\{LEAK_SENTINEL}\\newline\r\n.exe")),
            Some(format!(r"C:\{LEAK_SENTINEL}\wild*card.exe")),
            Some(host_dir.join("dotnet.exe").to_string_lossy().into_owned()),
            Some(host_dir.join("testhost.exe").to_string_lossy().into_owned()),
            Some(host_dir.join("vstest.console.exe").to_string_lossy().into_owned()),
            Some(host_dir.join("powershell.exe").to_string_lossy().into_owned()),
            Some(host_dir.join("pwsh.exe").to_string_lossy().into_owned()),
            Some(host_dir.join("cmd.exe").to_string_lossy().into_owned()),
        ];
        let isolated_run_before = snapshot_key(&run_sub_key);
        for bad in &bad_paths {
            let reg = StartupRegistration::new(&options, bad.as_deref().map(Path::new));
            let _ = reg.read_enabled().unwrap(); // read-only even when exe path invalid (reads isolated Run only)
            for res in [reg.set_enabled(true), reg.set_enabled(false)] {
                expect_clean_refusal(res, LEAK_SENTINEL, Some("程序路径无效"));
            }
            assert!(snapshot_key(&run_sub_key) == isolated_run_before, "refused write left Run key unchanged");
        }
        // Production non-current/host lock behavior is verified by unit tests via private fields without
        // ever calling set_enabled on production options. Assert real HKCU untouched here.
        real_guard.assert_unchanged("after isolated bad path refusals");
    }

    // 9. Windows 260-char Run limit: 260 ok, 261 enable zero-write, disable still cleans (UTF-16 units, emoji!).
    {
        let exe260 = make_exe_for_command_units(260, "Limit260", "ProxyEnv2.exe", false);
        let exe261 = make_exe_for_command_units(261, &format!("Limit261{LEAK_SENTINEL}"), "ProxyEnv2.exe", false);
        let emoji260 = make_exe_for_command_units(260, "EmojiLim", "测试Emoji.exe", true);
        let emoji261 = make_exe_for_command_units(261, "EmojiLimOver", "测试Emoji.exe", true);

        assert!(!Path::new(&exe260).exists() && !Path::new(&emoji260).exists());

        // Clean baseline: ProxyEnv2 removed, all other values preserved.
        StartupRegistration::new(&options, Some(&fake_exe_a)).set_enabled(false).unwrap();
        let run_non_proxy_before = snapshot_key(&run_sub_key);

        let at_limit = StartupRegistration::new(&options, Some(Path::new(&exe260)));
        assert!(!at_limit.read_enabled().unwrap());
        at_limit.set_enabled(true).unwrap();
        assert!(at_limit.read_enabled().unwrap());
        assert_eq!(raw_string_value(&run_sub_key, VALUE_NAME), Some(format!("\"{exe260}\" --startup")));
        assert_eq!(raw_kind(&run_sub_key, VALUE_NAME), Some(1));

        // Emoji 260 boundary also works (UTF-16 code units, NOT scalar chars or UTF-8 bytes).
        let at_emoji_limit = StartupRegistration::new(&options, Some(Path::new(&emoji260)));
        at_emoji_limit.set_enabled(true).unwrap();
        assert!(at_emoji_limit.read_enabled().unwrap());
        assert_eq!(format!("\"{emoji260}\" --startup").encode_utf16().count(), 260);
        assert!(format!("\"{emoji260}\" --startup").chars().count() < 260);

        let over_limit = StartupRegistration::new(&options, Some(Path::new(&exe261)));
        assert!(over_limit.read_enabled().unwrap(), "read still allowed while stored entry is valid 260");
        let before_over = snapshot_key(&run_sub_key);
        expect_clean_refusal(
            over_limit.set_enabled(true),
            LEAK_SENTINEL,
            Some("开机自启命令超过 Windows 的 260 字符限制，未写入。请将程序移动到较短的路径后再开启。"),
        );
        assert!(snapshot_key(&run_sub_key) == before_over, "over-limit enable left existing entry untouched");

        let over_emoji = StartupRegistration::new(&options, Some(Path::new(&emoji261)));
        expect_clean_refusal(over_emoji.set_enabled(true), LEAK_SENTINEL, Some("260"));
        over_emoji.set_enabled(false).unwrap();
        assert!(!over_emoji.read_enabled().unwrap());
        assert!(snapshot_key(&run_sub_key) == run_non_proxy_before);

        // Simulate pre-existing >260 entry from older build.
        let cmd261 = format!("\"{exe261}\" --startup");
        {
            let w = open_hkcu(&run_sub_key, true).unwrap();
            set_reg_string_raw(w.0, VALUE_NAME, &cmd261, false);
        }
        assert!(over_limit.read_enabled().unwrap(), "pre-existing over-length entry reads enabled");
        expect_clean_refusal(over_limit.set_enabled(true), LEAK_SENTINEL, Some("260"));
        assert_eq!(raw_string_value(&run_sub_key, VALUE_NAME), Some(cmd261), "refused enable did not touch existing entry");
        over_limit.set_enabled(false).unwrap();
        assert!(snapshot_key(&run_sub_key) == run_non_proxy_before);

        // Length relaxation on disable never relaxes host blacklist.
        let long_host = make_exe_for_command_units(270, &format!("Host{LEAK_SENTINEL}"), "dotnet.exe", false);
        let long_host_reg = StartupRegistration::new(&options, Some(Path::new(&long_host)));
        expect_clean_refusal(long_host_reg.set_enabled(true), LEAK_SENTINEL, Some("程序路径无效"));
        expect_clean_refusal(long_host_reg.set_enabled(false), LEAK_SENTINEL, Some("程序路径无效"));
        assert!(snapshot_key(&run_sub_key) == run_non_proxy_before, "long invalid host attempts caused zero writes");
    }

    assert!(snapshot_key(&env_sub_key) == env_key_before, "isolated Environment values never modified by StartupRegistration");
    real_guard.assert_unchanged("before cleanup");
    inst.assert_real_unchanged();
}

#[test]
fn platform_startup_cleanup_and_panic_raii() {
    let real_guard = RealEnvGuard::new();

    // Explicit cleanup via consuming method.
    let root1;
    let dir1;
    {
        let inst = IsolatedInstance::new("StartupCleanExplicit");
        StartupRegistration::new(&inst.options, Some(Path::new(r"C:\Temp\Fake\ProxyEnv2.exe")))
            .set_enabled(true)
            .unwrap();
        assert!(open_hkcu(&inst.root_sub_key, false).is_some());
        root1 = inst.root_sub_key.clone();
        dir1 = inst.data_dir.clone();
        inst.cleanup_now();
    }
    assert!(open_hkcu(&root1, false).is_none(), "explicit cleanup removed only own subtree");
    assert!(!dir1.exists(), "explicit cleanup removed own data dir");

    // Panic RAII cleanup: Drop deletes only own subtree and never touches shared parent or real HKCU.
    let paths = std::cell::RefCell::new((String::new(), PathBuf::new()));
    let r = catch_unwind(AssertUnwindSafe(|| {
        let inst = IsolatedInstance::new("StartupCleanPanic");
        *paths.borrow_mut() = (inst.root_sub_key.clone(), inst.data_dir.clone());
        StartupRegistration::new(&inst.options, Some(Path::new(r"C:\Temp\Fake\ProxyEnv2.exe")))
            .set_enabled(true)
            .unwrap();
        assert!(open_hkcu(&inst.root_sub_key, false).is_some());
        panic!("intentional test panic to exercise RAII cleanup");
    }));
    assert!(r.is_err());
    let (root2_val, dir2_val) = paths.into_inner();
    assert!(open_hkcu(&root2_val, false).is_none(), "Drop during unwind removed own isolated subtree");
    assert!(!dir2_val.exists(), "Drop during unwind removed own isolated temp dir");

    real_guard.assert_unchanged("final real HKCU check after all startup tests");
}
