//! Public-API integration tests for config.rs (ProxyConfig, Endpoint, SecretMask, EnvValue).

use proxyenv_core::{Endpoint, EnvValue, EnvValueKind, ProxyConfig, SecretMask};

#[test]
fn platform_proxy_env_check_cs_all_assertions() {
    let original = ProxyConfig::initial();

    let mut edited = original.clone();
    edited.http_address = Endpoint::new("127.0.0.1", "8080");
    assert!(edited.is_valid());
    assert_eq!(
        edited.values(),
        [
            "http://127.0.0.1:8080",
            "http://127.0.0.1:8080",
            "socks5h://127.0.0.1:8080",
            "localhost,127.0.0.1"
        ]
        .map(str::to_string)
    );

    let mut independent = edited.clone();
    independent.reuse = false;
    independent.scheme = "socks5".to_string();
    independent.http = false;
    assert_eq!(independent.values()[2], "socks5://localhost:7890");
    assert_eq!(independent.values()[0], "未设置");

    let mut missing_proto = independent.clone();
    missing_proto.socks = false;
    assert!(!missing_proto.is_valid());

    let mut invalid = independent.clone();
    invalid.http_address = Endpoint::new("http://localhost", "0");
    assert!(invalid.is_valid());
    let mut invalid_with_reuse = invalid.clone();
    invalid_with_reuse.reuse = true;
    assert!(!invalid_with_reuse.is_valid());

    assert!(Endpoint::new("proxy-1.local", "65535").is_valid());
    assert!(!invalid.http_address.is_host_valid());
    assert!(!invalid.http_address.is_port_valid());

    let mut both_invalid = invalid.clone();
    both_invalid.http = true;
    both_invalid.socks_address = Endpoint::new("127.1", "65536");
    assert!(!both_invalid.is_valid());
    assert!(both_invalid.values()[..3].iter().all(|v| v == "待修正"));

    let mut empty_bypass_entry = edited.clone();
    empty_bypass_entry.bypass = "localhost,,example.com".to_string();
    assert!(!empty_bypass_entry.is_valid());

    let mut masked = edited.clone();
    masked.auth = true;
    assert!(masked.values()[..3].iter().all(|x| x.contains("••••:••••@")));

    for port in ["0", "", "-1", "65536", "1a", "1 "] {
        assert!(!Endpoint::new("localhost", port).is_port_valid(), "{port}");
    }
    for host in ["http://host", "256.0.0.1", "127.1", "a..b", "-host"] {
        assert!(!Endpoint::new(host, "65535").is_host_valid(), "{host}");
    }

    let mut disabled = edited.clone();
    disabled.enabled = false;
    assert_eq!(disabled.values(), ["未设置", "未设置", "未设置", "localhost"].map(str::to_string));
    disabled.enabled = true;
    assert_eq!(disabled, edited);
}

#[test]
fn platform_endpoint_utf16_and_validation_edges() {
    let long_non_ascii = "é".repeat(254);
    assert_eq!(long_non_ascii.encode_utf16().count(), 254);
    assert!(!Endpoint::new(&long_non_ascii, "80").is_host_valid());

    // 253 UTF-16 units across 4 labels (<= 63 each): 63+1+63+1+62+1+62 = 253.
    let h253 = format!("{}.{}.{}.{}", "a".repeat(63), "b".repeat(63), "c".repeat(62), "d".repeat(62));
    assert_eq!(h253.encode_utf16().count(), 253);
    assert!(Endpoint::new(&h253, "80").is_host_valid());
    let h254 = format!("{}.{}.{}.{}", "a".repeat(63), "b".repeat(63), "c".repeat(63), "d".repeat(62));
    assert_eq!(h254.encode_utf16().count(), 254);
    assert!(!Endpoint::new(&h254, "80").is_host_valid());

    assert!(!Endpoint::new("", "80").is_host_valid());
    assert!(!Endpoint::new("a..b", "80").is_host_valid());
    assert!(!Endpoint::new(".a.com", "80").is_host_valid());
    assert!(!Endpoint::new("a.com.", "80").is_host_valid());
    assert!(!Endpoint::new("a_b.com", "80").is_host_valid());
    assert!(!Endpoint::new("-a.com", "80").is_host_valid());
    assert!(!Endpoint::new("a-.com", "80").is_host_valid());
    assert!(Endpoint::new("A1.example-DOMAIN.com", "1").is_host_valid());

    assert!(Endpoint::new("localhost", "1").is_port_valid());
    assert!(Endpoint::new("localhost", "65535").is_port_valid());
    for p in ["0", "00000", "65536", "99999", "123456", "+80", " 80", "80\n", "０"] {
        assert!(!Endpoint::new("localhost", p).is_port_valid(), "bad port {p:?}");
    }
    assert!(Endpoint::new("localhost", "00080").is_port_valid());

    for (http, socks, reuse, expected) in [
        (true, false, false, true),
        (true, true, false, true),
        (false, true, true, true),
        (false, true, false, false),
        (false, false, true, false),
    ] {
        let mut c = ProxyConfig::initial();
        c.http = http;
        c.socks = socks;
        c.reuse = reuse;
        assert_eq!(c.uses_http_address(), expected, "{http},{socks},{reuse}");
    }

    let mut c = ProxyConfig::initial();
    c.auth = true;
    c.username = "user".to_string();
    c.password = String::new();
    assert!(c.is_valid());
    assert_eq!(c.user_info(), "user@");
    c.username = "u".repeat(256);
    assert!(c.is_valid());
    c.username.push('u');
    assert!(!c.is_valid());

    c.username = "TopSecretUser".to_string();
    c.password = "TopSecretPass".to_string();
    let s = format!("{c}");
    assert!(!s.contains("TopSecretUser") && !s.contains("TopSecretPass"));
    assert!(s.contains("HasCredentials=True"));
}

#[test]
fn platform_secret_mask_phase2_and_edges() {
    let url1 = concat!("http://", "u:", "abc", "@host:1");
    assert_eq!(SecretMask::mask(url1), "http://••••@host:1");
    assert_eq!(SecretMask::mask("socks5h://useronly@host:1080"), "socks5h://••••@host:1080");
    assert_eq!(SecretMask::mask("bareuser:barepass@host:1080"), "••••@host:1080");

    let query1 = concat!("http://host:7890/path?", "password=", "abc123", "&x=1");
    assert_eq!(SecretMask::mask(query1), "http://host:7890/path?password=••••&x=1");
    assert_eq!(SecretMask::mask("localhost,127.0.0.1"), "localhost,127.0.0.1");

    assert_eq!(
        SecretMask::mask("http://h/?PWD=&Token=abc#x&passwd=def"),
        "http://h/?PWD=••••&Token=••••#x&passwd=••••"
    );
    let both = concat!("socks5://", "u:", "p", "@h:1080/?", "secret=", "xyz", "&ok=1");
    assert_eq!(SecretMask::mask(both), "socks5://••••@h:1080/?secret=••••&ok=1");

    assert_eq!(SecretMask::mask("http://user name@host"), "http://user name@host");
    assert_eq!(SecretMask::mask("http://u@p:q@host"), "http://••••@p:q@host");
    assert_eq!(SecretMask::mask(""), "");

    assert_eq!(SecretMask::display_current(&EnvValue::missing()), "未设置");
    assert_eq!(
        SecretMask::display_current(&EnvValue::of("http://u:p@h:1", EnvValueKind::ExpandString)),
        "http://••••@h:1"
    );
    assert_eq!(
        SecretMask::describe_original(&EnvValue::of("", EnvValueKind::String)),
        "恢复原值（空字符串 · REG_SZ）"
    );

    let init = ProxyConfig::initial();
    assert_eq!(
        format!("{init}"),
        "ProxyConfig(Enabled=True, Http=True, Socks=True, Auth=False, HasCredentials=False, Theme=system)"
    );
}

#[test]
fn platform_proxy_config_public_debug_masks_credentials() {
    #[derive(Debug)]
    struct UiLike {
        draft: ProxyConfig,
    }

    let mut c = ProxyConfig::initial();
    c.auth = true;
    c.username = concat!("中文用户", "UniqueName42").to_string();
    c.password = concat!("秘密口令", "Zz987654321", "!@#").to_string();
    let holder = UiLike { draft: c.clone() };
    let ui = format!("{:?}", holder);
    assert!(holder.draft.auth);
    let dbg = format!("{:?}", c);
    let disp = format!("{c}");
    for s in [ui, dbg, disp] {
        assert!(!s.contains("中文用户") && !s.contains("UniqueName42"), "username leaked in {s}");
        assert!(!s.contains("秘密口令") && !s.contains("Zz987654321"), "password leaked in {s}");
        assert!(!s.contains(&c.user_info()));
        assert!(s.contains("HasCredentials=True"));
    }
    assert_eq!(
        format!("{:?}", c),
        "ProxyConfig(Enabled=True, Http=True, Socks=True, Auth=True, HasCredentials=True, Theme=system)"
    );
}
