//! Port of `src/ProxyEnv.App/ProxyConfig.cs` and `Core/EnvPrimitives.cs` (1:1 semantics).
//! Owner: Task T1 (platform/config). Public field & method signatures are FROZEN.

use std::fmt;
use std::sync::OnceLock;

use regex::Regex;

fn regex_once(slot: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    slot.get_or_init(|| Regex::new(pattern).expect("static regex is valid"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvValueKind {
    String,       // REG_SZ
    ExpandString, // REG_EXPAND_SZ (raw, unexpanded)
    Other,        // non-string registry type
}

#[derive(Clone, PartialEq, Eq)]
pub struct EnvValue {
    pub exists: bool,
    pub value: String,
    pub kind: EnvValueKind,
    pub other_kind: Option<String>,
}

impl EnvValue {
    pub fn missing() -> Self {
        Self { exists: false, value: String::new(), kind: EnvValueKind::String, other_kind: None }
    }

    pub fn of(value: &str, kind: EnvValueKind) -> Self {
        let other_kind = if kind == EnvValueKind::Other { Some("REG_UNKNOWN".to_string()) } else { None };
        Self { exists: true, value: value.to_string(), kind, other_kind }
    }

    pub fn with_other_kind(exists: bool, value: &str, kind: EnvValueKind, other_kind: Option<&str>) -> Self {
        Self { exists, value: value.to_string(), kind, other_kind: other_kind.map(str::to_string) }
    }

    pub fn kind_label(&self) -> String {
        match self.kind {
            EnvValueKind::ExpandString => "REG_EXPAND_SZ".to_string(),
            EnvValueKind::String => "REG_SZ".to_string(),
            EnvValueKind::Other => self.other_kind.clone().unwrap_or_else(|| "REG_OTHER".to_string()),
        }
    }
}

// Never print secret environment values.
impl fmt::Debug for EnvValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl fmt::Display for EnvValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let exists = if self.exists { "True" } else { "False" };
        write!(f, "EnvValue(Exists={exists}, Kind={}, Length={})", self.kind_label(), self.value.encode_utf16().count())
    }
}

pub struct SecretMask;

impl SecretMask {
    pub fn mask(value: &str) -> String {
        static RE_URL: OnceLock<Regex> = OnceLock::new();
        static RE_BARE: OnceLock<Regex> = OnceLock::new();
        static RE_QUERY: OnceLock<Regex> = OnceLock::new();

        if value.is_empty() {
            return String::new();
        }
        let mut masked = regex_once(&RE_URL, r"\A([a-zA-Z][a-zA-Z0-9+.-]*://)[^/?#@\s]*@")
            .replace(value, "${1}••••@")
            .into_owned();
        if masked == value {
            masked = regex_once(&RE_BARE, r"\A[^/@\s]*@")
                .replace(&masked, "••••@")
                .into_owned();
        }
        masked = regex_once(&RE_QUERY, r"(?i)([?&](?:password|passwd|pwd|token|secret)=)[^&#\s]*")
            .replace_all(&masked, "${1}••••")
            .into_owned();
        masked
    }

    pub fn display_current(value: &EnvValue) -> String {
        if !value.exists {
            "未设置".to_string()
        } else if value.value.is_empty() {
            "（空值）".to_string()
        } else {
            Self::mask(&value.value)
        }
    }

    pub fn describe_original(value: &EnvValue) -> String {
        if !value.exists {
            "恢复原值（未设置 · 将删除）".to_string()
        } else if value.value.is_empty() {
            format!("恢复原值（空字符串 · {}）", value.kind_label())
        } else {
            format!("恢复原值（{} · 原值脱敏）", value.kind_label())
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub host: String,
    pub port: String,
}

impl Endpoint {
    pub fn new(host: &str, port: &str) -> Self {
        Self { host: host.to_string(), port: port.to_string() }
    }

    pub fn is_host_valid(&self) -> bool {
        static RE_LABEL: OnceLock<Regex> = OnceLock::new();
        let host = self.host.as_str();
        let len = host.encode_utf16().count();
        if len == 0 || len > 253 {
            return false;
        }
        let parts: Vec<&str> = host.split('.').collect();
        if host.chars().all(|c| c.is_ascii_digit() || c == '.') {
            return parts.len() == 4 && parts.iter().all(|x| x.len() <= 3 && x.parse::<u8>().is_ok());
        }
        let re = regex_once(&RE_LABEL, r"\A[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?\z");
        parts.iter().all(|x| re.is_match(x))
    }

    pub fn is_port_valid(&self) -> bool {
        let len = self.port.encode_utf16().count();
        (1..=5).contains(&len)
            && self.port.bytes().all(|b| b.is_ascii_digit())
            && self.port.parse::<u16>().is_ok_and(|n| n > 0)
    }

    pub fn is_valid(&self) -> bool { self.is_host_valid() && self.is_port_valid() }
}

#[derive(Clone, PartialEq, Eq)]
pub struct ProxyConfig {
    pub enabled: bool,
    pub http: bool,
    pub http_address: Endpoint,
    pub socks: bool,
    pub scheme: String,
    pub reuse: bool,
    pub socks_address: Endpoint,
    pub bypass: String,
    pub auth: bool,
    pub username: String,
    pub password: String,
    pub theme: String,
}

fn escape_data_string(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if matches!(b, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

impl ProxyConfig {
    pub fn initial() -> Self {
        Self {
            enabled: true,
            http: true,
            http_address: Endpoint::new("127.0.0.1", "7890"),
            socks: true,
            scheme: "socks5h".to_string(),
            reuse: true,
            socks_address: Endpoint::new("localhost", "7890"),
            bypass: "localhost,127.0.0.1".to_string(),
            auth: false,
            username: String::new(),
            password: String::new(),
            theme: "system".to_string(),
        }
    }

    pub fn uses_http_address(&self) -> bool { self.http || (self.socks && self.reuse) }

    pub fn is_bypass_valid(&self) -> bool {
        static RE_BYPASS: OnceLock<Regex> = OnceLock::new();
        if self.bypass.trim().is_empty() {
            return true;
        }
        let re = regex_once(&RE_BYPASS, r"\A[a-zA-Z0-9.*:_/-]+\z");
        self.bypass.split(',').all(|x| re.is_match(x.trim()))
    }

    pub fn is_valid(&self) -> bool {
        self.password.encode_utf16().count() <= 512
            && self.username.encode_utf16().count() <= 256
            && (!self.enabled
                || ((self.http || self.socks)
                    && (!self.uses_http_address() || self.http_address.is_valid())
                    && (!self.socks || self.reuse || self.socks_address.is_valid())
                    && self.is_bypass_valid()
                    && (!self.auth || self.username.encode_utf16().count() > 0)))
    }

    pub fn scheme_normalized(&self) -> &str {
        if self.scheme == "socks5" { "socks5" } else { "socks5h" }
    }

    pub fn user_info(&self) -> String {
        if !self.auth || self.username.is_empty() {
            return String::new();
        }
        let user = escape_data_string(&self.username);
        let pass = if !self.password.is_empty() {
            format!(":{}", escape_data_string(&self.password))
        } else {
            String::new()
        };
        format!("{user}{pass}@")
    }

    pub fn http_url(&self) -> String {
        format!("http://{}{}:{}", self.user_info(), self.http_address.host, self.http_address.port)
    }

    pub fn socks_url(&self) -> String {
        let addr = if self.reuse { &self.http_address } else { &self.socks_address };
        format!("{}://{}{}:{}", self.scheme_normalized(), self.user_info(), addr.host, addr.port)
    }

    pub fn values(&self) -> [String; 4] {
        const UNSET: &str = "未设置";
        if !self.enabled {
            return [UNSET.to_string(), UNSET.to_string(), UNSET.to_string(), "localhost".to_string()];
        }

        let url = |scheme: &str, address: &Endpoint| -> String {
            if !address.is_valid() {
                "待修正".to_string()
            } else {
                let auth = if self.auth { "••••:••••@" } else { "" };
                format!("{}://{}{}:{}", scheme, auth, address.host, address.port)
            }
        };
        let http = if self.http { url("http", &self.http_address) } else { UNSET.to_string() };
        let socks = if self.socks {
            url(&self.scheme, if self.reuse { &self.http_address } else { &self.socks_address })
        } else {
            UNSET.to_string()
        };
        let bypass = if self.bypass.trim().is_empty() {
            UNSET.to_string()
        } else if self.is_bypass_valid() {
            self.bypass.trim().to_string()
        } else {
            "待修正".to_string()
        };
        [http.clone(), http, socks, bypass]
    }
}

// C# overrides ToString() to omit credentials; route Debug through the same masked Display.
impl fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl fmt::Display for ProxyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tf = |b: bool| if b { "True" } else { "False" };
        let has_cred = self.username.encode_utf16().count() + self.password.encode_utf16().count() > 0;
        write!(
            f,
            "ProxyConfig(Enabled={}, Http={}, Socks={}, Auth={}, HasCredentials={}, Theme={})",
            tf(self.enabled), tf(self.http), tf(self.socks), tf(self.auth),
            tf(has_cred), self.theme
        )
    }
}

#[cfg(test)]
mod platform_tests {
    use super::*;

    #[test]
    fn platform_config_check_cs_parity() {
        let original = ProxyConfig::initial();
        let mut edited = original.clone();
        edited.http_address = Endpoint::new("127.0.0.1", "8080");
        assert!(edited.is_valid());
        assert_eq!(edited.values(), [
            "http://127.0.0.1:8080".to_string(),
            "http://127.0.0.1:8080".to_string(),
            "socks5h://127.0.0.1:8080".to_string(),
            "localhost,127.0.0.1".to_string(),
        ]);

        let mut independent = edited.clone();
        independent.reuse = false;
        independent.scheme = "socks5".to_string();
        independent.http = false;
        assert_eq!(independent.values()[2], "socks5://localhost:7890");
        assert_eq!(independent.values()[0], "未设置");
        assert_eq!(independent.socks_url(), "socks5://localhost:7890");

        let mut no_proto = independent.clone();
        no_proto.socks = false;
        assert!(!no_proto.is_valid());

        let mut invalid = independent.clone();
        invalid.http_address = Endpoint::new("http://localhost", "0");
        assert!(invalid.is_valid());
        let mut invalid_reuse = invalid.clone();
        invalid_reuse.reuse = true;
        assert!(!invalid_reuse.is_valid());

        assert!(Endpoint::new("proxy-1.local", "65535").is_valid());
        assert!(!invalid.http_address.is_host_valid());
        assert!(!invalid.http_address.is_port_valid());

        let mut both_invalid = invalid.clone();
        both_invalid.http = true;
        both_invalid.socks_address = Endpoint::new("127.1", "65536");
        assert!(!both_invalid.is_valid());
        assert!(both_invalid.values()[..3].iter().all(|v| v == "待修正"));

        let mut bad_bypass = edited.clone();
        bad_bypass.bypass = "localhost,,example.com".to_string();
        assert!(!bad_bypass.is_valid());

        let mut auth_preview = edited.clone();
        auth_preview.auth = true;
        assert!(auth_preview.values()[..3].iter().all(|x| x.contains("••••:••••@")));

        for port in ["0", "", "-1", "65536", "1a", "1 "] {
            assert!(!Endpoint::new("localhost", port).is_port_valid(), "port {port}");
        }
        for host in ["http://host", "256.0.0.1", "127.1", "a..b", "-host"] {
            assert!(!Endpoint::new(host, "65535").is_host_valid(), "host {host}");
        }

        let mut disabled = edited.clone();
        disabled.enabled = false;
        assert_eq!(disabled.values(), ["未设置", "未设置", "未设置", "localhost"]);
        disabled.enabled = true;
        assert_eq!(disabled, edited);
    }

    #[test]
    fn platform_config_edges_and_lengths() {
        // IPv4 numeric branch: only digits/dots, 4 parts, <=3 UTF-16 units, byte 0..=255.
        assert!(Endpoint::new("0.0.0.0", "1").is_valid());
        assert!(Endpoint::new("001.002.003.004", "0001").is_valid());
        assert!(!Endpoint::new("0001.0.0.1", "80").is_host_valid());
        assert!(!Endpoint::new("1.2.3.", "80").is_host_valid());
        // DNS labels max 63, total <= 253 UTF-16 units, case sensitive ASCII set.
        let label63 = "a".repeat(63);
        let label64 = "a".repeat(64);
        assert!(Endpoint::new(&format!("{label63}.com"), "80").is_host_valid());
        assert!(!Endpoint::new(&format!("{label64}.com"), "80").is_host_valid());
        let h253b = format!("{}.{}.{}.{}", "a".repeat(63), "b".repeat(63), "c".repeat(62), "d".repeat(62));
        assert_eq!(h253b.encode_utf16().count(), 253);
        assert!(Endpoint::new(&h253b, "80").is_host_valid());
        let h254b = format!("{}.{}.{}.{}", "a".repeat(63), "b".repeat(63), "c".repeat(63), "d".repeat(62));
        assert_eq!(h254b.encode_utf16().count(), 254);
        assert!(!Endpoint::new(&h254b, "80").is_host_valid());
        // Non-ASCII host counts UTF-16 units and fails label regex.
        assert!(!Endpoint::new("中文.example", "80").is_host_valid());
        assert!(Endpoint::new("a-b.c-d.io", "65535").is_host_valid());
        assert!(!Endpoint::new("a-.b.com", "80").is_host_valid());

        // SchemeNormalized and Values() use different scheme fields per C#.
        let mut c = ProxyConfig::initial();
        c.scheme = "SOCKS5".to_string();
        assert_eq!(c.scheme_normalized(), "socks5h");
        assert!(c.socks_url().starts_with("socks5h://"));
        assert!(c.values()[2].starts_with("SOCKS5://"));

        // Credentials length limits use UTF-16 code units, and apply even when disabled.
        c.auth = true;
        c.username = "😀".repeat(128); // 256 UTF-16 units
        assert!(c.is_valid());
        c.username.push('a'); // 257
        assert!(!c.is_valid());
        c.username = "u".to_string();
        c.password = "😀".repeat(256); // 512 UTF-16 units
        assert!(c.is_valid());
        c.password.push('p'); // 513
        assert!(!c.is_valid());
        c.enabled = false;
        assert!(!c.is_valid(), "password limit also applies when disabled");
        c.password = "p".repeat(512);
        assert!(c.is_valid(), "length limits ok when disabled and endpoints invalid too");
        c.http_address = Endpoint::new("bad host", "0");
        assert!(c.is_valid());

        // Auth with empty username invalid when enabled, valid userinfo only when non-empty.
        c.enabled = true;
        c.http_address = Endpoint::new("127.0.0.1", "7890");
        c.username = String::new();
        c.password = "secret".to_string();
        assert!(!c.is_valid());
        assert_eq!(c.user_info(), "");

        // Uri.EscapeDataString parity.
        assert_eq!(escape_data_string(" !*'()~"), "%20%21%2A%27%28%29~");
        assert_eq!(escape_data_string("中文:@/"), "%E4%B8%AD%E6%96%87%3A%40%2F");
        assert_eq!(escape_data_string("a b+c"), "a%20b%2Bc");
        c.username = "AuthUser".to_string();
        c.password = "p:@/ 中文".to_string();
        assert_eq!(c.user_info(), "AuthUser:p%3A%40%2F%20%E4%B8%AD%E6%96%87@");
        assert_eq!(c.http_url(), "http://AuthUser:p%3A%40%2F%20%E4%B8%AD%E6%96%87@127.0.0.1:7890");
        c.password.clear();
        assert_eq!(c.user_info(), "AuthUser@");
        assert_eq!(c.to_string().contains("AuthUser"), false);
        assert_eq!(c.to_string().contains("p%3A"), false);

        // Bypass rules.
        for ok in ["", "  ", "localhost, 127.0.0.1", "10.0.0.0/8,*.example.com,*.local:8080,::1", "a-b_c:d/e"] {
            c.bypass = ok.to_string();
            assert!(c.is_bypass_valid(), "bypass should be valid: {ok:?}");
        }
        for bad in ["a,,b", "a, b!", "foo;bar", "localhost\nextra", "[::1]"] {
            c.bypass = bad.to_string();
            assert!(!c.is_bypass_valid(), "bypass should be invalid: {bad:?}");
        }
        c.bypass = "  localhost,127.0.0.1  ".to_string();
        assert_eq!(c.values()[3], "localhost,127.0.0.1");
        c.bypass = "  ".to_string();
        assert_eq!(c.values()[3], "未设置");
        c.bypass = "bad;bypass".to_string();
        assert_eq!(c.values()[3], "待修正");
    }

    #[test]
    fn platform_secret_mask_and_env_value() {
        assert_eq!(SecretMask::mask("http://u:p@host:1"), "http://••••@host:1");
        assert_eq!(SecretMask::mask("socks5h://useronly@host:1080"), "socks5h://••••@host:1080");
        assert_eq!(SecretMask::mask("bareuser:barepass@host:1080"), "••••@host:1080");
        assert_eq!(
            SecretMask::mask("http://host:7890/path?password=pw123&x=1"),
            "http://host:7890/path?password=••••&x=1"
        );
        assert_eq!(SecretMask::mask("localhost,127.0.0.1"), "localhost,127.0.0.1");
        assert_eq!(SecretMask::mask(""), "");
        assert_eq!(SecretMask::mask("@bare"), "••••@bare");
        assert_eq!(SecretMask::mask("http://u:p@host/?token=abc&secret=def&PWD=ghi#frag"),
            "http://••••@host/?token=••••&secret=••••&PWD=••••#frag");
        assert_eq!(SecretMask::mask("http://user@host with space"), "http://••••@host with space");
        assert_eq!(SecretMask::mask("http://user name@host"), "http://user name@host");

        assert_eq!(SecretMask::display_current(&EnvValue::missing()), "未设置");
        assert_eq!(SecretMask::display_current(&EnvValue::of("", EnvValueKind::String)), "（空值）");
        assert_eq!(
            SecretMask::display_current(&EnvValue::of("socks5://u:p@h:1", EnvValueKind::ExpandString)),
            "socks5://••••@h:1"
        );

        assert_eq!(SecretMask::describe_original(&EnvValue::missing()), "恢复原值（未设置 · 将删除）");
        assert_eq!(
            SecretMask::describe_original(&EnvValue::of("", EnvValueKind::ExpandString)),
            "恢复原值（空字符串 · REG_EXPAND_SZ）"
        );
        assert_eq!(
            SecretMask::describe_original(&EnvValue::of("abc", EnvValueKind::String)),
            "恢复原值（REG_SZ · 原值脱敏）"
        );

        let other = EnvValue::with_other_kind(true, "", EnvValueKind::Other, Some("REG_DWORD"));
        assert_eq!(other.kind_label(), "REG_DWORD");
        assert_eq!(EnvValue::of("x", EnvValueKind::Other).kind_label(), "REG_UNKNOWN");
        assert_eq!(EnvValue::with_other_kind(true, "", EnvValueKind::Other, None).kind_label(), "REG_OTHER");
        assert_eq!(format!("{}", EnvValue::of("😀a", EnvValueKind::String)), "EnvValue(Exists=True, Kind=REG_SZ, Length=3)");
        let dbg = format!("{:?}", EnvValue::of("http://user:abc123pw@h", EnvValueKind::String));
        assert!(!dbg.contains("abc123pw") && !dbg.contains("user"));
    }

    #[test]
    fn platform_proxy_config_debug_masks_credentials() {
        #[derive(Debug)]
        struct NestedSnapshot {
            draft: ProxyConfig,
        }

        let mut cfg = ProxyConfig::initial();
        cfg.auth = true;
        cfg.username = "用户张三SecretName".to_string();
        cfg.password = concat!("独特密码", "Marker987654Z").to_string();
        cfg.theme = "dark".to_string();
        let userinfo = cfg.user_info();
        assert!(!userinfo.is_empty());

        let nested = NestedSnapshot { draft: cfg.clone() };
        let nested_dbg = format!("{:?}", nested);
        assert!(nested.draft.auth, "read field to verify non-dead access");
        for rendered in [
            format!("{:?}", cfg),
            format!("{}", cfg),
            format!("{:?}", vec![cfg.clone()]),
            nested_dbg,
        ] {
            assert!(!rendered.contains(&cfg.username), "username leaked: {rendered}");
            assert!(!rendered.contains(&cfg.password), "password leaked: {rendered}");
            assert!(!rendered.contains(&userinfo), "userinfo URL leaked: {rendered}");
            assert!(!rendered.contains("SecretName") && !rendered.contains("Marker987654Z"));
            assert!(rendered.contains("HasCredentials=True"));
        }
        assert_eq!(
            format!("{:?}", cfg),
            "ProxyConfig(Enabled=True, Http=True, Socks=True, Auth=True, HasCredentials=True, Theme=dark)"
        );
        cfg.username.clear();
        cfg.password.clear();
        assert!(format!("{:?}", cfg).contains("HasCredentials=False"));
    }
}
