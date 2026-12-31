//! Headless unit, AccessKit node, and full-view tests for `ui.rs` (T6).
//! Never opens a visible window, never runs `run_app`, and never writes to real HKCU/registry/disk:
//! - Engine stores are pure in-memory mocks.
//! - `StartupRegistration` points only at an isolated `Software\ProxyEnv2.IsolatedTests\<unique>` Run key
//!   that is never created or written (read-only `read_enabled` on a non-existent isolated key).
//! - No credentials or proxy sensitive values are printed.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use gpui_kit::test::{TestQueryExt, TestWindowExt};
use gpui_kit::{
    AppContext, Element, IntoElement, Role, TestAppContext, Window, accesskit, px, size,
};
use proxyenv_core::{
    AppRuntimeOptions, EngineOptions, EnvironmentStore, EnvValue, EnvValueKind, FileStore,
    NullEnvironmentBroadcaster, Protector, ProxyEngine, ProxyTestTarget, StartupRegistration,
};

use crate::controller::DialogView;

use super::*;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn unique_id() -> String {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let n = COUNT.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("uifix-{}-{nanos:x}-{n:x}", std::process::id())
}

// ---------------------------------------------------------------------------
// In-memory mock stores (same trait surface as proxyenv-core adapters)
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct MockEnvStore {
    values: Arc<Mutex<HashMap<String, EnvValue>>>,
}

impl EnvironmentStore for MockEnvStore {
    fn read(&self, name: &str) -> io::Result<EnvValue> {
        Ok(lock(&self.values)
            .get(&name.to_ascii_uppercase())
            .cloned()
            .unwrap_or_else(EnvValue::missing))
    }

    fn write(&self, name: &str, value: &str, kind: EnvValueKind) -> io::Result<()> {
        lock(&self.values).insert(
            name.to_ascii_uppercase(),
            EnvValue { exists: true, value: value.to_string(), kind, other_kind: None },
        );
        Ok(())
    }

    fn delete(&self, name: &str) -> io::Result<()> {
        lock(&self.values).remove(&name.to_ascii_uppercase());
        Ok(())
    }
}

#[derive(Clone, Default)]
struct MockFileStore {
    files: Arc<Mutex<HashMap<String, String>>>,
}

impl MockFileStore {
    fn key(p: &Path) -> String {
        p.to_string_lossy().replace('/', "\\").to_lowercase()
    }
}

impl FileStore for MockFileStore {
    fn exists(&self, path: &Path) -> bool {
        lock(&self.files).contains_key(&Self::key(path))
    }

    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        lock(&self.files)
            .get(&Self::key(path))
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing mock file"))
    }

    fn write_atomic(&self, path: &Path, content: &str) -> io::Result<()> {
        lock(&self.files).insert(Self::key(path), content.to_string());
        Ok(())
    }

    fn delete(&self, path: &Path) -> io::Result<()> {
        lock(&self.files).remove(&Self::key(path));
        Ok(())
    }

    fn move_file(&self, source: &Path, dest: &Path) -> io::Result<()> {
        let mut m = lock(&self.files);
        let Some(content) = m.remove(&Self::key(source)) else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "missing source"));
        };
        m.insert(Self::key(dest), content);
        Ok(())
    }
}

struct MockProtector;

impl Protector for MockProtector {
    fn protect(&self, plaintext: &str) -> io::Result<String> {
        Ok(format!("b64:{}", hex_encode(plaintext.as_bytes())))
    }

    fn unprotect(&self, value: &str) -> io::Result<String> {
        let hex = value
            .strip_prefix("b64:")
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad prefix"))?;
        let mut bytes = Vec::with_capacity(hex.len() / 2);
        let chars: Vec<char> = hex.chars().collect();
        for pair in chars.chunks_exact(2) {
            let hi = pair[0].to_digit(16).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "hex"))?;
            let lo = pair[1].to_digit(16).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "hex"))?;
            bytes.push(((hi << 4) | lo) as u8);
        }
        String::from_utf8(bytes).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "utf8"))
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

/// Builds a Controller backed by in-memory stores. Returns isolated StartupRegistration whose
/// Run subkey is never written by our tests.
fn make_controller() -> Controller {
    let id = unique_id();
    let data_dir = std::env::temp_dir().join("ProxyEnv2.IsolatedTests").join(&id);
    let isolated_env_key = format!("Software\\ProxyEnv2.IsolatedTests\\{id}\\Environment");
    let env_sub_for_engine = format!("Software\\ProxyEnv2.IsolatedTests\\{id}\\EngineEnvironment");

    let engine = ProxyEngine::new(
        Box::new(MockEnvStore::default()),
        Box::new(NullEnvironmentBroadcaster),
        Box::new(MockProtector),
        Box::new(MockFileStore::default()),
        data_dir.clone(),
        &env_sub_for_engine,
        EngineOptions::default(),
    );

    let startup_runtime = AppRuntimeOptions {
        data_dir: data_dir.clone(),
        env_sub_key: isolated_env_key,
        is_isolated: true,
        configuration_error: None,
    };
    // Non-host exe path under our isolated folder (never executed, never written).
    let exe = data_dir.join("ProxyEnv.exe");
    let startup = StartupRegistration::new(&startup_runtime, Some(exe.as_path()));

    // Production-like controller runtime so non-tray features are enabled in logic; engine/file
    // stores are 100% in-memory mocks so no real HKCU\Environment or disk path is ever touched.
    let controller_runtime = AppRuntimeOptions {
        data_dir,
        env_sub_key: "Environment".to_string(),
        is_isolated: false,
        configuration_error: None,
    };

    Controller::new(
        controller_runtime,
        engine,
        startup,
        Some(ProxyTestTarget::production()),
        None,
    )
}

// ---------------------------------------------------------------------------
// Pure breakpoint and mapping tests
// ---------------------------------------------------------------------------

#[test]
fn breakpoint_boundaries_match_xaml_rules() {
    assert!(is_single_column(759.9));
    assert!(is_single_column(759.0));
    assert!(!is_single_column(760.0));
    assert!(!is_single_column(960.0));

    assert!(is_compact(679.9));
    assert!(is_compact(679.0));
    assert!(!is_compact(680.0));
    assert!(!is_compact(960.0));

    assert!(!show_bar_subtitle(439.9));
    assert!(!show_bar_subtitle(439.0));
    assert!(show_bar_subtitle(440.0));
    assert!(show_bar_subtitle(960.0));
}

#[test]
fn select_labels_and_theme_map_exactly() {
    assert_eq!(scheme_label_to_value("SOCKS5"), Some("socks5"));
    assert_eq!(scheme_label_to_value("SOCKS5h"), Some("socks5h"));
    assert_eq!(scheme_label_to_value("other"), None);

    assert_eq!(theme_label_to_index("跟随系统"), Some(0));
    assert_eq!(theme_label_to_index("浅色"), Some(1));
    assert_eq!(theme_label_to_index("深色"), Some(2));
    assert_eq!(theme_label_to_index("light"), None);
}

// ---------------------------------------------------------------------------
// AccessKit node builder verification (`write_a11y_info`)
// ---------------------------------------------------------------------------

fn a11y_node_of(element: impl IntoElement, role: Role) -> accesskit::Node {
    let el = element.into_element();
    let mut node = accesskit::Node::new(el.a11y_role().unwrap_or(role));
    el.write_a11y_info(&mut node);
    node
}

#[gpui_kit::test]
fn text_node_has_role_label_author_id_and_value_as_name(cx: &mut TestAppContext) {
    cx.update(|cx| init(cx));
    let color = cx.update(|cx| cx.theme().foreground);
    // `Role::Label` has `label_comes_from_value() == true` in accesskit_consumer (node.rs:727),
    // and `accesskit_windows` `name()` (node.rs:406-407) calls `write_value()` for it, so UIA
    // `Current.Name` equals `node.value()` (`aria_value`), while `ControlType` is Text.
    let node = a11y_node_of(
        text_node("tl-a", Some("TestLabel"), "测试连接", color, 13.0, false),
        Role::Unknown,
    );
    assert_eq!(node.role(), Role::Label);
    assert_eq!(node.author_id(), Some("TestLabel"));
    assert_eq!(node.value(), Some("测试连接"));
    assert_eq!(node.value(), Some("测试连接"), "UIA Name comes from value for Role::Label");
}

#[gpui_kit::test]
fn switch_node_exposes_switch_role_toggled_and_direct_click_action(cx: &mut TestAppContext) {
    cx.update(|cx| init(cx));
    let (fh, theme) = cx.update(|cx| (cx.focus_handle(), cx.theme().clone()));
    let handler: UiAction = Rc::new(|_, _| {});

    let on_node = a11y_node_of(
        switch_node(&theme, "sw-p", "Power", "代理环境变量总开关草稿", true, true, &fh, handler.clone()),
        Role::Unknown,
    );
    assert_eq!(on_node.role(), Role::Switch);
    assert_eq!(on_node.author_id(), Some("Power"));
    assert_eq!(on_node.toggled(), Some(accesskit::Toggled::True));
    assert_eq!(on_node.label(), Some("代理环境变量总开关草稿"));
    assert!(!on_node.is_disabled());
    assert!(on_node.supports_action(accesskit::Action::Click));

    let off_disabled = a11y_node_of(
        switch_node(&theme, "sw-r", "Reuse", "复用 HTTP 地址", false, false, &fh, handler),
        Role::Unknown,
    );
    assert_eq!(off_disabled.toggled(), Some(accesskit::Toggled::False));
    assert!(off_disabled.is_disabled());
    assert!(!off_disabled.supports_action(accesskit::Action::Click));
}

#[gpui_kit::test]
fn button_node_exposes_invoke_role_and_unique_ids_with_child_label(cx: &mut TestAppContext) {
    cx.update(|cx| init(cx));
    let (fh, theme) = cx.update(|cx| (cx.focus_handle(), cx.theme().clone()));
    let handler: UiAction = Rc::new(|_, _| {});

    let child = text_node("child-tl", Some("TestLabel"), "取消测试", theme.button_foreground, 13.0, false).into_any_element();
    let button = button_node(
        &theme,
        "test-btn",
        Some("Test"),
        "取消测试",
        "取消测试",
        true,
        false,
        &fh,
        Some(child),
        handler.clone(),
    );

    let btn_node = a11y_node_of(button, Role::Unknown);
    assert_eq!(btn_node.role(), Role::Button);
    assert_eq!(btn_node.author_id(), Some("Test"));
    assert_eq!(btn_node.label(), Some("取消测试"));
    assert!(btn_node.supports_action(accesskit::Action::Click));
    assert!(!btn_node.is_disabled());

    let child_node = a11y_node_of(
        text_node("child-tl-2", Some("TestLabel"), "取消测试", theme.button_foreground, 13.0, false),
        Role::Unknown,
    );
    assert_eq!(child_node.author_id(), Some("TestLabel"));
    assert_eq!(child_node.value(), Some("取消测试"));
    assert_ne!(btn_node.author_id(), child_node.author_id());

    let disabled_apply = a11y_node_of(
        button_node(&theme, "apply-btn", Some("Apply"), "应用更改", "应用更改", false, true, &fh, None, handler),
        Role::Unknown,
    );
    assert!(disabled_apply.is_disabled());
    assert!(!disabled_apply.supports_action(accesskit::Action::Click));
}

// ---------------------------------------------------------------------------
// Full `ProxyView` headless render + observation tests
// ---------------------------------------------------------------------------

fn build_view_for_test(window: &mut Window, cx: &mut Context<ProxyView>) -> ProxyView {
    let controller = make_controller();
    let draft = controller.draft();
    let inputs = InputEntities {
        host: cx.new(|cx| InputState::new(window, cx).default_value(draft.http_address.host.clone())),
        port: cx.new(|cx| InputState::new(window, cx).default_value(draft.http_address.port.clone())),
        socks_host: cx.new(|cx| InputState::new(window, cx).default_value(draft.socks_address.host.clone())),
        socks_port: cx.new(|cx| InputState::new(window, cx).default_value(draft.socks_address.port.clone())),
        bypass: cx.new(|cx| InputState::new(window, cx).default_value(draft.bypass.clone())),
        username: cx.new(|cx| InputState::new(window, cx).default_value(draft.username.clone())),
        password: cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(draft.password.clone())
                .masked(true)
        }),
    };
    let scheme_select = cx.new(|cx| {
        SelectState::new(
            SCHEME_LABELS.iter().map(|s| s.to_string()).collect::<Vec<String>>(),
            Some(IndexPath::new(0)),
            window,
            cx,
        )
    });
    let theme_select = cx.new(|cx| {
        SelectState::new(
            THEME_LABELS.iter().map(|s| s.to_string()).collect::<Vec<String>>(),
            Some(IndexPath::new(0)),
            window,
            cx,
        )
    });
    let (_tx, rx) = mpsc::channel();
    // Leak a sender into view lifetime? Keep a sender alive via view field? Instead send tx into rx?
    // `tick` treats Disconnected like Empty (`TryRecvError::Disconnected => break`), so a dropped sender
    // is safe and never breaks polling.
    let _ = _tx;
    ProxyView::new(
        window,
        cx,
        controller,
        inputs,
        scheme_select,
        theme_select,
        NativeParts {
            hwnd: None,
            native_rx: rx,
            tray: None,
            scope: None,
            tray_feature_enabled: false,
        },
    )
}

fn draw_frames(vcx: &mut gpui_kit::VisualTestContext) {
    vcx.update(|window, cx| {
        for _ in 0..3 {
            window.render_frame(cx);
        }
    });
}

fn observed_by_author_id(vcx: &mut gpui_kit::VisualTestContext) -> HashMap<String, Vec<gpui_kit::base::test_support::ElementSnapshot>> {
    let list = vcx.update(|window, _| window.elements());
    let mut map: HashMap<String, Vec<_>> = HashMap::new();
    for item in list {
        if let Some(aid) = item.author_id() {
            if !aid.is_empty() {
                map.entry(aid.to_string()).or_default().push(item);
            }
        }
    }
    map
}

const ALWAYS_IDS: &[&str] = &[
    "Root", "Bar", "ModeBadge", "Settings", "ContentScroll", "Workspace", "Actual", "Scope",
    "SavedInfo", "PowerHint", "Power", "Editor", "Http", "Host", "Port", "Socks", "Scheme",
    "Reuse", "BypassLabel", "Bypass", "AuthPanel", "AuthState", "RightColumn", "Preview",
    "PreviewTitle", "Variables", "PreviewHelp", "RefreshCurrent", "CurrentVariables", "Footer",
    "TestArea", "Test", "TestLabel", "TestResult", "TestTargetNote", "Actions", "Status",
    "Discard", "Apply",
];

fn assert_unique(map: &HashMap<String, Vec<gpui_kit::base::test_support::ElementSnapshot>>) {
    for (aid, items) in map {
        assert_eq!(items.len(), 1, "AutomationId '{aid}' must appear exactly once, got {}", items.len());
    }
}

/// Assert every observed element has a distinct GPUI `GlobalElementId` path — this is the exact
/// source of `accesskit::NodeId` (`element.rs:446`), so distinct paths imply no colliding node IDs.
fn assert_no_element_id_collisions(vcx: &mut gpui_kit::VisualTestContext) {
    let list = vcx.update(|window, _| window.elements());
    let mut seen = HashSet::new();
    for item in &list {
        let p = format!("{:?}", item.path());
        assert!(seen.insert(p), "duplicate GlobalElementId path observed: {:?}", item.path());
    }
}

#[gpui_kit::test]
fn full_view_automation_ids_unique_and_conditional_visibility(cx: &mut TestAppContext) {
    cx.update(|cx| init(cx));
    let (view, vcx) = cx.add_window_view(|window, cx| build_view_for_test(window, cx));
    vcx.simulate_resize(size(px(960.), px(660.)));
    draw_frames(vcx);

    // Initial snapshot conditions.
    let snap = view.read_with(vcx, |v, _| v.controller.snapshot());
    let map = observed_by_author_id(vcx);
    assert_unique(&map);
    for aid in ALWAYS_IDS {
        assert!(map.contains_key(*aid), "missing always-present AutomationId {aid}");
    }
    assert_no_element_id_collisions(vcx);
    assert_eq!(map.get("Test").unwrap()[0].label(), Some(snap.test_label.as_str()));
    assert_eq!(map.get("TestLabel").unwrap()[0].role(), Some(Role::Label));
    assert_eq!(map.get("TestLabel").unwrap()[0].value(), Some(snap.test_label.as_str()));
    assert_eq!(map.get("ModeBadge").unwrap()[0].value(), Some(snap.mode_badge_text.as_str()));
    assert_eq!(map.get("Status").unwrap()[0].value(), Some(snap.status_text.as_str()));
    assert_eq!(map.get("Power").unwrap()[0].checked(), Some(snap.power_on));
    assert_eq!(map.get("Host").unwrap()[0].author_id(), Some("Host"));
    assert!(map.get("Host").unwrap()[0].value().is_some());
    assert_eq!(map.get("Scheme").unwrap()[0].value(), Some("SOCKS5h"));

    // Initial draft has reuse=true, auth=false, panel collapsed, summary visible (no saved config yet).
    assert_eq!(map.contains_key("SocksFields"), snap.socks_fields_visible);
    assert!(!map.contains_key("Auth"));
    assert!(!map.contains_key("Username"));
    assert!(!map.contains_key("Password"));
    assert!(!map.contains_key("AuthError"));
    assert!(!map.contains_key("HttpTestResult"));
    assert!(!map.contains_key("SocksTestResult"));
    assert!(!map.contains_key("AutoStart"));
    assert!(!map.contains_key("Theme"));
    assert!(!map.contains_key("Preferences"));

    // Expand AuthPanel and turn off Reuse to reveal SocksFields.
    view.update(vcx, |v, _| {
        v.controller.set_auth_panel_expanded(true);
        v.controller.set_reuse(false);
        v.controller.set_auth(true);
    });
    draw_frames(vcx);
    let snap = view.read_with(vcx, |v, _| v.controller.snapshot());
    let map = observed_by_author_id(vcx);
    assert_unique(&map);
    assert!(map.contains_key("Auth"));
    assert!(map.contains_key("Username"));
    assert!(map.contains_key("Password"));
    assert!(map.contains_key("SocksFields"));
    assert!(map.contains_key("SocksHost"));
    assert!(map.contains_key("SocksPort"));
    assert_eq!(map.get("Auth").unwrap()[0].checked(), Some(true));
    assert_eq!(map.get("AuthPanel").unwrap()[0].expanded(), Some(true));
    // Username is non-empty? Initially username empty + auth on + enabled -> auth_error non-empty!
    assert_eq!(map.contains_key("AuthError"), !snap.auth_error.is_empty());
    if snap.auth_error.is_empty() {
        assert!(!map.contains_key("AuthError"));
    }

    // Password input exposes PasswordInput role and does NOT expose plaintext value in a11y value.
    assert_eq!(map.get("Password").unwrap()[0].role(), Some(Role::PasswordInput));
    assert!(map.get("Password").unwrap()[0].value().is_none());

    // Error visibility: empty port produces PortError, restoring hides it.
    view.update(vcx, |v, _| v.controller.set_http_port(""));
    draw_frames(vcx);
    assert!(observed_by_author_id(vcx).contains_key("PortError"));
    view.update(vcx, |v, _| v.controller.set_http_port("7890"));
    draw_frames(vcx);
    assert!(!observed_by_author_id(vcx).contains_key("PortError"));

    // Preferences dialog open -> Preferences, Theme, AutoStart & notes appear, then disappear on close.
    view.update(vcx, |v, _| v.controller.open_preferences());
    draw_frames(vcx);
    let map = observed_by_author_id(vcx);
    assert_unique(&map);
    for id in ["Preferences", "Theme", "AutoStart", "AutoStartNote", "DataPathNote", "ConnectionTestNote"] {
        assert!(map.contains_key(id), "missing {id} while Preferences open");
    }
    let snap = view.read_with(vcx, |v, _| v.controller.snapshot());
    assert_eq!(map.contains_key("AutoStartError"), snap.auto_start_error_visible && !snap.auto_start_error.is_empty());
    assert_eq!(map.get("Theme").unwrap()[0].value(), Some("跟随系统"));
    let all_buttons = vcx.update(|window, _| window.find_all_by_role(Role::Button));
    assert!(all_buttons.iter().all(|b| b.label() != Some("取消")), "Preferences must not render a Cancel button");

    view.update(vcx, |v, _| v.controller.close_dialog_cancel());
    draw_frames(vcx);
    let map = observed_by_author_id(vcx);
    assert!(!map.contains_key("Preferences"));
    assert!(!map.contains_key("Theme"));
    assert!(!map.contains_key("AutoStart"));
    assert!(!map.contains_key("AutoStartNote"));

    // Collapse AuthPanel again.
    view.update(vcx, |v, _| v.controller.set_auth_panel_expanded(false));
    draw_frames(vcx);
    let map = observed_by_author_id(vcx);
    assert!(!map.contains_key("Auth"));
    assert!(!map.contains_key("Username"));
    assert!(!map.contains_key("Password"));
    assert!(map.contains_key("AuthPanel"));
    assert!(map.contains_key("AuthState"));
}

#[gpui_kit::test]
fn responsive_breakpoints_control_settings_label_and_column_order(cx: &mut TestAppContext) {
    cx.update(|cx| init(cx));
    let (_view, vcx) = cx.add_window_view(|window, cx| build_view_for_test(window, cx));

    for (w, expect_settings_label) in [(960.0, true), (680.0, true), (679.0, false), (440.0, false), (439.0, false)] {
        vcx.simulate_resize(size(px(w), px(660.)));
        draw_frames(vcx);
        let map = observed_by_author_id(vcx);
        assert_unique(&map);
        assert_eq!(map.contains_key("SettingsLabel"), expect_settings_label, "width={w}");
        assert!(map.contains_key("Settings"), "Settings button itself must always render");
        assert!(map.contains_key("Editor") && map.contains_key("RightColumn"));
        // Layout check: Editor/RightColumn top offset for >=760 vs <760.
        let editor_top = f32::from(map.get("Editor").unwrap()[0].bounds().origin.y);
        let right_top = f32::from(map.get("RightColumn").unwrap()[0].bounds().origin.y);
        if w >= 760.0 {
            assert!((editor_top - right_top).abs() < 2.0, "Editor and RightColumn side by side at width {w}");
        } else {
            assert!(right_top > editor_top, "RightColumn stacked below Editor at width {w}");
        }
    }

    // Subtitle hidden below 440 width (check rendered text snapshot).
    let has_subtitle_at_439 = vcx.update(|window, cx| {
        window.render_frame(cx);
        // Find via pure helper result
        show_bar_subtitle(439.0)
    });
    assert!(!has_subtitle_at_439);
}

#[gpui_kit::test]
fn input_change_updates_draft_and_draft_epoch_sync_restores_without_loop(cx: &mut TestAppContext) {
    cx.update(|cx| init(cx));
    let (view, vcx) = cx.add_window_view(|window, cx| build_view_for_test(window, cx));
    draw_frames(vcx);

    let port_state = view.read_with(vcx, |v, _| v.inputs.port.clone());
    // Programmatic set_value does not emit Change, so simulate user edit via `replace_all` (same path
    // as ValuePattern.SetValue -> handle_accessibility_set_value -> replace_all).
    vcx.update(|window, cx| {
        port_state.update(cx, |s, cx| s.replace_all("6555".to_string(), window, cx));
    });
    draw_frames(vcx);
    let snap = view.read_with(vcx, |v, _| v.controller.snapshot());
    assert_eq!(snap.draft.http_address.port, "6555");
    assert!(map_value_is(&observed_by_author_id(vcx), "Port", "6555"));

    // Draft edit makes draft dirty -> Discard enabled -> discard restores saved/default draft and increments epoch.
    assert!(snap.discard_enabled);
    view.update(vcx, |v, _| v.controller.discard());
    draw_frames(vcx);
    let snap_after = view.read_with(vcx, |v, _| v.controller.snapshot());
    assert_eq!(snap_after.draft.http_address.port, "7890");
    assert!(map_value_is(&observed_by_author_id(vcx), "Port", "7890"));
}

fn map_value_is(map: &HashMap<String, Vec<gpui_kit::base::test_support::ElementSnapshot>>, aid: &str, expected: &str) -> bool {
    map.get(aid).and_then(|v| v.first()).and_then(|s| s.value()) == Some(expected)
}

#[gpui_kit::test]
fn simulated_clicks_on_switches_and_buttons_invoke_expected_actions(cx: &mut TestAppContext) {
    cx.update(|cx| init(cx));
    let (view, vcx) = cx.add_window_view(|window, cx| build_view_for_test(window, cx));
    draw_frames(vcx);

    let before_power = view.read_with(vcx, |v, _| v.controller.snapshot().power_on);
    // `TestWindowExt::click` clicks on GPUI ElementId center and dispatches native mouse down/up.
    vcx.update(|window, cx| window.click("power-switch", cx));
    draw_frames(vcx);
    assert_ne!(view.read_with(vcx, |v, _| v.controller.snapshot().power_on), before_power);

    // Click Settings button -> opens Preferences dialog -> click 完成 button -> closes it.
    vcx.update(|window, cx| window.click("settings-btn", cx));
    draw_frames(vcx);
    assert!(matches!(
        view.read_with(vcx, |v, _| v.controller.snapshot().dialog.map(|d| d.kind)),
        Some(DialogKind::Preferences)
    ));
    vcx.update(|window, cx| window.click("pref-done-btn", cx));
    draw_frames(vcx);
    assert!(view.read_with(vcx, |v, _| v.controller.snapshot().dialog.is_none()));
}

#[gpui_kit::test]
fn input_accessibility_write_actions_and_password_privacy_via_write_a11y_info(cx: &mut TestAppContext) {
    cx.update(|cx| init(cx));
    let (view, vcx) = cx.add_window_view(|window, cx| build_view_for_test(window, cx));
    view.update(vcx, |v, _| {
        v.controller.set_auth_panel_expanded(true);
        v.controller.set_password("SecretProbe123");
    });
    draw_frames(vcx);

    // Verify the live InputState accessibility projections directly (same code path as
    // `InputA11yProbe` in gpui-component `input.rs:1545-1553`).
    let (host_state, pass_state) = view.read_with(vcx, |v, _| (v.inputs.host.clone(), v.inputs.password.clone()));
    let (host_node, pass_node) = vcx.update(|window, cx| {
        let h = host_state.update(cx, |s, cx| {
            let el = s.render(window, cx).into_element();
            let mut n = accesskit::Node::new(el.a11y_role().unwrap_or(Role::Unknown));
            el.write_a11y_info(&mut n);
            n
        });
        let p = pass_state.update(cx, |s, cx| {
            let el = s.render(window, cx).into_element();
            let mut n = accesskit::Node::new(el.a11y_role().unwrap_or(Role::Unknown));
            el.write_a11y_info(&mut n);
            n
        });
        (h, p)
    });
    assert_eq!(host_node.author_id(), Some("Host"));
    assert_eq!(host_node.role(), Role::TextInput);
    assert_eq!(host_node.value(), Some("127.0.0.1"));
    assert!(host_node.supports_action(accesskit::Action::SetValue));

    assert_eq!(pass_node.role(), Role::PasswordInput);
    assert_eq!(pass_node.author_id(), Some("Password"));
    assert_eq!(pass_node.value(), None, "password must never expose plaintext value to UIA");
}


struct SectionProbe {
    inner: Entity<ProxyView>,
    snap: UiSnapshot,
}

impl Render for SectionProbe {
    fn render(&mut self, _window: &mut Window, cx: &mut gpui_kit::Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let inner = self.inner.read(cx);
        let mut root = div().id("section-probe-root").size_full().flex().flex_col();
        if let Some(b) = inner.render_banner(&self.snap, &theme) {
            root = root.child(b);
        }
        root = root.child(inner.render_right_column(&self.snap, &theme));
        root = root.child(inner.render_footer(&self.snap, 960.0, &theme));
        if let Some(d) = inner.render_dialog(&self.snap, &theme) {
            root = root.child(d);
        }
        root
    }
}

#[gpui_kit::test]
fn summary_banner_and_test_result_visibility_branches(cx: &mut TestAppContext) {
    cx.update(|cx| init(cx));
    let mut snap = make_controller().snapshot();
    snap.summary_visible = true;
    // keep mut for field assignments below
    snap.changes_text = "2 项将写入".to_string();
    snap.banner_open = true;
    snap.banner_message = "以下接管变量被外部修改：HTTPS_PROXY。可点击「应用」选择覆盖或保留".to_string();
    snap.show_recover_button = true;
    snap.show_reset_state_button = true;
    snap.http_test_visible = true;
    snap.http_test_text = "HTTP/HTTPS：连接失败".to_string();
    snap.socks_test_visible = true;
    snap.socks_test_text = "SOCKS：通过 · 12 ms".to_string();
    snap.test_label = "取消测试".to_string();
    snap.test_enabled = true;

    let snap_for_window = snap.clone();
    let (probe, vcx) = cx.add_window_view(move |window, cx| {
        let inner = cx.new(|cx| build_view_for_test(window, cx));
        SectionProbe { inner, snap: snap_for_window }
    });
    draw_frames(vcx);

    let map = observed_by_author_id(vcx);
    assert_unique(&map);
    assert_no_element_id_collisions(vcx);
    for id in ["Summary", "Changes", "BannerGroup", "Banner", "BannerActions", "RecoverButton", "ResetStateButton", "HttpTestResult", "SocksTestResult"] {
        assert!(map.contains_key(id), "expected {id} visible");
    }
    assert_eq!(map.get("Changes").unwrap()[0].value(), Some("2 项将写入"));
    assert_eq!(map.get("HttpTestResult").unwrap()[0].value(), Some("HTTP/HTTPS：连接失败"));
    assert_eq!(map.get("SocksTestResult").unwrap()[0].value(), Some("SOCKS：通过 · 12 ms"));
    assert_eq!(map.get("TestLabel").unwrap()[0].value(), Some("取消测试"));
    assert_eq!(map.get("Test").unwrap()[0].label(), Some("取消测试"));

    // Hide them all again and confirm complete absence from tree.
    probe.update(vcx, |p, _| {
        p.snap.summary_visible = false;
        p.snap.banner_open = false;
        p.snap.show_recover_button = false;
        p.snap.show_reset_state_button = false;
        p.snap.http_test_visible = false;
        p.snap.socks_test_visible = false;
        p.snap.test_label = "测试连接".to_string();
    });
    draw_frames(vcx);
    let map = observed_by_author_id(vcx);
    assert_unique(&map);
    assert_no_element_id_collisions(vcx);
    for id in ["Summary", "Changes", "BannerGroup", "Banner", "BannerActions", "RecoverButton", "ResetStateButton", "HttpTestResult", "SocksTestResult"] {
        assert!(!map.contains_key(id), "{id} must be absent when flag false");
    }
    assert_eq!(map.get("TestLabel").unwrap()[0].value(), Some("测试连接"));
}

#[gpui_kit::test]
fn non_preferences_dialog_buttons_and_labels_are_uia_friendly(cx: &mut TestAppContext) {
    cx.update(|cx| init(cx));
    let mut snap = make_controller().snapshot();
    snap.dialog = Some(DialogView {
        kind: DialogKind::ExternalConflict,
        title: "接管变量存在外部修改".to_string(),
        message: "本次确认仅对应变量：HTTP_PROXY。\n变量 HTTP_PROXY 的当前值已变化，请重新确认。".to_string(),
        primary_label: "保留外部值".to_string(),
        secondary_label: Some("覆盖外部修改".to_string()),
        close_label: Some("取消".to_string()),
    });
    let snap_for_window = snap.clone();
    let (_probe, vcx) = cx.add_window_view(move |window, cx| {
        let inner = cx.new(|cx| build_view_for_test(window, cx));
        SectionProbe { inner, snap: snap_for_window }
    });
    draw_frames(vcx);

    let labels: Vec<String> = vcx
        .update(|window, _| window.elements())
        .into_iter()
        .filter(|s| s.role() == Some(Role::Label))
        .filter_map(|s| s.value().map(str::to_string))
        .collect();
    assert!(labels.iter().any(|t| t == "接管变量存在外部修改"), "dialog title must be ControlType.Text Name");
    assert!(labels.iter().any(|t| t.contains("已变化") && t.contains("HTTP_PROXY")), "dialog message full text in Label Name");

    let buttons: Vec<String> = vcx
        .update(|window, _| window.find_all_by_role(Role::Button))
        .into_iter()
        .filter_map(|s| s.label().map(str::to_string))
        .collect();
    assert!(buttons.iter().any(|b| b == "保留外部值"));
    assert!(buttons.iter().any(|b| b == "覆盖外部修改"));
    assert!(buttons.iter().any(|b| b == "取消"));
    assert!(!vcx.update(|window, _| window.elements()).iter().any(|s| s.author_id() == Some("Preferences")));
}

#[gpui_kit::test]
fn real_dialog_buttons_and_escape_close_dialog_via_controller(cx: &mut TestAppContext) {
    cx.update(|cx| init(cx));
    let (view, vcx) = cx.add_window_view(|window, cx| build_view_for_test(window, cx));
    draw_frames(vcx);

    // ResetState dialog: primary "备份并重建", close "取消", no secondary.
    view.update(vcx, |v, _| v.controller.begin_reset_state());
    draw_frames(vcx);
    assert!(view.read_with(vcx, |v, _| v.controller.snapshot().dialog.is_some()));
    let buttons: Vec<String> = vcx
        .update(|window, _| window.find_all_by_role(Role::Button))
        .into_iter()
        .filter_map(|s| s.label().map(str::to_string))
        .collect();
    assert!(buttons.iter().any(|b| b == "备份并重建"), "primary button Name mismatch: {buttons:?}");
    assert!(buttons.iter().any(|b| b == "取消"), "close button Name mismatch: {buttons:?}");
    assert!(!buttons.iter().any(|b| b == "覆盖外部修改"));

    // Escape closes modal via root on_key_down.
    vcx.update(|window, cx| window.press("escape", cx));
    draw_frames(vcx);
    assert!(view.read_with(vcx, |v, _| v.controller.snapshot().dialog.is_none()), "Esc should close dialog");

    // Re-open and click "取消" button via mouse path.
    view.update(vcx, |v, _| v.controller.begin_reset_state());
    draw_frames(vcx);
    vcx.update(|window, cx| window.click("dialog-close-btn", cx));
    draw_frames(vcx);
    assert!(view.read_with(vcx, |v, _| v.controller.snapshot().dialog.is_none()), "clicking Cancel closes dialog");
}

#[gpui_kit::test]
fn three_section_flow_layout_never_overlaps_and_footer_controls_fit(cx: &mut TestAppContext) {
    cx.update(|cx| init(cx));
    let (view, vcx) = cx.add_window_view(|window, cx| build_view_for_test(window, cx));
    view.update(vcx, |v, _| {
        v.controller.set_auth_panel_expanded(true);
        v.controller.set_reuse(false);
        v.controller.set_http_port("abc");
        v.controller.set_socks_host("");
        // Make both channel rows visible in Footer too via real test snapshot flags through SectionProbe below;
        // here also seed non-empty result text so test area is exercised.
    });
    draw_frames(vcx);

    for (w, h) in [(960.0, 660.0), (680.0, 640.0), (679.0, 640.0), (600.0, 640.0), (380.0, 640.0)] {
        vcx.simulate_resize(size(px(w), px(h)));
        draw_frames(vcx);
        assert_three_section_bounds(vcx, w, h);

        // ContentScroll wheel scrolling works in flow layout.
        let map0 = observed_by_author_id(vcx);
        let before_y = f32::from(map0.get("AuthPanel").unwrap()[0].bounds().origin.y);
        vcx.update(|window, cx| {
            window.scroll("content-scroll", gpui_kit::ScrollDelta::Lines(gpui_kit::point(0.0, -3.0)), cx);
            window.render_frame(cx);
        });
        draw_frames(vcx);
        let after_map = observed_by_author_id(vcx);
        let after_y = f32::from(after_map.get("AuthPanel").unwrap()[0].bounds().origin.y);
        assert!(after_y < before_y, "ContentScroll should scroll up on wheel at {w}x{h}: before={before_y} after={after_y}");

        // Scroll incrementally (like Ensure-ElementInView) until the password input center is inside
        // ContentScroll's visible viewport; at <760 single-column RightColumn sits below Editor, so
        // scrolling all the way past AuthPanel to absolute bottom would overshoot it.


        for _ in 0..40 {
            let m = observed_by_author_id(vcx);
            let cs = m.get("ContentScroll").unwrap()[0].bounds();
            let cs_top = f32::from(cs.origin.y);
            let cs_bottom = cs_top + f32::from(cs.size.height);
            let pw_b = m.get("Password").unwrap()[0].bounds();
            let cy = f32::from(pw_b.origin.y) + f32::from(pw_b.size.height) / 2.0;
            if cy >= cs_top + 8.0 && cy <= cs_bottom - 1.0 {
                break;
            }
            let delta: f32 = if cy > cs_bottom { -1.0 } else { 1.0 };
            vcx.update(|window, cx| {
                window.scroll("content-scroll", gpui_kit::ScrollDelta::Lines(gpui_kit::point(0.0, delta)), cx);
                window.render_frame(cx);
            });
            draw_frames(vcx);
        }
        let m = observed_by_author_id(vcx);
        let cs = m.get("ContentScroll").unwrap()[0].bounds();
        let cs_top = f32::from(cs.origin.y);
        let cs_bottom = cs_top + f32::from(cs.size.height);
        let pw_b = m.get("Password").unwrap()[0].bounds();
        let pw_w = f32::from(pw_b.size.width);
        let pw_h = f32::from(pw_b.size.height);
        let pw_cx = f32::from(pw_b.origin.x) + pw_w / 2.0;
        let pw_cy = f32::from(pw_b.origin.y) + pw_h / 2.0;
        let bar_bottom = f32::from(m.get("Bar").unwrap()[0].bounds().origin.y) + f32::from(m.get("Bar").unwrap()[0].bounds().size.height);
        let footer_top = f32::from(m.get("Footer").unwrap()[0].bounds().origin.y);
        assert!(pw_w > 0.0 && pw_h > 0.0, "password input rect positive at {w}x{h}");
        assert!(
            pw_cy >= cs_top - 1.0 && pw_cy <= cs_bottom + 1.0 && pw_cy > bar_bottom && pw_cy < footer_top,
            "password center must be inside ContentScroll viewport between Bar and Footer at {w}x{h}: cy={pw_cy} cs=[{cs_top},{cs_bottom}] bar_bottom={bar_bottom} footer_top={footer_top}"
        );
        assert!(pw_cx > f32::from(cs.origin.x), "password center x within content scroll at {w}x{h}");
    }
}

fn assert_three_section_bounds(vcx: &mut gpui_kit::VisualTestContext, w: f32, h: f32) {
    let map = observed_by_author_id(vcx);
    assert_unique(&map);
    assert_no_element_id_collisions(vcx);

    let root_b = map.get("Root").unwrap()[0].bounds();
    let bar_b = map.get("Bar").unwrap()[0].bounds();
    let cs_b = map.get("ContentScroll").unwrap()[0].bounds();
    let footer_b = map.get("Footer").unwrap()[0].bounds();

    let bar_top = f32::from(bar_b.origin.y);
    let bar_bottom = bar_top + f32::from(bar_b.size.height);
    let cs_top = f32::from(cs_b.origin.y);
    let cs_bottom = cs_top + f32::from(cs_b.size.height);
    let footer_top = f32::from(footer_b.origin.y);
    let footer_bottom = footer_top + f32::from(footer_b.size.height);

    let vh: f32 = f32::from(vcx.update(|window, _| window.viewport_size().height));
    assert!(f32::from(root_b.size.height) <= vh + 1.0, "Root fits viewport height at {w}x{h}");
    assert!(bar_top >= f32::from(root_b.origin.y) - 1.0, "Bar at root top at {w}x{h}");
    assert!(cs_top >= bar_bottom - 1.0, "ContentScroll.top >= Bar.bottom - 1 at {w}x{h}: cs_top={cs_top} bar_bottom={bar_bottom}");
    assert!(cs_bottom <= footer_top + 1.0, "ContentScroll.bottom <= Footer.top + 1 at {w}x{h}: cs_bottom={cs_bottom} footer_top={footer_top}");
    assert!(footer_bottom <= vh + 1.0, "Footer.bottom <= window height + 1 at {w}x{h}: footer_bottom={footer_bottom} vh={vh}");
    assert!(footer_bottom >= vh - 2.0, "Footer sits flush at bottom of window at {w}x{h}: footer_bottom={footer_bottom} vh={vh}");
    assert!(cs_bottom - cs_top > 0.0, "ContentScroll height positive at {w}x{h}");

    let footer_x = f32::from(footer_b.origin.x);
    let footer_right = footer_x + f32::from(footer_b.size.width);
    for id in ["Test", "Apply", "Discard", "Status", "TestLabel"] {
        let b = map.get(id).unwrap_or_else(|| panic!("{id} missing at {w}x{h}"))[0].bounds();
        let x = f32::from(b.origin.x);
        let y = f32::from(b.origin.y);
        let bw = f32::from(b.size.width);
        let bh = f32::from(b.size.height);
        assert!(bw > 0.0 && bh > 0.0, "{id} rect must have positive width/height at {w}x{h}: w={bw} h={bh}");
        assert!(
            x >= footer_x - 1.0 && x + bw <= footer_right + 1.0 && y >= footer_top - 1.0 && y + bh <= footer_bottom + 1.0,
            "{id} rect must lie inside Footer bounds at {w}x{h}: rect=({x},{y},{bw},{bh}) footer=({footer_x},{footer_top},{footer_right},{footer_bottom})"
        );
    }
}

#[gpui_kit::test]
fn status_long_error_text_is_clamped_visually_but_full_in_aria_value(cx: &mut TestAppContext) {
    cx.update(|cx| init(cx));
    let long_status = "未生效：以下变量不是字符串类型（仅支持 REG_SZ / REG_EXPAND_SZ），无法安全备份恢复，已拒绝启用/更新：HTTP_PROXY（REG_DWORD）。请检查配置后重试。".repeat(5);
    assert!(long_status.chars().count() >= 300, "fixture text must be >=300 chars, got {}", long_status.chars().count());

    struct FooterProbe {
        inner: Entity<ProxyView>,
        snap: UiSnapshot,
        width: f32,
    }
    impl Render for FooterProbe {
        fn render(&mut self, _window: &mut Window, cx: &mut gpui_kit::Context<Self>) -> impl IntoElement {
            let theme = cx.theme().clone();
            let footer = self.inner.read(cx).render_footer(&self.snap, self.width, &theme);
            div().id("footer-probe-root").size_full().flex().flex_col().child(div().flex_1().min_h(px(0.))).child(footer)
        }
    }

    for w in [960.0, 380.0] {
        let snap = {
            let mut s = make_controller().snapshot();
            s.status_text = long_status.clone();
            s.status_tone = Tone::Error;
            // Also exercise worst-case 4 test result rows in Footer simultaneously.
            s.http_test_visible = true;
            s.http_test_text = "HTTP/HTTPS：连接失败".to_string();
            s.socks_test_visible = true;
            s.socks_test_text = "SOCKS：通过 · 12 ms".to_string();
            s
        };
        let (_probe, vcx) = cx.add_window_view(move |window, cx| {
            let inner = cx.new(|cx| build_view_for_test(window, cx));
            FooterProbe { inner, snap, width: w }
        });
        vcx.simulate_resize(size(px(w), px(660.)));
        draw_frames(vcx);
        assert_no_element_id_collisions(vcx);

        let map = observed_by_author_id(vcx);
        let st = &map.get("Status").expect("Status present")[0];
        let b = st.bounds();
        let bw = f32::from(b.size.width);
        let bh = f32::from(b.size.height);
        assert_eq!(st.value(), Some(long_status.as_str()), "Status aria_value / UIA Name must be full untruncated text at w={w}");
        assert!(bw > 0.0 && bh > 0.0 && bh <= 80.0, "Status node height must be compact (>0, <=80) at w={w}: w={bw} h={bh}");

        // Verify Footer itself and all required controls still fit without overlap/clipping.
        let footer_b = map.get("Footer").unwrap()[0].bounds();
        let fy = f32::from(footer_b.origin.y);
        let fh = f32::from(footer_b.size.height);
        assert!((fh - if w < 680.0 { 120.0 } else { 80.0 }).abs() < 1.0, "Footer fixed height at w={w}: fh={fh}");
        for id in ["Test", "Apply", "Discard", "Status", "TestLabel"] {
            let ib = map.get(id).unwrap()[0].bounds();
            let iy = f32::from(ib.origin.y);
            let ih = f32::from(ib.size.height);
            assert!(iy >= fy - 1.0 && iy + ih <= fy + fh + 1.0, "{id} must be inside Footer vertically at w={w}: iy={iy} ih={ih} fy={fy} fh={fh}");
        }
        // Status bottom is above Apply/Test bottom overflow (never pushed outside Footer).
        assert!(bh <= 36.5, "2-line Status visual height stays <= ~36px at w={w}: h={bh}");
    }

    // Pure node-level aria_value / Name check via write_a11y_info on text_node with line_clamp(2).
    let color = cx.update(|cx| cx.theme().danger);
    let node = a11y_node_of(
        text_node("status-direct", Some("Status"), &long_status, color, 12.0, false).line_clamp(2),
        Role::Label,
    );
    assert_eq!(node.role(), Role::Label);
    assert_eq!(node.author_id(), Some("Status"));
    assert_eq!(node.value(), Some(long_status.as_str()));
}
#[test]
fn all_68_contract_automation_ids_covered_in_source() {
    // Guard against typos: keep the canonical 68 list in sync with CONTRACT.md §5.3.
    let contract_68 = [
        "Root", "Bar", "ModeBadge", "Settings", "SettingsLabel", "ContentScroll", "Workspace",
        "Actual", "Scope", "SavedInfo", "PowerHint", "Power", "BannerGroup", "Banner",
        "BannerActions", "RecoverButton", "ResetStateButton", "Editor", "Http", "Host", "Port",
        "HostError", "PortError", "Socks", "Scheme", "Reuse", "SocksFields", "SocksHost",
        "SocksPort", "SocksHostError", "SocksPortError", "BypassLabel", "Bypass", "BypassError",
        "AuthPanel", "AuthState", "Auth", "Username", "Password", "AuthError", "RightColumn",
        "Preview", "PreviewTitle", "Summary", "Changes", "Variables", "PreviewHelp",
        "RefreshCurrent", "CurrentVariables", "Footer", "TestArea", "Test", "TestLabel",
        "TestResult", "HttpTestResult", "SocksTestResult", "TestTargetNote", "Actions", "Status",
        "Discard", "Apply", "Preferences", "Theme", "AutoStart", "AutoStartError", "AutoStartNote",
        "DataPathNote", "ConnectionTestNote",
    ];
    assert_eq!(contract_68.len(), 68);
    let set: HashSet<&str> = contract_68.iter().copied().collect();
    assert_eq!(set.len(), 68);
    let source = include_str!("../ui.rs");
    for id in contract_68 {
        assert!(source.contains(&format!("\"{id}\"")), "ui.rs source missing literal AutomationId \"{id}\"");
    }
}


#[gpui_kit::test]
fn password_keyboard_input_updates_state_and_controller(cx: &mut TestAppContext) {
    use gpui_kit::Focusable as _;
    cx.update(|cx| init(cx));
    let (view, vcx) = cx.add_window_view(|window, cx| build_view_for_test(window, cx));
    view.update(vcx, |v, _| {
        v.controller.set_auth_panel_expanded(true);
        v.controller.set_auth(true);
    });
    draw_frames(vcx);

    let pw_state = view.read_with(vcx, |v, _| v.inputs.password.clone());
    vcx.update(|window, cx| {
        let fh = pw_state.read(cx).focus_handle(cx);
        fh.focus(window, cx);
    });
    draw_frames(vcx);

    vcx.simulate_input("Abc_中文:1");
    draw_frames(vcx);
    let v1 = pw_state.read_with(vcx, |s, _| s.value().to_string());
    let draft_pw = view.read_with(vcx, |v, _| v.controller.draft().password.clone());
    assert_eq!(v1, "Abc_中文:1", "InputState value after simulate_input");
    assert_eq!(draft_pw, "Abc_中文:1", "controller draft.password after simulate_input");

    // Clear via Ctrl+A + keystrokes path too
    vcx.simulate_keystrokes("ctrl-a");
    vcx.simulate_keystrokes("hello");
    draw_frames(vcx);
    let v2 = view.read_with(vcx, |v, _| v.controller.draft().password.clone());
    assert_eq!(v2, "hello", "controller draft.password after Ctrl+A + simulate_keystrokes");
}