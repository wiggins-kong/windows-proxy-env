//! Integration tests for DPAPI, RegistryEnvironmentStore, PhysicalFileStore, AppRuntimeOptions.

#[path = "platform_test_util.rs"]
mod util;

use std::path::{Path, PathBuf};
use std::process::Command;

use proxyenv_core::{
    AppRuntimeOptions, DpapiProtector, EnvValueKind, EnvironmentStore, FileSafety, FileStore,
    LockedEnvironmentStore, LockedFileStore, Protector, PhysicalFileStore, RegistryEnvironmentStore,
    WindowsEnvironmentBroadcaster, EnvironmentBroadcaster,
};
use util::{
    create_hkcu, make_junction, open_hkcu, query_raw_value, remove_junction, set_raw_value,
    set_reg_string_raw, value_names, IsolatedInstance,
};


#[test]
fn platform_upper_invariant_public_path_full_sha256() {
    use proxyenv_core::platform::upper_invariant;
    use sha2::{Digest, Sha256};

    // Public path used by T2 engine and T4 single instance: proxyenv_core::platform::upper_invariant.
    assert_eq!(upper_invariant("ßıſﬀςσ中é"), "ßıSﬀΣΣ中É");

    // Concatenate every Unicode scalar value in ascending order (char::from_u32 skips surrogates D800..=DFFF),
    // matching the exact C# generator loop over 0..=0x10FFFF skipping 0xD800..=0xDFFF.
    let mut all = String::with_capacity(4_400_000);
    for cp in 0u32..=0x10FFFF {
        if let Some(ch) = char::from_u32(cp) {
            all.push(ch);
        }
    }
    assert_eq!(all.chars().count(), 1_112_064);
    assert_eq!(all.len(), 4_382_592); // input UTF-8 byte length from C# ground-truth run

    let uppered = upper_invariant(&all);
    let digest = Sha256::digest(uppered.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02X}")).collect();
    assert_eq!(
        hex,
        "C753AAD02CEDE98350D250DB65FD0FC3C0C13B51815A2CCB4580C7FB37EADB90",
        "full Unicode ToUpperInvariant concatenation SHA-256 must equal .NET 10 output"
    );
}

#[test]
fn platform_dpapi_public_api() {
    let dp = DpapiProtector::new();
    assert_eq!(dp.unprotect(&dp.protect("").unwrap()).unwrap(), "");
    assert_eq!(dp.unprotect(&dp.protect("hello 中文").unwrap()).unwrap(), "hello 中文");
    assert!(dp.unprotect("%%%not-base64").is_err());
    assert!(dp.unprotect("QUJD").is_err()); // valid base64, not DPAPI
    let big_plain = "凭据🔑xyz".repeat(15000);
    assert_eq!(dp.unprotect(&dp.protect(&big_plain).unwrap()).unwrap(), big_plain);
}

#[test]
fn platform_default_data_dir_and_prod_options() {
    let d = AppRuntimeOptions::default_data_dir();
    assert_eq!(d.file_name().and_then(|s| s.to_str()), Some("ProxyEnv2"));
    let la = std::env::var("LOCALAPPDATA").unwrap();
    assert!(!d.starts_with(PathBuf::from(la).parent().unwrap().join("Roaming")));
    let prod = AppRuntimeOptions::resolve(None, None);
    assert_eq!(prod.data_dir, d);
    assert!(!prod.is_isolated);
    assert_eq!(prod.env_sub_key, "Environment");
    assert_eq!(prod.configuration_error, None);

    let ws = AppRuntimeOptions::resolve(Some("  \t\n"), Some("\u{00a0}  "));
    assert_eq!(ws, prod, "whitespace (incl NBSP) pair treated as unset like IsNullOrWhiteSpace");
}

#[test]
fn platform_runtime_options_resolve_branches() {
    let la = std::env::var("LOCALAPPDATA").unwrap();
    let ra = std::env::var("APPDATA").unwrap();
    let up = std::env::var("USERPROFILE").unwrap();
    let tp = std::env::temp_dir();
    let iso_root = tp.join(AppRuntimeOptions::ISOLATED_ROOT_FOLDER_NAME);
    let prod_dir = PathBuf::from(&la).join("ProxyEnv2");

    let one_side_msg = "隔离验证参数必须成对设置：PROXYENV2_DATA_DIR 与 PROXYENV2_ENV_KEY 必须同时设置或同时不设置。已锁定一切写入，未访问真实环境变量或文件。";
    let ded = iso_root.join("Run1");
    let good_key = r"Software\ProxyEnv2.IsolatedTests\CaseA\Environment";

    for (dir, key) in [
        (Some(ded.to_string_lossy().as_ref()), None),
        (None, Some(good_key)),
        (Some("   "), Some(good_key)),
        (Some(ded.to_string_lossy().as_ref()), Some("")),
    ] {
        let o = AppRuntimeOptions::resolve(dir, key);
        assert_eq!(o.configuration_error.as_deref(), Some(one_side_msg));
        assert!(o.is_isolated);
        assert_ne!(o.env_sub_key, "Environment");
        assert_ne!(o.data_dir, prod_dir);
        assert!(o.data_dir.ends_with("ProxyEnv2-InvalidIsolationConfig-DoNotUse"));
        assert_eq!(o.env_sub_key, r"Software\ProxyEnv2.IsolatedTests\InvalidConfig\Environment");
        // Ensure locked fallback data_dir was NOT created on disk by resolve.
        assert!(!o.data_dir.exists(), "resolve must never create InvalidIsolationConfig directory");
    }

    let key_msg = format!(
        "隔离验证注册表键必须位于专用命名空间 {} 下的具体子键，不能指向真实 Environment 或其他键。已锁定写入。",
        AppRuntimeOptions::ISOLATED_KEY_PREFIX
    );
    for bad_key in [
        "Environment", "environment", r"Environment\sub",
        r"Software\ProxyEnv2.IsolatedTests", r"Software\ProxyEnv2.IsolatedTests\",
        r"Software\ProxyEnv2.IsolatedTests\..\Other\Environment",
        r"Software\ProxyEnv2.IsolatedTests\A\\B",
        r"Software\ProxyEnv2.IsolatedTests\.\\Environment",
        r"Software\ProxyEnv2.IsolatedTests\A\..\B",
        r"Software\Other\Foo", "Software/ProxyEnv2.IsolatedTests/A",
        "Software:ProxyEnv2.IsolatedTests/A", r"Software\ProxyEnv2.IsolatedTests\A:B",
    ] {
        let o = AppRuntimeOptions::resolve(Some(&ded.to_string_lossy()), Some(bad_key));
        assert_eq!(o.configuration_error.as_deref(), Some(key_msg.as_str()), "bad key {bad_key}");
        assert!(o.is_isolated);
        assert_ne!(o.data_dir, prod_dir);
    }

    let short_msg = "隔离验证数据目录必须是无短名(~)的规范绝对路径。已锁定写入。";
    let seg_msg = "隔离验证数据目录含有 ..、点/空格结尾、空段或流名等不安全路径段。已锁定写入。";
    let iso_root_str = iso_root.to_string_lossy().to_string();

    // Exact no-shortname / not-absolute / slash branch.
    for bad in [
        r"relative\testdir".to_string(),
        format!(r"{iso_root_str}\RUN1~1"),
        format!("{iso_root_str}/Leaf"),
        format!(r"C:\foo~bar"),
        String::new(),
    ] {
        if bad.is_empty() {
            continue; // empty is handled as unset (paired with non-empty -> one-sided)
        }
        let o = AppRuntimeOptions::resolve(Some(&bad), Some(good_key));
        assert_eq!(o.configuration_error.as_deref(), Some(short_msg), "short_msg for {bad}");
    }

    // Exact unsafe segment branch (note: C# trims outer whitespace of dirEnv first, so trailing space
    // rejection is tested on an inner segment, while trailing '.' is not trimmed by Trim()).
    for bad in [
        format!(r"{iso_root_str}\Run1."),
        format!(r"{iso_root_str}\Run1 \Sub"),
        format!(r"{iso_root_str}\Run1:ads"),
        format!(r"{iso_root_str}\Run1\.."),
        format!(r"{iso_root_str}\.\Run1"),
        format!(r"{iso_root_str}\Sub\\Run1"),
        format!(r"{iso_root_str}\\Sub"),
        r"\\server\share\dir".to_string(),
    ] {
        let o = AppRuntimeOptions::resolve(Some(&bad), Some(good_key));
        assert_eq!(o.configuration_error.as_deref(), Some(seg_msg), "seg_msg for {bad}");
    }

    // Parent not isoRoot -> single-level message with exact iso_root text.
    let parent_msg = format!(
        "隔离验证数据目录必须是专用隔离根 {iso_root_str} 下的单级子目录（不能使用其他任意目录）。已锁定写入。"
    );
    let deep_under = iso_root.join("Run1").join("TooDeep");
    let arbit_outside = tp.join("ArbitraryElsewhereDir-T1-NeverCreated");
    for bad in [
        prod_dir.to_string_lossy().to_string(),
        prod_dir.to_string_lossy().to_uppercase(),
        format!("{prod_dir_str}\\", prod_dir_str = prod_dir.display()),
        PathBuf::from(&ra).join("ProxyEnv").to_string_lossy().to_string(),
        PathBuf::from(&ra).join("com.proxyenv.portable").to_string_lossy().to_string(),
        PathBuf::from(&la).join("com.proxyenv.portable").to_string_lossy().to_string(),
        la.clone(),
        ra.clone(),
        up.clone(),
        tp.to_string_lossy().to_string(),
        iso_root_str.clone(),
        deep_under.to_string_lossy().to_string(),
        arbit_outside.to_string_lossy().to_string(),
    ] {
        let o = AppRuntimeOptions::resolve(Some(&bad), Some(good_key));
        assert_eq!(o.configuration_error.as_deref(), Some(parent_msg.as_str()), "parent_msg for {bad}");
        assert!(o.is_isolated);
    }
    // Trailing '.' variant of prod hits segment check before normalization.
    let bad_dot = format!("{prod_dir_str}.", prod_dir_str = prod_dir.display());
    assert_eq!(AppRuntimeOptions::resolve(Some(&bad_dot), Some(good_key)).configuration_error.as_deref(), Some(seg_msg));
    // Outer trailing space on dirEnv is trimmed by C# Trim() -> becomes prod path -> rejected by parent check.
    let prod_trail_space = format!("{prod_dir_str} ", prod_dir_str = prod_dir.display());
    assert_eq!(AppRuntimeOptions::resolve(Some(&prod_trail_space), Some(good_key)).configuration_error.as_deref(), Some(parent_msg.as_str()));
    assert!(!arbit_outside.exists(), "resolve never creates arbitrary outside dir");

    // Valid paired options (dir need not exist yet) + trailing backslash + whitespace trim + case-insensitive prefix.
    let unique_leaf = format!("ResolveValid-{}-{:x}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
    std::fs::create_dir_all(&iso_root).unwrap();
    assert!(!FileSafety::has_reparse_point_in_chain(&iso_root.join(&unique_leaf)));
    let leaf_path = iso_root.join(&unique_leaf);
    let key_mixed = format!("  software\\proxyenv2.isolatedtests\\{unique_leaf}\\Environment  ");
    let dir_with_bs = format!("  {}{}  ", leaf_path.display(), "\\");
    let ok = AppRuntimeOptions::resolve(Some(&dir_with_bs), Some(&key_mixed));
    assert_eq!(ok.configuration_error, None, "{:?}", ok.configuration_error);
    assert!(ok.is_isolated);
    assert_eq!(ok.data_dir, leaf_path);
    assert_eq!(ok.env_sub_key, key_mixed.trim());
    assert!(!leaf_path.exists(), "valid non-existent leaf is allowed without creating dir");

    // Protected directory overlap check directly on forbidden strings that are under isoRoot is defense-in-depth;
    // also verify prod path with trailing backslash is rejected and returns error without touching prod.
    let prod_with_bs = format!("{}\\", prod_dir.display());
    assert!(AppRuntimeOptions::resolve(Some(&prod_with_bs), Some(good_key)).configuration_error.is_some());
}

#[test]
fn platform_runtime_options_reparse_and_links() {
    let inst = IsolatedInstance::new("IsoSafe");
    let iso_root = inst.iso_root.clone();
    let good_key = inst.env_sub_key.clone();

    // Leaf junction directly inside shared isoRoot (unique name, never touch shared isoRoot itself).
    let target_dir = inst.data_dir.join("junction_target");
    std::fs::create_dir_all(&target_dir).unwrap();
    std::fs::write(target_dir.join("sentinel.txt"), "SENTINEL").unwrap();
    // Note: target_dir is inside inst.data_dir, so inst.data_dir currently has no hardlinks/reparse (junction created next).
    let leaf_junc = iso_root.join(format!("JuncLeaf-{}", inst.id));
    if make_junction(&leaf_junc, &target_dir) {
        assert!(FileSafety::has_reparse_point_in_chain(&leaf_junc));
        assert!(FileSafety::has_reparse_point_in_chain(&leaf_junc.join("future.txt")));
        assert!(FileSafety::ensure_directory_not_reparse(&leaf_junc).is_err());
        assert!(FileSafety::ensure_directory_not_reparse(&leaf_junc.join("sub")).is_err(), "junction parent check");

        let leaf_junc_str = leaf_junc.to_string_lossy().to_string();
        let r = AppRuntimeOptions::resolve(Some(&leaf_junc_str), Some(&good_key));
        assert_eq!(
            r.configuration_error.as_deref(),
            Some("隔离验证路径链中存在符号链接或 junction（含中间父级或隔离根本身），无法证明目录独立。已锁定写入。")
        );
        remove_junction(&leaf_junc);
        assert!(!leaf_junc.exists());
    } else {
        println!("mklink /J failed; skipping leaf junction asserts");
    }

    // Intermediate junction outside isoRoot pointing to target_dir: chain reparse check sees it.
    let mid_junc = std::env::temp_dir().join(format!("MidJunc-{}", inst.id));
    if make_junction(&mid_junc, &target_dir) {
        assert!(FileSafety::has_reparse_point_in_chain(&mid_junc.join("brand-new-leaf")));
        let p = mid_junc.join("child").to_string_lossy().to_string();
        assert!(AppRuntimeOptions::resolve(Some(&p), Some(&good_key)).configuration_error.is_some());
        remove_junction(&mid_junc);
        assert!(!mid_junc.exists());
    }

    // Hardlink inside isolated data_dir -> Resolve rejects and PhysicalFileStore refuses all ops.
    std::fs::create_dir_all(&inst.data_dir).unwrap();
    let clean_check = AppRuntimeOptions::resolve(Some(&inst.data_dir.to_string_lossy()), Some(&good_key));
    assert_eq!(clean_check.configuration_error, None);

    let victim = inst.data_dir.join("victim_original.txt");
    std::fs::write(&victim, "HARDLINK-VICTIM").unwrap();
    // hardlinked file named config.json
    let hard_cfg = inst.data_dir.join("config.json");
    std::fs::hard_link(&victim, &hard_cfg).unwrap();
    assert!(FileSafety::has_linked_or_special_entries(&inst.data_dir));
    let linked_msg = "隔离验证数据目录内已存在链接/reparse 项或硬链接文件，拒绝读写以防影响外部文件。已锁定写入。";
    assert_eq!(
        AppRuntimeOptions::resolve(Some(&inst.data_dir.to_string_lossy()), Some(&good_key)).configuration_error.as_deref(),
        Some(linked_msg)
    );

    let pfs = PhysicalFileStore::new();
    assert!(pfs.read_to_string(&hard_cfg).is_err());
    assert!(pfs.write_atomic(&hard_cfg, "BAD").is_err());
    assert!(pfs.move_file(&hard_cfg, &inst.data_dir.join("moved.json")).is_err());
    assert!(pfs.delete(&hard_cfg).is_err());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "HARDLINK-VICTIM");

    // Remove hardlink name only -> victim back to 1 link -> dir clean again -> Resolve accepts.
    std::fs::remove_file(&hard_cfg).unwrap();
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "HARDLINK-VICTIM");
    assert!(!FileSafety::has_linked_or_special_entries(&inst.data_dir));
    assert_eq!(
        AppRuntimeOptions::resolve(Some(&inst.data_dir.to_string_lossy()), Some(&good_key)).configuration_error,
        None
    );
    std::fs::remove_file(&victim).unwrap();

    inst.assert_real_unchanged();
}

#[test]
fn platform_read_to_string_matches_dotnet_readalltext() {
    let tmp = tempfile::tempdir().unwrap();
    let pfs = PhysicalFileStore::new();

    // Each expected code point sequence below was verified against PowerShell/.NET
    // `[IO.File]::ReadAllText(path, [Text.Encoding]::UTF8)` (see T1 probe output).
    let cases: Vec<(&str, Vec<u8>, Vec<u32>)> = vec![
        ("empty", vec![], vec![]),
        ("utf8_no_bom", "中A".as_bytes().to_vec(), vec![0x4E2D, 0x41]),
        ("utf8_one_bom", [vec![0xEF, 0xBB, 0xBF], "中".as_bytes().to_vec()].concat(), vec![0x4E2D]),
        ("utf8_two_bom", [vec![0xEF, 0xBB, 0xBF, 0xEF, 0xBB, 0xBF], "中".as_bytes().to_vec()].concat(), vec![0xFEFF, 0x4E2D]),
        ("utf16le_cjk", [vec![0xFF, 0xFE], vec![0x2D, 0x4E, 0x87, 0x65, 0x41, 0x00]].concat(), vec![0x4E2D, 0x6587, 0x41]),
        ("utf16le_odd_tail", vec![0xFF, 0xFE, 0x41, 0x00, 0x42], vec![0x41, 0xFFFD]),
        ("utf16le_odd_tail1", vec![0xFF, 0xFE, 0x80], vec![0xFFFD]),
        ("utf16le_only_bom", vec![0xFF, 0xFE], vec![]),
        ("utf16be_cjk", [vec![0xFE, 0xFF], vec![0x4E, 0x2D, 0x65, 0x87, 0x00, 0x41]].concat(), vec![0x4E2D, 0x6587, 0x41]),
        ("utf16be_odd_tail", vec![0xFE, 0xFF, 0x00, 0x41, 0x42], vec![0x41, 0xFFFD]),
        ("utf16be_only_bom", vec![0xFE, 0xFF], vec![]),
        ("utf32le_bom", vec![0xFF, 0xFE, 0x00, 0x00, 0x2D, 0x4E, 0x00, 0x00], vec![0x4E2D]),
        ("utf32be_bom", vec![0x00, 0x00, 0xFE, 0xFF, 0x00, 0x00, 0x4E, 0x2D], vec![0x4E2D]),
        ("utf32le_rem1", vec![0xFF, 0xFE, 0x00, 0x00, 0x41], vec![0xFFFD]),
        ("utf32le_rem2", vec![0xFF, 0xFE, 0x00, 0x00, 0x41, 0x00], vec![0xFFFD]),
        ("utf32le_rem3", vec![0xFF, 0xFE, 0x00, 0x00, 0x41, 0x00, 0x00], vec![0xFFFD]),
        ("utf32le_surrogate", vec![0xFF, 0xFE, 0x00, 0x00, 0x00, 0xD8, 0x00, 0x00], vec![0xFFFD]),
        ("utf32le_toolarge", vec![0xFF, 0xFE, 0x00, 0x00, 0x00, 0x00, 0x11, 0x00], vec![0xFFFD]),
        ("utf32be_rem3", vec![0x00, 0x00, 0xFE, 0xFF, 0x00, 0x00, 0x41], vec![0xFFFD]),
        ("utf16le_bom_plus_0000_4100", vec![0xFF, 0xFE, 0x00, 0x00, 0x41, 0x00], vec![0xFFFD]),
        ("trunc_utf8_2of3", vec![0xE4, 0xB8], vec![0xFFFD]),
        ("lone_ff", vec![0x22, 0xFF, 0x22], vec![0x22, 0xFFFD, 0x22]),
        ("invalid_then_valid", vec![0x7B, 0x22, 0x61, 0x22, 0x3A, 0x22, 0xFF, 0xC3, 0xA9, 0x22, 0x7D], vec![0x7B, 0x22, 0x61, 0x22, 0x3A, 0x22, 0xFFFD, 0xE9, 0x22, 0x7D]),
        ("utf16le_high_surrog_odd", vec![0xFF, 0xFE, 0x00, 0xD8, 0x41], vec![0xFFFD, 0xFFFD]),
        ("utf16le_high_surrog_even", vec![0xFF, 0xFE, 0x00, 0xD8], vec![0xFFFD]),
        ("utf8_surrogate_bytes", vec![0xED, 0xA0, 0x80], vec![0xFFFD, 0xFFFD, 0xFFFD]),
        ("utf8_overlong", vec![0xC0, 0xAF], vec![0xFFFD, 0xFFFD]),
        ("utf8_3byte_2trunc", vec![0xE4, 0xB8, 0x22], vec![0xFFFD, 0x22]),
        ("utf8_4byte_3trunc", vec![0xF0, 0x9F, 0x98], vec![0xFFFD]),
        ("utf8_4byte_1invalid", vec![0xF0, 0x28, 0x8C, 0x28], vec![0xFFFD, 0x28, 0xFFFD, 0x28]),
        ("utf8_outofrange", vec![0xF4, 0x90, 0x80, 0x80], vec![0xFFFD, 0xFFFD, 0xFFFD, 0xFFFD]),
    ];

    for (name, bytes, expected_cps) in cases {
        let p = tmp.path().join(format!("{name}.bin"));
        std::fs::write(&p, &bytes).unwrap();
        let got = pfs.read_to_string(&p).unwrap_or_else(|e| panic!("{name} must not Err: {e}"));
        let got_cps: Vec<u32> = got.chars().map(|c| c as u32).collect();
        assert_eq!(got_cps, expected_cps, "codepoint mismatch for {name}");
    }

    // Real config.json scenarios: UTF-16LE BOM JSON and invalid UTF-8 inside string decode to valid JSON.
    let json_src = "{\"enabled\":true,\"note\":\"中文\"}";
    let mut u16le_json = vec![0xFF, 0xFE];
    for u in json_src.encode_utf16() {
        u16le_json.extend_from_slice(&u.to_le_bytes());
    }
    let p16 = tmp.path().join("utf16_config.json");
    std::fs::write(&p16, &u16le_json).unwrap();
    let s16 = pfs.read_to_string(&p16).unwrap();
    assert_eq!(s16, json_src);
    assert!(serde_json::from_str::<serde_json::Value>(&s16).is_ok());

    // JSON with lone 0xFF inside a string value -> U+FFFD keeps JSON valid.
    let lossy_json = vec![0x7B, 0x22, 0x61, 0x22, 0x3A, 0x22, 0xFF, 0x22, 0x7D];
    let pj = tmp.path().join("lossy_config.json");
    std::fs::write(&pj, &lossy_json).unwrap();
    let sj = pfs.read_to_string(&pj).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&sj).expect("lossy U+FFFD replacement keeps JSON valid");
    assert_eq!(parsed["a"].as_str(), Some("\u{FFFD}"));

    // Missing file and link/safety refusal still Err (unchanged semantics).
    assert!(pfs.read_to_string(&tmp.path().join("does_not_exist.json")).is_err());
    assert!(pfs.read_to_string(tmp.path()).is_err());
}

#[test]
fn platform_registry_environment_store_isolated() {
    let inst = IsolatedInstance::new("RegStore");
    let store = RegistryEnvironmentStore::new(&inst.env_sub_key).unwrap();
    assert_eq!(store.sub_key_path(), inst.env_sub_key);

    // Missing subkey: reads missing, delete ok (and does not create subkey).
    let sub_store = RegistryEnvironmentStore::new(&format!("{}\\NeverCreatedSub", inst.root_sub_key)).unwrap();
    assert_eq!(sub_store.read("HTTP_PROXY").unwrap(), proxyenv_core::EnvValue::missing());
    sub_store.delete("HTTP_PROXY").unwrap();
    assert!(open_hkcu(&format!("{}\\NeverCreatedSub", inst.root_sub_key), false).is_none());

    // Seed raw values directly in isolated Environment key.
    {
        let k = create_hkcu(&inst.env_sub_key);
        set_reg_string_raw(k.0, "http_proxy", "http://lowercase:111", false);
        set_reg_string_raw(k.0, "HTTPS_PROXY", "", false);
        set_reg_string_raw(k.0, "ALL_PROXY", r"%USERPROFILE%\proxy", true);
        set_reg_string_raw(k.0, "PATH", r"C:\SentinelPath", false);
        set_raw_value(k.0, "NO_PROXY", 4, &123u32.to_le_bytes()); // REG_DWORD
        set_raw_value(k.0, "QWORD_V", 11, &5u64.to_le_bytes());
        set_raw_value(k.0, "BIN_V", 3, &[1u8, 2, 3]);
        set_raw_value(k.0, "MULTI_V", 7, &[b'a', 0, 0, 0]);
        set_raw_value(k.0, "NONE_V", 0, &[]);
        set_raw_value(k.0, "TYPE99_V", 99, &[1, 2, 3, 4]);
        // Raw REG_SZ edge NUL handling verified against .NET GetValue.
        set_raw_value(k.0, "RAW_NO_NUL", 1, &[b'a', 0, b'b', 0, b'c', 0]);
        set_raw_value(k.0, "RAW_ONE_NUL", 1, &[b'a', 0, 0, 0]);
        set_raw_value(k.0, "RAW_TWO_NUL", 1, &[b'a', 0, 0, 0, 0, 0]);
    }

    // Case-insensitive match finds lowercase http_proxy.
    let r = store.read("HTTP_PROXY").unwrap();
    assert!(r.exists && r.value == "http://lowercase:111" && r.kind == EnvValueKind::String);
    assert_eq!(r.kind_label(), "REG_SZ");

    // Empty REG_SZ exists=true, value="".
    let h = store.read("HTTPS_PROXY").unwrap();
    assert!(h.exists && h.value.is_empty() && h.kind == EnvValueKind::String);

    // REG_EXPAND_SZ raw unexpanded.
    let all = store.read("ALL_PROXY").unwrap();
    assert!(all.exists && all.kind == EnvValueKind::ExpandString && all.value == r"%USERPROFILE%\proxy");
    assert_eq!(all.kind_label(), "REG_EXPAND_SZ");

    // Non-string types: exists=true, value="", Other, exact other_kind labels.
    for (name, expected_label) in [
        ("NO_PROXY", "REG_DWORD"),
        ("QWORD_V", "REG_QWORD"),
        ("BIN_V", "REG_BINARY"),
        ("MULTI_V", "REG_MULTI_SZ"),
        ("NONE_V", "REG_NONE"),
        ("TYPE99_V", "Unknown"),
    ] {
        let v = store.read(name).unwrap();
        assert!(v.exists, "{name} exists");
        assert_eq!(v.value, "", "{name} value empty for Other");
        assert_eq!(v.kind, EnvValueKind::Other);
        assert_eq!(v.kind_label(), expected_label, "{name} kind label");
    }

    // NUL handling.
    assert_eq!(store.read("RAW_NO_NUL").unwrap().value, "abc");
    assert_eq!(store.read("RAW_ONE_NUL").unwrap().value, "a");
    assert_eq!(store.read("RAW_TWO_NUL").unwrap().value, "a\0");

    // Missing value -> EnvValue::missing().
    let missing = store.read("MISSING_ONE").unwrap();
    assert!(!missing.exists && missing.value.is_empty() && missing.kind == EnvValueKind::String);

    // Write existing differently-cased name reuses actual name (no duplicate).
    store.write("HTTP_PROXY", "http://new:222", EnvValueKind::String).unwrap();
    {
        let k = open_hkcu(&inst.env_sub_key, false).unwrap();
        let names = value_names(k.0);
        let matching: Vec<_> = names.iter().filter(|n| n.eq_ignore_ascii_case("HTTP_PROXY")).collect();
        assert_eq!(matching.len(), 1, "no duplicate differently-cased value names");
        assert_eq!(matching[0], "http_proxy", "existing lowercase name casing preserved");
        assert!(query_raw_value(k.0, "http_proxy").is_some());
        assert_eq!(store.read("HTTP_PROXY").unwrap().value, "http://new:222");
        assert_eq!(store.read("PATH").unwrap().value, r"C:\SentinelPath", "PATH untouched");
    }

    // Write overwrites REG_EXPAND_SZ -> REG_SZ and String -> ExpandString, and creates new ExpandString unexpanded.
    store.write("ALL_PROXY", "http://all:1", EnvValueKind::String).unwrap();
    assert_eq!(store.read("ALL_PROXY").unwrap().kind, EnvValueKind::String);
    store.write("HTTPS_PROXY", r"%USER%\x", EnvValueKind::ExpandString).unwrap();
    let ex = store.read("HTTPS_PROXY").unwrap();
    assert_eq!(ex.kind, EnvValueKind::ExpandString);
    assert_eq!(ex.value, r"%USER%\x", "stored and read back unexpanded");

    store.write("BrandNew", "val", EnvValueKind::String).unwrap();
    assert!(store.read("BRANDNEW").unwrap().exists);

    // kind=Other rejected with Err and leaves value untouched.
    assert!(store.write("NO_PROXY", "x", EnvValueKind::Other).is_err());
    assert_eq!(store.read("NO_PROXY").unwrap().kind_label(), "REG_DWORD");

    // Delete idempotent, case-insensitive, leaves others intact.
    store.delete("http_proxy").unwrap();
    assert!(!store.read("HTTP_PROXY").unwrap().exists);
    store.delete("HTTP_PROXY").unwrap();
    assert!(store.read("PATH").unwrap().exists);
    store.delete("NO_PROXY").unwrap();
    assert!(!store.read("NO_PROXY").unwrap().exists);

    // Large value (20,000 chars incl. CJK & emoji) roundtrip and unexpanded ExpandString.
    let large: String = "ab中😀%".repeat(4000);
    store.write("BIG_EXP", &large, EnvValueKind::ExpandString).unwrap();
    let got_big = store.read("BIG_EXP").unwrap();
    assert_eq!(got_big.value, large);
    assert_eq!(got_big.kind, EnvValueKind::ExpandString);

    inst.assert_real_unchanged();
}

#[test]
fn platform_broadcaster_and_locked_stores_public() {
    // WM_SETTINGCHANGE broadcast is best-effort and never panics or mutates registry values.
    let guard = util::RealEnvGuard::new();
    WindowsEnvironmentBroadcaster::new().broadcast();
    guard.assert_unchanged("after WM_SETTINGCHANGE broadcast");

    let le = LockedEnvironmentStore;
    assert!(!le.read("HTTP_PROXY").unwrap().exists);
    assert!(le.write("HTTP_PROXY", "x", EnvValueKind::String).is_err());
    assert!(le.delete("HTTP_PROXY").is_err());
    let lf = LockedFileStore;
    assert!(!lf.exists(Path::new(r"C:\nonexistent\config.json")));
    assert!(lf.read_to_string(Path::new("x")).is_err());
    assert!(lf.write_atomic(Path::new("x"), "y").is_err());
    assert!(lf.delete(Path::new("x")).is_err());
    assert!(lf.move_file(Path::new("x"), Path::new("y")).is_err());
    guard.assert_unchanged("after locked store checks");
}

#[test]
fn platform_from_environment_child_probe() {
    // Child mode branch: runs ONLY inside spawned child process with per-process env vars.
    if std::env::var("PROXYENV_T1_FROM_ENV_PROBE").as_deref() == Ok("1") {
        let mode = std::env::var("PROXYENV_T1_PROBE_MODE").unwrap_or_default();
        let o = AppRuntimeOptions::from_environment();
        match mode.as_str() {
            "unset_both" => {
                assert!(!o.is_isolated && o.configuration_error.is_none());
                assert_eq!(o.env_sub_key, "Environment");
                assert_eq!(o.data_dir, AppRuntimeOptions::default_data_dir());
            }
            "only_dir" | "only_key" | "explicit_env_key" => {
                assert!(o.configuration_error.is_some(), "{mode} must fail closed");
                assert!(o.is_isolated);
                assert_ne!(o.env_sub_key, "Environment");
                assert_ne!(o.data_dir, AppRuntimeOptions::default_data_dir());
            }
            "valid_pair" => {
                assert!(o.is_isolated && o.configuration_error.is_none(), "{:?}", o.configuration_error);
                assert!(o.env_sub_key.starts_with(AppRuntimeOptions::ISOLATED_KEY_PREFIX));
            }
            other => panic!("unknown probe mode {other}"),
        }
        return;
    }

    // Parent mode: set env vars ONLY on child process via Command::env / env_remove (never mutates own process env).
    let inst = IsolatedInstance::new("FromEnvChild");
    let run_child = |mode: &str, dir: Option<&str>, key: Option<&str>| {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "platform_from_environment_child_probe", "--nocapture"])
            .env("PROXYENV_T1_FROM_ENV_PROBE", "1")
            .env("PROXYENV_T1_PROBE_MODE", mode);
        match dir {
            Some(d) => cmd.env("PROXYENV2_DATA_DIR", d),
            None => cmd.env_remove("PROXYENV2_DATA_DIR"),
        };
        match key {
            Some(k) => cmd.env("PROXYENV2_ENV_KEY", k),
            None => cmd.env_remove("PROXYENV2_ENV_KEY"),
        };
        let out = cmd.output().expect("spawn child test binary");
        assert!(
            out.status.success(),
            "child probe {mode} failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    };

    run_child("unset_both", None, None);
    run_child("only_dir", Some(&inst.data_dir.to_string_lossy()), None);
    run_child("only_key", None, Some(&inst.env_sub_key));
    run_child("explicit_env_key", Some(&inst.data_dir.to_string_lossy()), Some("Environment"));
    run_child("valid_pair", Some(&inst.data_dir.to_string_lossy()), Some(&inst.env_sub_key));

    inst.assert_real_unchanged();
}
