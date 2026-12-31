//! End-to-end `ProxyTester` integration against the authoritative C# `LoopbackFixture` process + `ProxyTestTargetResolver`.

#[path = "tester_common.rs"]
mod common;

use std::io::Read;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use proxyenv_core::config::Endpoint;
use proxyenv_core::tester::{
    ProxyTestChannel, ProxyTestFailureKind as K, ProxyTestTarget, ProxyTestTargetResolver, ProxyTester,
    TestCancellation,
};
use serde_json::{json, Value};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const ERR_NOT_CONFIGURED: &str = "隔离验证模式未配置本机回环测试端点，已禁止测试以防止误发公网请求。";
const ERR_CFG_OUTSIDE: &str = "隔离回环测试配置必须位于专用临时隔离根目录内，已禁止测试。";
const ERR_FORMAT: &str = "隔离回环测试配置格式无效，已禁止测试。";
const ERR_URL: &str = "隔离回环测试目标必须是本机回环 HTTPS 地址（127.0.0.1 / localhost / ::1），已禁止公网请求。";
const ERR_EXPECTED: &str = "隔离回环测试预期状态码无效，已禁止测试。";
const ERR_CA_PATH: &str = "隔离回环测试缺少测试根证书路径，已禁止测试。";
const ERR_CA_OUTSIDE: &str = "测试根证书必须位于专用临时隔离根目录内，已禁止测试。";
const ERR_CA_MISSING: &str = "测试根证书文件不存在，已禁止测试。";
const ERR_GENERIC: &str = "隔离回环测试端点或证书配置无效（拒绝链接/非本机回环目标），已禁止测试。";

struct ReadyInfo {
    target_port: u16,
    untrusted_target_port: u16,
    http_proxy_port: u16,
    socks_proxy_port: u16,
}

struct Creds {
    u: String,
    p: String,
}

struct FixtureProcess {
    child: Child,
    _dir: common::IsolatedDir,
    base: PathBuf,
    fixture_dir: PathBuf,
    cfg_path: PathBuf,
    pub_ca_der: Vec<u8>,
    ready: ReadyInfo,
    creds: Creds,
}

impl FixtureProcess {
    fn start() -> Self {
        let dir = common::IsolatedDir::new("t3-loop");
        let base = dir.path.clone();
        let fixture_dir = base.join("fixture");
        std::fs::create_dir_all(&fixture_dir).unwrap();
        let cfg_path = base.join("loopback.json");

        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let repo_root = manifest_dir.parent().unwrap().parent().unwrap().to_path_buf();
        let script = repo_root.join("tests").join("Run-LoopbackFixture.cs");
        assert!(script.is_file(), "Run-LoopbackFixture.cs exists at {}", script.display());

        let child = Command::new("dotnet")
            .arg("run")
            .arg("--file")
            .arg(&script)
            .arg("--")
            .arg(&fixture_dir)
            .arg(&cfg_path)
            .current_dir(&fixture_dir)
            .env("DOTNET_CLI_TELEMETRY_OPTOUT", "1")
            .env("DOTNET_NOLOGO", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn dotnet Run-LoopbackFixture.cs");

        let mut runner = Self {
            child,
            _dir: dir,
            base,
            fixture_dir,
            cfg_path,
            pub_ca_der: Vec::new(),
            ready: ReadyInfo { target_port: 0, untrusted_target_port: 0, http_proxy_port: 0, socks_proxy_port: 0 },
            creds: Creds { u: String::new(), p: String::new() },
        };
        runner.wait_ready();
        runner
    }

    fn wait_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(90);
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                panic!("Loopback fixture process exited early with status {status}");
            }
            let ready_p = self.fixture_dir.join("ready.json");
            let creds_p = self.fixture_dir.join("creds.json");
            let ca_p = self.fixture_dir.join("ca.cer");
            if ready_p.is_file() && creds_p.is_file() && ca_p.is_file() && self.cfg_path.is_file() {
                let parsed = (|| -> Option<(ReadyInfo, Creds, Vec<u8>)> {
                    let r: Value = serde_json::from_str(&std::fs::read_to_string(&ready_p).ok()?).ok()?;
                    let c: Value = serde_json::from_str(&std::fs::read_to_string(&creds_p).ok()?).ok()?;
                    let ca = std::fs::read(&ca_p).ok()?;
                    if ca.is_empty() || !self.cfg_path.is_file() {
                        return None;
                    }
                    Some((
                        ReadyInfo {
                            target_port: r.get("targetPort")?.as_u64()? as u16,
                            untrusted_target_port: r.get("untrustedTargetPort")?.as_u64()? as u16,
                            http_proxy_port: r.get("httpProxyPort")?.as_u64()? as u16,
                            socks_proxy_port: r.get("socksProxyPort")?.as_u64()? as u16,
                        },
                        Creds {
                            u: c.get("u")?.as_str()?.to_string(),
                            p: c.get("p")?.as_str()?.to_string(),
                        },
                        ca,
                    ))
                })();
                if let Some((ready, creds, ca)) = parsed {
                    self.ready = ready;
                    self.creds = creds;
                    self.pub_ca_der = ca;
                    return;
                }
            }
            thread::sleep(Duration::from_millis(150));
        }
        panic!("Loopback fixture did not become ready within 90s");
    }

    fn set_control(&self, patch: Value) {
        let mut base = json!({
            "httpRequireAuth": true,
            "httpRejectAuth": false,
            "httpStatusOverride": 0,
            "httpDelayMs": 0,
            "socksAuthMode": "None",
            "socksReplyCodeOverride": -1,
            "socksDelayMs": 0,
            "socksBadVersion": false,
            "targetMode": "Normal204",
            "targetStatusCode": 403,
        });
        if let (Some(bm), Some(pm)) = (base.as_object_mut(), patch.as_object()) {
            for (k, v) in pm {
                bm.insert(k.clone(), v.clone());
            }
        }
        let bytes = serde_json::to_vec(&base).unwrap();
        let control_path = self.fixture_dir.join("control.json");
        common::write_atomic_bytes(&control_path, &bytes);
        let t_c = std::fs::metadata(&control_path)
            .and_then(|m| m.modified())
            .expect("control.json mtime after write");

        // Causal barrier (no blind sleep): fixture's main loop checks control.json BEFORE writing stats.json.
        //   stats write W1 with mtime > t_c  -> iteration A finished WriteAtomic after our control write;
        //   stats write W2 with mtime > m1  -> iteration B ran its top-of-loop control check strictly after W1
        //   (and after a >=50ms Sleep), i.e. strictly after t_c, so ApplyControl definitely applied our file.
        let (m1, _) = self.wait_next_stats_after(Some(t_c), t_c);
        let _ = self.wait_next_stats_after(Some(m1), m1);
    }

    // Open stats.json with FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE (0x7) so our reader NEVER blocks
    // the fixture's atomic MoveFileExW replace (default Rust File::open omits FILE_SHARE_DELETE, causing
    // sharing violations in fixture's WriteAtomic whose catch{} silently skips that stats refresh!).
    // metadata + read happen on the same open handle so mtime and content always belong to the same version.
    fn read_stats_once(&self) -> Option<(SystemTime, Value)> {
        let path = self.fixture_dir.join("stats.json");
        let mut f = std::fs::OpenOptions::new().read(true).share_mode(0x7).open(&path).ok()?;
        let mtime = f.metadata().ok()?.modified().ok()?;
        let mut s = String::new();
        f.read_to_string(&mut s).ok()?;
        let v: Value = serde_json::from_str(&s).ok()?;
        if v.get("targetRequests").and_then(|x| x.as_i64()).is_some() {
            Some((mtime, v))
        } else {
            None
        }
    }

    fn wait_next_stats_after(&self, prev_mtime: Option<SystemTime>, t_floor: SystemTime) -> (SystemTime, Value) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some((mtime, v)) = self.read_stats_once() {
                let after_prev = prev_mtime.map(|m| mtime > m).unwrap_or(true);
                if after_prev && mtime >= t_floor {
                    return (mtime, v);
                }
            }
            thread::sleep(Duration::from_millis(15));
        }
        panic!("timed out waiting for fresh stats.json write (prev_mtime={prev_mtime:?}, floor={t_floor:?})");
    }

    // Causally fresh snapshot: guaranteed to be written by fixture AFTER this call starts (and after any prior
    // completed run() calls), never a stale file from before the action that just finished.
    fn stats(&self) -> Value {
        let t_enter = SystemTime::now();
        let m0 = self.read_stats_once().map(|(m, _)| m);
        self.wait_next_stats_after(m0, t_enter).1
    }
}

impl Drop for FixtureProcess {
    fn drop(&mut self) {
        // 1) Graceful stop via stop.signal (terminates the whole dotnet run + child app cleanly).
        let _ = std::fs::write(self.fixture_dir.join("stop.signal"), b"stop");
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut exited = false;
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(Some(_)) => { exited = true; break; }
                _ => thread::sleep(Duration::from_millis(50)),
            }
        }
        // 2) Fallback kill of process tree if graceful stop did not finish (never leave dotnet children behind).
        if !exited {
            let mut tk = Command::new("taskkill");
            tk.args(["/PID", &self.child.id().to_string(), "/T", "/F"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW);
            let _ = tk.status();
            let _ = self.child.kill();
        }
        // 3) Always reap child handle.
        let _ = self.child.wait();
        // 4) Remove fixture files inside our own isolated dir (IsolatedDir Drop removes the rest).
        let _ = std::fs::remove_dir_all(&self.fixture_dir);
        let _ = std::fs::remove_file(&self.cfg_path);
    }
}

fn ep(host: &str, port: u16) -> Endpoint {
    Endpoint::new(host, &port.to_string())
}

fn stat_i(v: &Value, key: &str) -> i64 {
    v.get(key).and_then(|x| x.as_i64()).unwrap_or(-99999)
}

fn stat_last_i(v: &Value, key: &str) -> i64 {
    v.get(key)
        .and_then(|a| a.as_array())
        .and_then(|arr| arr.last())
        .and_then(|x| x.as_i64())
        .unwrap_or(-99999)
}

fn stat_arr_len(v: &Value, key: &str) -> usize {
    v.get(key).and_then(|a| a.as_array()).map(|a| a.len()).unwrap_or(0)
}

fn stat_arr_strs(v: &Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(|a| a.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

fn expect_err(res: (Option<ProxyTestTarget>, Option<String>), expected: &str) -> String {
    assert!(res.0.is_none(), "expected resolver failure, got target Ok");
    assert_eq!(res.1.as_deref(), Some(expected), "resolver error string mismatch");
    expected.to_string()
}

#[test]
fn resolver_pure_rules_with_os_root_ca() {
    let before = common::real_registry_snapshot();
    let dir = common::IsolatedDir::new("t3-resolver");
    let iso_root = common::isolated_root();
    let sub = dir.path.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let tag = dir.path.file_name().unwrap().to_str().unwrap().to_string();
    let opts = common::iso_options_for(&dir.path, &tag);

    // Use a real Windows root CA public certificate as valid CA material.
    let os_ca = rustls_native_certs::load_native_certs()
        .certs
        .into_iter()
        .next()
        .expect("at least one OS root CA available");
    let ca_file = sub.join("ca.cer");
    std::fs::write(&ca_file, os_ca.as_ref()).unwrap();

    // Production ignores loopback file completely.
    let prod = common::prod_options(&dir.path);
    let cfg = sub.join("loop.json");
    common::write_loopback_json(&cfg, "https://127.0.0.1:443/generate_204", "ca.cer", "\"expectedStatus\":204,\"timeoutMs\":4000");
    let cfg_s = cfg.to_str().unwrap();
    let (pt, pe) = ProxyTestTargetResolver::resolve(&prod, Some(cfg_s), Some(&iso_root));
    assert!(pe.is_none());
    let pt = pt.unwrap();
    assert_eq!(pt.target_url.as_str(), ProxyTestTarget::FIXED_PUBLIC_TARGET_URL);
    assert!(!pt.is_loopback_fixture && pt.test_only_root_ca_der.is_none());
    assert_eq!(pt.expected_status, 204);
    assert_eq!(pt.timeout_ms, 8000);
    assert!(ProxyTester::resolve_proxy_host_for_policy(&pt, &Endpoint::new("8.8.8.8", "1")).is_some());

    // Isolated missing file path / missing file.
    expect_err(ProxyTestTargetResolver::resolve(&opts, None, Some(&iso_root)), ERR_NOT_CONFIGURED);
    expect_err(ProxyTestTargetResolver::resolve(&opts, Some("   "), Some(&iso_root)), ERR_NOT_CONFIGURED);
    let missing_cfg = sub.join("missing.json");
    expect_err(
        ProxyTestTargetResolver::resolve(&opts, missing_cfg.to_str(), Some(&iso_root)),
        ERR_NOT_CONFIGURED,
    );

    // Valid relative CA path inside iso_root; defaults expectedStatus=0->204, timeoutMs<=0->8000.
    let (t, e) = ProxyTestTargetResolver::resolve(&opts, Some(cfg_s), Some(&iso_root));
    assert!(e.is_none());
    let t = t.unwrap();
    assert!(t.is_loopback_fixture && t.test_only_root_ca_der.is_some());
    assert_eq!(t.expected_status, 204);
    assert_eq!(t.timeout_ms, 4000);

    // Non-loopback / non-HTTPS URLs blocked.
    for bad in [
        "https://www.gstatic.com/generate_204",
        "https://example.com/generate_204",
        "http://127.0.0.1:8080/generate_204",
        "https://192.168.1.10/generate_204",
    ] {
        common::write_loopback_json(&cfg, bad, "ca.cer", "");
        expect_err(
            ProxyTestTargetResolver::resolve(&opts, Some(cfg_s), Some(&iso_root)),
            ERR_URL,
        );
    }

    // Loopback IPv6 [::1] allowed by resolver.
    common::write_loopback_json(&cfg, "https://[::1]:8443/generate_204", "ca.cer", "\"expectedStatus\":0,\"timeoutMs\":0");
    let (t6, e6) = ProxyTestTargetResolver::resolve(&opts, Some(cfg_s), Some(&iso_root));
    assert!(e6.is_none(), "got err {e6:?}");
    assert_eq!(t6.unwrap().expected_status, 204);

    // expectedStatus rules.
    common::write_loopback_json(&cfg, "https://127.0.0.1:8443/", "ca.cer", "\"expectedStatus\":99");
    expect_err(ProxyTestTargetResolver::resolve(&opts, Some(cfg_s), Some(&iso_root)), ERR_EXPECTED);
    common::write_loopback_json(&cfg, "https://127.0.0.1:8443/", "ca.cer", "\"expectedStatus\":600");
    expect_err(ProxyTestTargetResolver::resolve(&opts, Some(cfg_s), Some(&iso_root)), ERR_EXPECTED);
    common::write_loopback_json(&cfg, "https://127.0.0.1:8443/", "ca.cer", "\"expectedStatus\":201");
    assert_eq!(ProxyTestTargetResolver::resolve(&opts, Some(cfg_s), Some(&iso_root)).0.unwrap().expected_status, 201);

    // timeoutMs clamp/default rules.
    for (val, want) in [("\"timeoutMs\":-1", 8000u64), ("\"timeoutMs\":50", 200), ("\"timeoutMs\":99999", 30000), ("\"timeoutMs\":1234", 1234)] {
        common::write_loopback_json(&cfg, "https://127.0.0.1:8443/", "ca.cer", val);
        assert_eq!(ProxyTestTargetResolver::resolve(&opts, Some(cfg_s), Some(&iso_root)).0.unwrap().timeout_ms, want, "{val}");
    }

    // Config outside iso_root, and `..` escape from inside.
    let outside_cfg = dir.path.join("outside.json");
    std::fs::write(&outside_cfg, "{\"targetUrl\":\"https://127.0.0.1/\"}").unwrap();
    expect_err(
        ProxyTestTargetResolver::resolve(&opts, outside_cfg.to_str(), Some(&sub)),
        ERR_CFG_OUTSIDE,
    );
    let dotdot = format!("{}\\..\\..\\..\\..\\escape.json", sub.to_str().unwrap());
    expect_err(ProxyTestTargetResolver::resolve(&opts, Some(&dotdot), Some(&iso_root)), ERR_CFG_OUTSIDE);

    // CA missing / outside / missing file.
    std::fs::write(&cfg, b"{\"targetUrl\":\"https://127.0.0.1:8443/\"}").unwrap();
    expect_err(ProxyTestTargetResolver::resolve(&opts, Some(cfg_s), Some(&iso_root)), ERR_CA_PATH);
    common::write_loopback_json(&cfg, "https://127.0.0.1:8443/", "missing-ca.cer", "");
    expect_err(ProxyTestTargetResolver::resolve(&opts, Some(cfg_s), Some(&iso_root)), ERR_CA_MISSING);
    common::write_loopback_json(&cfg, "https://127.0.0.1:8443/", &iso_root.parent().unwrap().join("outside-ca.cer").to_string_lossy(), "");
    expect_err(ProxyTestTargetResolver::resolve(&opts, Some(cfg_s), Some(&iso_root)), ERR_CA_OUTSIDE);

    // Bad cert bytes -> generic error.
    std::fs::write(sub.join("bad.cer"), b"not a certificate at all").unwrap();
    common::write_loopback_json(&cfg, "https://127.0.0.1:8443/", "bad.cer", "");
    expect_err(ProxyTestTargetResolver::resolve(&opts, Some(cfg_s), Some(&iso_root)), ERR_GENERIC);

    // Hard-linked config file (NumberOfLinks > 1) rejected by FileSafety.
    let hl_orig = sub.join("hl-orig.json");
    let hl_link = sub.join("hl-link.json");
    common::write_loopback_json(&hl_orig, "https://127.0.0.1:8443/", "ca.cer", "");
    std::fs::hard_link(&hl_orig, &hl_link).expect("create hard link for FileSafety test");
    expect_err(
        ProxyTestTargetResolver::resolve(&opts, hl_link.to_str(), Some(&iso_root)),
        ERR_GENERIC,
    );

    // Invalid JSON / wrong JSON types / null root.
    std::fs::write(&cfg, b"{\"targetUrl\":123}").unwrap();
    expect_err(ProxyTestTargetResolver::resolve(&opts, Some(cfg_s), Some(&iso_root)), ERR_GENERIC);
    std::fs::write(&cfg, b"null").unwrap();
    expect_err(ProxyTestTargetResolver::resolve(&opts, Some(cfg_s), Some(&iso_root)), ERR_FORMAT);
    std::fs::write(&cfg, b"{\"targetUrl\":\"\"}").unwrap();
    expect_err(ProxyTestTargetResolver::resolve(&opts, Some(cfg_s), Some(&iso_root)), ERR_FORMAT);

    common::assert_real_registry_unchanged(&before);
}

#[test]
fn loopback_fixture_full_integration() {
    let before = common::real_registry_snapshot();
    let fx = FixtureProcess::start();
    let tester = ProxyTester::new();
    let cancel = TestCancellation::new();

    let cfg_s = fx.cfg_path.to_str().unwrap();
    // Use default isolated root (<TEMP>\ProxyEnv2.IsolatedTests) via isolated_root_override = None.
    let tag = fx.base.file_name().unwrap().to_str().unwrap().to_string();
    let opts = common::iso_options_for(&fx.base, &tag);

    let (resolved_t, resolved_err) = ProxyTestTargetResolver::resolve(&opts, Some(cfg_s), None);
    assert!(resolved_err.is_none(), "resolver err: {resolved_err:?}");
    let fixture_target = resolved_t.expect("fixture loopback target resolved");
    assert!(fixture_target.is_loopback_fixture);
    assert_eq!(fixture_target.expected_status, 204);
    assert_eq!(fixture_target.timeout_ms, 6000); // written by Run-LoopbackFixture.cs

    let target_ip = common::loopback_target("127.0.0.1", fx.ready.target_port, Some(fx.pub_ca_der.clone()), 8000);
    let target_localhost = common::loopback_target("localhost", fx.ready.target_port, Some(fx.pub_ca_der.clone()), 8000);

    let http_ok = common::http_draft("127.0.0.1", fx.ready.http_proxy_port, true, &fx.creds.u, &fx.creds.p);
    let socks_base = common::socks_draft("127.0.0.1", fx.ready.socks_proxy_port, "socks5h", false, "", "");

    // --- Group 1: HTTP CONNECT + HTTPS target with Basic auth, only enabled channels tested ---
    fx.set_control(json!({}));
    let s_before = fx.stats();
    assert!(ProxyTester::can_run_test(&http_ok));
    let r = tester.run(&http_ok, &fixture_target, &cancel);
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].channel, ProxyTestChannel::Http);
    assert!(r[0].success && r[0].failure_kind.is_none(), "HTTP failed: {}", r[0].summary);
    assert_eq!(r[0].summary, format!("通过 · {} ms", r[0].latency_ms));
    let s_after = fx.stats();
    assert_eq!(stat_i(&s_after, "httpTunnels") - stat_i(&s_before, "httpTunnels"), 1, "one HTTP tunnel");
    assert_eq!(stat_i(&s_after, "targetRequests") - stat_i(&s_before, "targetRequests"), 1, "one target request");
    assert_eq!(stat_i(&s_after, "targetSawProxyAuth") - stat_i(&s_before, "targetSawProxyAuth"), 0, "proxy auth never leaked inside TLS to target");
    assert_eq!(stat_i(&s_after, "socksAccepted") - stat_i(&s_before, "socksAccepted"), 0, "disabled SOCKS proxy untouched");

    // Also pass with resolved target_url (localhost) over HTTP.
    let r_loc = tester.run(&http_ok, &fixture_target, &cancel);
    assert!(r_loc[0].success, "HTTP via resolved localhost target failed: {}", r_loc[0].summary);

    println!("[PASS] loopback 1. HTTP CONNECT happy path + only enabled channels (latency {} ms)", r[0].latency_ms);

    // --- Group 2: HTTP auth failures (407 / wrong password / missing auth / always reject) ---
    let s_before = fx.stats();
    let mut wrong = http_ok.clone();
    wrong.password = "WrongPass_987654".to_string();
    let r1 = tester.run(&wrong, &fixture_target, &cancel)[0].clone();
    assert_eq!(r1.failure_kind, Some(K::AuthFailed));
    assert!(r1.summary.contains("407") && r1.summary.contains("认证失败"));
    assert!(!r1.summary.contains("WrongPass_987654") && !r1.summary.contains(&fx.creds.u));
    assert!(!r1.summary.contains(&fx.creds.p));

    let mut no_auth = http_ok.clone();
    no_auth.auth = false;
    no_auth.username.clear();
    no_auth.password.clear();
    let r2 = tester.run(&no_auth, &fixture_target, &cancel)[0].clone();
    assert_eq!(r2.failure_kind, Some(K::AuthFailed));

    fx.set_control(json!({ "httpRejectAuth": true }));
    let r3 = tester.run(&http_ok, &fixture_target, &cancel)[0].clone();
    assert_eq!(r3.failure_kind, Some(K::AuthFailed));
    let s_after = fx.stats();
    assert_eq!(stat_i(&s_after, "targetRequests") - stat_i(&s_before, "targetRequests"), 0,
        "auth failures never reach target (before={} after={} kinds={:?})",
        stat_i(&s_before, "targetRequests"), stat_i(&s_after, "targetRequests"),
        [r1.failure_kind, r2.failure_kind, r3.failure_kind]);
    println!("[PASS] loopback 2. HTTP auth failures (wrong/missing/always-reject -> AuthFailed, no secret leak)");

    // --- Group 3: HTTP connect failure / 502 / timeout / cancel / no direct fallback / redirect & status rules ---
    fx.set_control(json!({ "httpRequireAuth": false }));
    {
        let held_closed = common::HeldClosedPort::new();
        let closed = held_closed.port();
        let s_before = fx.stats();
        let d_closed = common::http_draft("127.0.0.1", closed, false, "", "");
        let r_closed = tester.run(&d_closed, &fixture_target, &cancel)[0].clone();
        assert_eq!(r_closed.failure_kind, Some(K::ConnectFailed),
            "closed proxy: kind={:?} summary={} latency_ms={} target_timeout_ms={} proxy_port={closed}",
            r_closed.failure_kind, r_closed.summary, r_closed.latency_ms, fixture_target.timeout_ms);
        assert!(r_closed.summary.starts_with("连接失败"), "closed proxy summary={}", r_closed.summary);
        let s_after = fx.stats();
        assert_eq!(stat_i(&s_after, "targetRequests") - stat_i(&s_before, "targetRequests"), 0,
            "no direct fallback on closed proxy (before={} after={})", stat_i(&s_before, "targetRequests"), stat_i(&s_after, "targetRequests"));
    }

    fx.set_control(json!({ "httpRequireAuth": false, "httpStatusOverride": 502 }));
    let s_before_502 = fx.stats();
    let r_502 = tester.run(&no_auth, &fixture_target, &cancel)[0].clone();
    assert_eq!(r_502.failure_kind, Some(K::ConnectFailed),
        "502 CONNECT rejection: kind={:?} summary={} latency_ms={} timeout_ms={} proxy_port={}",
        r_502.failure_kind, r_502.summary, r_502.latency_ms, fixture_target.timeout_ms, fx.ready.http_proxy_port);
    assert_eq!(r_502.summary, "连接失败（HTTP 代理拒绝建立隧道，状态码 502）", "502 summary mismatch: {}", r_502.summary);
    let s_after_502 = fx.stats();
    assert_eq!(stat_i(&s_after_502, "targetRequests") - stat_i(&s_before_502, "targetRequests"), 0,
        "no direct contact on 502 (before={} after={})", stat_i(&s_before_502, "targetRequests"), stat_i(&s_after_502, "targetRequests"));

    fx.set_control(json!({ "httpRequireAuth": false, "httpDelayMs": 10000 }));
    let mut t_short = target_ip.clone();
    t_short.timeout_ms = 600;
    let sw = Instant::now();
    let r_to = tester.run(&no_auth, &t_short, &cancel)[0].clone();
    let wall_to = sw.elapsed().as_millis();
    assert_eq!(r_to.failure_kind, Some(K::Timeout),
        "HTTP timeout: kind={:?} summary={} latency_ms={} timeout_ms={}", r_to.failure_kind, r_to.summary, r_to.latency_ms, t_short.timeout_ms);
    assert!(r_to.summary.contains("超时"));
    assert!(wall_to < 4000, "HTTP timeout honored promptly: {wall_to} ms");

    let user_cancel = TestCancellation::new();
    let bg_cancel = user_cancel.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(150));
        bg_cancel.cancel();
    });
    let sw_c = Instant::now();
    let r_uc = tester.run(&no_auth, &target_ip, &user_cancel)[0].clone();
    assert_eq!(r_uc.failure_kind, Some(K::Cancelled),
        "HTTP user cancel: kind={:?} summary={} latency_ms={}", r_uc.failure_kind, r_uc.summary, r_uc.latency_ms);
    assert_eq!(r_uc.summary, "已取消");
    assert!(sw_c.elapsed().as_millis() < 3000);

    // Pre-cancelled -> zero network.
    let pre_before = fx.stats();
    let accepted_before = stat_i(&pre_before, "httpAccepted");
    let pre_cancel = TestCancellation::new();
    pre_cancel.cancel();
    let r_pre = tester.run(&http_ok, &fixture_target, &pre_cancel);
    assert!(r_pre.is_empty());
    let pre_after = fx.stats();
    assert_eq!(stat_i(&pre_after, "httpAccepted"), accepted_before, "pre-cancelled makes zero connections");

    // Redirect 302 not followed.
    fx.set_control(json!({ "httpRequireAuth": false, "httpDelayMs": 0, "targetMode": "Redirect" }));
    let s_before = fx.stats();
    let r_redir = tester.run(&no_auth, &fixture_target, &cancel)[0].clone();
    assert!(!r_redir.success && r_redir.failure_kind == Some(K::TargetFailed));
    assert!(r_redir.summary.contains("302") && r_redir.summary.contains("未跟随"), "{}", r_redir.summary);
    let s_after = fx.stats();
    assert_eq!(stat_i(&s_after, "targetEscapes") - stat_i(&s_before, "targetEscapes"), 0, "redirect /escape never requested");
    assert_eq!(stat_i(&s_after, "targetRequests") - stat_i(&s_before, "targetRequests"), 1);

    // Custom status 403 -> TargetFailed (not proxy AuthFailed).
    fx.set_control(json!({ "httpRequireAuth": false, "targetMode": "CustomStatus", "targetStatusCode": 403 }));
    let r_403 = tester.run(&no_auth, &fixture_target, &cancel)[0].clone();
    assert_eq!(r_403.failure_kind, Some(K::TargetFailed));
    assert!(r_403.summary.contains("403"), "{}", r_403.summary);

    // CloseImmediately -> TargetFailed.
    fx.set_control(json!({ "httpRequireAuth": false, "targetMode": "CloseImmediately" }));
    let r_close = tester.run(&no_auth, &fixture_target, &cancel)[0].clone();
    assert!(!r_close.success && r_close.failure_kind == Some(K::TargetFailed), "got {:?}", r_close.failure_kind);
    println!("[PASS] loopback 3. HTTP connect/502/timeout/cancel/redirect/non-204/close rules");

    // --- Group 4: TLS platform trust vs CustomRootTrust + policy guards ---
    fx.set_control(json!({ "httpRequireAuth": false }));
    let prod_tls_target = ProxyTestTarget {
        target_url: url::Url::parse(&format!("https://127.0.0.1:{}/generate_204", fx.ready.target_port)).unwrap(),
        expected_status: 204,
        test_only_root_ca_der: None,
        is_loopback_fixture: false,
        timeout_ms: 5000,
    };
    let s_before = fx.stats();
    let r_tls_os = tester.run(&no_auth, &prod_tls_target, &cancel)[0].clone();
    assert_eq!(r_tls_os.failure_kind, Some(K::TlsFailed), "OS trust must reject fixture CA: {}", r_tls_os.summary);
    assert!(r_tls_os.summary.contains("TLS"));
    assert_eq!(stat_i(&fx.stats(), "targetRequests") - stat_i(&s_before, "targetRequests"), 0, "no HTTPS request sent when TLS fails");

    // CustomRootTrust rejects server cert signed by a different CA (untrusted target port).
    let untrusted_target = common::loopback_target("127.0.0.1", fx.ready.untrusted_target_port, Some(fx.pub_ca_der.clone()), 5000);
    let r_wrong_ca = tester.run(&no_auth, &untrusted_target, &cancel)[0].clone();
    assert_eq!(r_wrong_ca.failure_kind, Some(K::TlsFailed), "untrusted CA rejected: {}", r_wrong_ca.summary);

    // Policy guard: custom CA + public target, or non-fixture + custom CA -> InvalidConfig with zero HTTP connections.
    let guard_s_before = fx.stats();
    let http_before = stat_i(&guard_s_before, "httpAccepted");
    let mut g1 = fixture_target.clone();
    g1.target_url = url::Url::parse("https://www.gstatic.com/generate_204").unwrap();
    g1.is_loopback_fixture = false; // non-fixture with custom CA also forbidden
    assert_eq!(tester.run(&http_ok, &g1, &cancel)[0].failure_kind, Some(K::InvalidConfig));
    let mut g2 = fixture_target.clone();
    g2.is_loopback_fixture = false;
    assert_eq!(tester.run(&http_ok, &g2, &cancel)[0].failure_kind, Some(K::InvalidConfig));
    assert_eq!(stat_i(&fx.stats(), "httpAccepted"), http_before, "policy guard made zero network attempts (http_before={http_before})");
    println!("[PASS] loopback 4. TLS strict OS trust vs CustomRootTrust chain check + custom CA policy guards");

    // --- Group 5: SOCKS5 local vs SOCKS5h proxy DNS (ATYP 1 vs 3) + Reuse HTTP address ---
    fx.set_control(json!({ "socksAuthMode": "None", "httpRequireAuth": false }));
    let s_before = fx.stats();
    let r_s5 = tester.run(&common::socks_draft("127.0.0.1", fx.ready.socks_proxy_port, "socks5", false, "", ""), &target_localhost, &cancel);
    assert!(r_s5[0].success, "socks5 local failed: {}", r_s5[0].summary);
    let s_mid = fx.stats();
    assert_eq!(stat_last_i(&s_mid, "socksAtyps"), 1, "socks5 sends IPv4 ATYP=1");
    assert_eq!(stat_arr_len(&s_mid, "socksDomains") - stat_arr_len(&s_before, "socksDomains"), 0, "socks5 sent no domain string");
    assert_eq!(stat_i(&s_mid, "socksRemoteDns") - stat_i(&s_before, "socksRemoteDns"), 0);

    let r_s5h = tester.run(&common::socks_draft("127.0.0.1", fx.ready.socks_proxy_port, "socks5h", false, "", ""), &target_localhost, &cancel);
    assert!(r_s5h[0].success, "socks5h failed: {}", r_s5h[0].summary);
    let s_mid2 = fx.stats();
    assert_eq!(stat_last_i(&s_mid2, "socksAtyps"), 3, "socks5h sends ATYP=3 domain");
    assert_eq!(stat_arr_strs(&s_mid2, "socksDomains").last().map(String::as_str), Some("localhost"));
    assert_eq!(stat_i(&s_mid2, "socksRemoteDns") - stat_i(&s_mid, "socksRemoteDns"), 1);

    // socks5h with IP literal target sends ATYP=1.
    let r_ip = tester.run(&common::socks_draft("127.0.0.1", fx.ready.socks_proxy_port, "socks5h", false, "", ""), &target_ip, &cancel);
    assert!(r_ip[0].success);
    let s_ip = fx.stats();
    assert_eq!(stat_last_i(&s_ip, "socksAtyps"), 1, "socks5h IP literal last atyp, all atyps={:?}", s_ip.get("socksAtyps"));

    // Reuse=true uses HttpAddress for SOCKS endpoint.
    let mut reuse_d = socks_base.clone();
    reuse_d.reuse = true;
    reuse_d.http_address = ep("127.0.0.1", fx.ready.socks_proxy_port);
    reuse_d.socks_address = Endpoint::new("127.0.0.1", "9"); // unused when reuse=true
    assert!(ProxyTester::can_run_test(&reuse_d));
    let r_reuse = tester.run(&reuse_d, &target_ip, &cancel);
    assert!(r_reuse[0].success, "reuse SOCKS failed: {}", r_reuse[0].summary);
    assert_eq!(stat_i(&fx.stats(), "httpAccepted") - stat_i(&s_before, "httpAccepted"), 0, "SOCKS tests never touched HTTP proxy");
    println!("[PASS] loopback 5. SOCKS5 vs SOCKS5h DNS/ATYP semantics + Reuse endpoint");

    // --- Group 6 & 10: SOCKS auth modes + strict negotiation against real fixture ---
    fx.set_control(json!({ "socksAuthMode": "UserPass" }));
    let mut s_auth = common::socks_draft("127.0.0.1", fx.ready.socks_proxy_port, "socks5h", true, &fx.creds.u, &fx.creds.p);
    let s_before = fx.stats();
    let r_ok = tester.run(&s_auth, &target_localhost, &cancel)[0].clone();
    assert!(r_ok.success, "SOCKS auth ok failed: {}", r_ok.summary);
    assert!(stat_i(&fx.stats(), "socksAuthOk") > stat_i(&s_before, "socksAuthOk"));

    s_auth.password = "Wrong_12345".to_string();
    let r_bad = tester.run(&s_auth, &target_localhost, &cancel)[0].clone();
    assert_eq!(r_bad.failure_kind, Some(K::AuthFailed));
    assert!(r_bad.summary.contains("认证失败"));
    assert!(!r_bad.summary.contains("Wrong_12345") && !r_bad.summary.contains(&fx.creds.u));
    s_auth.password = fx.creds.p.clone();

    let s_noauth = socks_base.clone();
    let r_noauth = tester.run(&s_noauth, &target_localhost, &cancel)[0].clone();
    assert_eq!(r_noauth.failure_kind, Some(K::AuthFailed));
    assert!(r_noauth.summary.contains("未启用认证"), "{}", r_noauth.summary);

    fx.set_control(json!({ "socksAuthMode": "None" }));
    let r_srv_none = tester.run(&s_auth, &target_localhost, &cancel)[0].clone();
    assert_eq!(r_srv_none.failure_kind, Some(K::AuthFailed));
    assert!(r_srv_none.summary.contains("不接受"), "{}", r_srv_none.summary);

    fx.set_control(json!({ "socksAuthMode": "RejectPassword" }));
    let r_rej = tester.run(&s_auth, &target_localhost, &cancel)[0].clone();
    assert_eq!(r_rej.failure_kind, Some(K::AuthFailed));
    println!("[PASS] loopback 6/10. SOCKS auth modes + strict method negotiation against real fixture");

    // --- Group 7: SOCKS connect failures / protocol errors / timeout / cancel / channel independence ---
    fx.set_control(json!({ "socksAuthMode": "None" }));
    {
        let held_closed_s = common::HeldClosedPort::new();
        let d_closed_s = common::socks_draft("127.0.0.1", held_closed_s.port(), "socks5h", false, "", "");
        let rcs = tester.run(&d_closed_s, &target_ip, &cancel)[0].clone();
        assert_eq!(rcs.failure_kind, Some(K::ConnectFailed),
            "closed SOCKS proxy: kind={:?} summary={} latency_ms={} timeout_ms={} port={}",
            rcs.failure_kind, rcs.summary, rcs.latency_ms, target_ip.timeout_ms, held_closed_s.port());
        assert!(rcs.summary.starts_with("连接失败"));
    }

    fx.set_control(json!({ "socksReplyCodeOverride": 5 }));
    let r5 = tester.run(&socks_base, &target_ip, &cancel)[0].clone();
    assert_eq!(r5.failure_kind, Some(K::ConnectFailed), "rep=5: {:?}", r5);

    fx.set_control(json!({ "socksReplyCodeOverride": 8 }));
    let r8 = tester.run(&socks_base, &target_ip, &cancel)[0].clone();
    assert_eq!(r8.failure_kind, Some(K::ProtocolFailed), "rep=8: {:?}", r8);

    fx.set_control(json!({ "socksReplyCodeOverride": -1, "socksBadVersion": true }));
    let rv = tester.run(&socks_base, &target_ip, &cancel)[0].clone();
    assert_eq!(rv.failure_kind, Some(K::ProtocolFailed), "socksBadVersion: {:?}", rv);

    fx.set_control(json!({ "socksBadVersion": false, "socksDelayMs": 10000 }));
    let mut t600 = target_ip.clone();
    t600.timeout_ms = 600;
    let rts = tester.run(&socks_base, &t600, &cancel)[0].clone();
    assert_eq!(rts.failure_kind, Some(K::Timeout), "SOCKS timeout: {:?}", rts);

    fx.set_control(json!({ "socksDelayMs": 0, "socksAuthMode": "HangGreeting" }));
    let user_cancel_s = TestCancellation::new();
    let bg_cancel_s = user_cancel_s.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(150));
        bg_cancel_s.cancel();
    });
    let rcs_user = tester.run(&socks_base, &target_ip, &user_cancel_s)[0].clone();
    assert_eq!(rcs_user.failure_kind, Some(K::Cancelled));
    assert_eq!(rcs_user.summary, "已取消");

    // Both channels enabled in parallel: HTTP passes while SOCKS fails on its own auth policy; results ordered [Http, Socks].
    fx.set_control(json!({ "httpRequireAuth": true, "socksAuthMode": "None" }));
    let mut both = common::http_draft("127.0.0.1", fx.ready.http_proxy_port, true, &fx.creds.u, &fx.creds.p);
    both.socks = true;
    both.reuse = false;
    both.scheme = "socks5h".to_string();
    both.socks_address = ep("127.0.0.1", fx.ready.socks_proxy_port);
    let r_both = tester.run(&both, &fixture_target, &cancel);
    assert_eq!(r_both.len(), 2);
    assert_eq!(r_both[0].channel, ProxyTestChannel::Http);
    assert_eq!(r_both[1].channel, ProxyTestChannel::Socks);
    assert!(r_both[0].success, "HTTP channel should pass independently: {}", r_both[0].summary);
    assert!(!r_both[1].success && r_both[1].failure_kind == Some(K::AuthFailed), "SOCKS channel failed independently: {:?}", r_both[1].failure_kind);

    // Reverse independence: HTTP fails on closed proxy port, SOCKS succeeds (draft proxy addresses used per channel).
    fx.set_control(json!({ "httpRequireAuth": false, "socksAuthMode": "None" }));
    both.auth = false;
    {
        let hc_both = common::HeldClosedPort::new();
        both.http_address = ep("127.0.0.1", hc_both.port());
        let r_both2 = tester.run(&both, &fixture_target, &cancel);
        assert_eq!(r_both2[0].failure_kind, Some(K::ConnectFailed),
            "reverse independence HTTP closed: kind={:?} summary={} latency={} timeout_ms={} port={}",
            r_both2[0].failure_kind, r_both2[0].summary, r_both2[0].latency_ms, fixture_target.timeout_ms, hc_both.port());
        assert!(r_both2[1].success, "SOCKS passes while HTTP fails independently: {}", r_both2[1].summary);
    }
    println!("[PASS] loopback 7. SOCKS failures/timeout/cancel + HTTP/SOCKS parallel independence & ordering");

    // --- Group 8: draft snapshot only — editing draft without applying changes which proxy is used ---
    // Draft pointing at working draft proxy while `http_address` differs from any saved config (tester never reads files/env).
    let mut edited = http_ok.clone();
    edited.auth = false;
    fx.set_control(json!({ "httpRequireAuth": false }));
    assert!(tester.run(&edited, &fixture_target, &cancel)[0].success);
    {
        let hc_ed = common::HeldClosedPort::new();
        edited.http_address = ep("127.0.0.1", hc_ed.port());
        let r_ed = tester.run(&edited, &fixture_target, &cancel)[0].clone();
        assert_eq!(r_ed.failure_kind, Some(K::ConnectFailed),
            "draft closed port: kind={:?} summary={} latency={} port={}", r_ed.failure_kind, r_ed.summary, r_ed.latency_ms, hc_ed.port());
    }
    assert!(!fx.base.join("config.json").exists() && !fx.base.join("state.json").exists(), "tester never writes config.json/state.json");
    println!("[PASS] loopback 8. Reads draft snapshot only; zero config/env side effects");

    // --- Group 9: resolver on fixture files (outside CA, outside cfg, PEM CA) ---
    // PEM CA inside isolated base: base64 PEM of fixture public CA works too and authenticates TLS.
    use base64::Engine as _;
    let pem_body = base64::engine::general_purpose::STANDARD.encode(&fx.pub_ca_der);
    let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
    for chunk in pem_body.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(chunk).unwrap());
        pem.push('\n');
    }
    pem.push_str("-----END CERTIFICATE-----\n");
    let pem_path = fx.base.join("ca.pem");
    std::fs::write(&pem_path, pem.as_bytes()).unwrap();
    let pem_cfg = fx.base.join("pem-loop.json");
    common::write_loopback_json(&pem_cfg, &format!("https://localhost:{}/generate_204", fx.ready.target_port), "ca.pem", "\"expectedStatus\":204,\"timeoutMs\":5000");
    let (pt_pem, pe_pem) = ProxyTestTargetResolver::resolve(&opts, pem_cfg.to_str(), None);
    assert!(pe_pem.is_none() && pt_pem.is_some(), "PEM resolver failed: {pe_pem:?}");
    assert_eq!(pt_pem.as_ref().unwrap().test_only_root_ca_der.as_deref(), Some(fx.pub_ca_der.as_slice()));
    assert!(tester.run(&no_auth, &pt_pem.unwrap(), &cancel)[0].success, "PEM-resolved target passes TLS CustomRootTrust");

    // Outer isolated_root_override enforcement: cfg is under base, override is sub-sub dir -> cfg outside override root.
    let narrow_root = fx.base.join("narrow-root");
    std::fs::create_dir_all(&narrow_root).unwrap();
    expect_err(
        ProxyTestTargetResolver::resolve(&opts, Some(cfg_s), Some(&narrow_root)),
        ERR_CFG_OUTSIDE,
    );
    println!("[PASS] loopback 9. Resolver against fixture CA (DER + PEM) & containment");

    // --- Group 11: non-loopback proxy endpoints blocked per-channel before network; localhost explicit mapping works ---
    let bad_host = "192.0.2.1"; // non-loopback TEST-NET-1 (policy blocks before any packet, zero network)
    let mut mixed = common::http_draft(bad_host, fx.ready.http_proxy_port, false, "", "");
    mixed.socks = true;
    mixed.reuse = false;
    mixed.socks_address = ep("127.0.0.1", fx.ready.socks_proxy_port);
    mixed.scheme = "socks5h".to_string();
    fx.set_control(json!({ "httpRequireAuth": false, "socksAuthMode": "None" }));
    let s_before = fx.stats();
    let r_mix = tester.run(&mixed, &fixture_target, &cancel);
    assert_eq!(r_mix.len(), 2);
    assert_eq!(r_mix[0].failure_kind, Some(K::InvalidConfig));
    assert!(r_mix[0].summary.contains("回环代理") && r_mix[0].summary.contains("已阻止"));
    assert!(r_mix[1].success, "loopback SOCKS channel still runs while HTTP proxy blocked");
    let s_after = fx.stats();
    assert_eq!(stat_i(&s_after, "httpAccepted") - stat_i(&s_before, "httpAccepted"), 0, "blocked non-loopback HTTP proxy made zero connections");
    assert_eq!(stat_i(&s_after, "socksTunnels") - stat_i(&s_before, "socksTunnels"), 1, "loopback SOCKS tunnel actually opened");

    // Exact localhost proxy host maps to 127.0.0.1 and succeeds against fixture HTTP listener.
    let mut lh_d = no_auth.clone();
    lh_d.http_address = ep("localhost", fx.ready.http_proxy_port);
    let r_lh = tester.run(&lh_d, &target_ip, &cancel);
    assert!(r_lh[0].success, "localhost proxy host mapped to 127.0.0.1: {}", r_lh[0].summary);

    // IPv6 ::1 passes policy (fails later at validation/connect, never with loopback policy message).
    let mut v6_d = no_auth.clone();
    v6_d.http_address = ep("::1", fx.ready.http_proxy_port);
    let r_v6 = tester.run(&v6_d, &target_ip, &cancel);
    assert!(!r_v6[0].summary.contains("回环代理"), "::1 accepted by loopback policy: {}", r_v6[0].summary);
    println!("[PASS] loopback 11. Non-loopback proxy blocked with zero packets while other channel passes; localhost mapping");

    common::assert_real_registry_unchanged(&before);
    // `fx` dropped here -> stop.signal + child.wait() + directory cleanup.
}
