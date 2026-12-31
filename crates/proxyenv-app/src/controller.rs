//! UI-independent application controller (Rust port of `MainWindow.xaml.cs` state & flows).
//! Owner: Task T5 (controller implementation). Public types & signatures are FROZEN so `ui.rs` (T6)
//! can compile against them in parallel.

use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};

use proxyenv_core::{
    ApplyResult, ApplyStatus, AppRuntimeOptions, ChannelTestResult, ConflictMode, ConflictToken,
    EngineView, ProxyConfig, ProxyEngine, ProxyTestChannel, ProxyTestFailureKind, ProxyTestTarget,
    ProxyTester, StartupRegistration, TestCancellation,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Note,
    Accent,
    Success,
    Warning,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewRow {
    pub name: String,
    pub target_display: String,
    pub would_write: bool,
    pub changed_label: String, // "· 将写入" or ""
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentRow {
    pub name: String,
    pub meta: String,
    pub value: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogKind {
    ConfigBackup,
    ExternalConflict,
    ConcurrentReload,
    ResetState,
    Preferences,
}

#[derive(Debug, Clone)]
pub struct DialogView {
    pub kind: DialogKind,
    pub title: String,
    pub message: String,
    pub primary_label: String,
    pub secondary_label: Option<String>,
    pub close_label: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiEffect {
    ShowAndActivateWindow,
    ShowAndActivateWindowIfHidden,
    /// Disable close-to-tray, remove tray icon, close dialogs, quit process with exit code 0 (no env/config/autostart writes).
    ExitApp,
}

#[derive(Debug, Clone)]
pub struct UiSnapshot {
    pub window_title: String,
    pub mode_badge_text: String,
    pub mode_badge_tone: Tone,
    pub actual_text: String,
    pub actual_tone: Tone,
    pub scope_text: String,
    pub saved_info_text: String,
    pub saved_info_tone: Tone,
    pub power_on: bool,
    pub power_hint: String,
    pub http_on: bool,
    pub http_off_text: String,
    pub host_header: String,
    pub host_enabled: bool,
    pub port_enabled: bool,
    pub socks_on: bool,
    pub scheme_index: usize, // 0 = "socks5", 1 = "socks5h"
    pub scheme_enabled: bool,
    pub reuse_on: bool,
    pub reuse_enabled: bool,
    pub socks_fields_visible: bool,
    pub socks_host_enabled: bool,
    pub socks_port_enabled: bool,
    pub auth_on: bool,
    pub auth_state_text: String,
    pub auth_panel_expanded: bool,
    pub username_enabled: bool,
    pub password_enabled: bool,
    pub host_error: String,
    pub port_error: String,
    pub socks_host_error: String,
    pub socks_port_error: String,
    pub bypass_error: String,
    pub auth_error: String,
    pub banner_open: bool,
    pub banner_severity: Tone,
    pub banner_message: String,
    pub show_recover_button: bool,
    pub show_reset_state_button: bool,
    pub preview_title: String,
    pub changes_text: String,
    pub changes_tone: Tone,
    pub summary_visible: bool,
    pub preview_rows: Vec<PreviewRow>,
    pub preview_help: String,
    pub current_rows: Vec<CurrentRow>,
    pub test_enabled: bool,
    pub test_label: String,
    pub test_tooltip: String,
    pub test_target_note: String,
    pub test_result_text: String,
    pub test_result_tone: Tone,
    pub http_test_visible: bool,
    pub http_test_text: String,
    pub http_test_tone: Tone,
    pub socks_test_visible: bool,
    pub socks_test_text: String,
    pub socks_test_tone: Tone,
    pub discard_enabled: bool,
    pub apply_enabled: bool,
    pub apply_label: String,
    pub status_text: String,
    pub status_tone: Tone,
    pub auto_start_enabled: bool,
    pub auto_start_on: bool,
    pub auto_start_error: String,
    pub auto_start_error_visible: bool,
    pub theme: String, // "system" | "light" | "dark"
    pub theme_index: usize, // 0 / 1 / 2
    pub data_path_note: String,
    pub connection_test_note: String,
    pub draft: ProxyConfig,
    /// Increments ONLY on programmatic draft load (`LoadDraft`: init / discard / apply success reload /
    /// recover reload / concurrent reload). `ui.rs` syncs `InputState` text from `draft` ONLY when this changes,
    /// so user typing never gets its cursor reset. Manual expand/collapse does not touch draft fields.
    pub draft_epoch: u64,
    pub dialog: Option<DialogView>,
    pub tray_enabled: bool,
    pub tray_can_toggle: bool,
    pub tray_available: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApplyStage {
    CheckConfigBackup,
    RunEngine,
    AwaitConfigBackup,
    AwaitExternalConflict,
    AwaitConcurrentReload,
}

struct PendingApply {
    apply_draft: ProxyConfig,
    is_tray_toggle: bool,
    confirm_config_backup: bool,
    mode: ConflictMode,
    confirmed_token: Option<ConflictToken>,
    stage: ApplyStage,
    last_result: Option<ApplyResult>,
}

struct ApplyFlowOutcome {
    result: Option<ApplyResult>,
    status_text: Option<String>,
    status_tone: Option<Tone>,
    last_failed: bool,
    banner_text: Option<String>,
    banner_severity: Tone,
}

impl ApplyFlowOutcome {
    fn empty() -> Self {
        Self {
            result: None,
            status_text: None,
            status_tone: None,
            last_failed: false,
            banner_text: None,
            banner_severity: Tone::Note,
        }
    }
}

pub struct Controller {
    pub(crate) runtime: AppRuntimeOptions,
    pub(crate) engine: ProxyEngine,
    pub(crate) startup: StartupRegistration,
    pub(crate) test_target: Option<ProxyTestTarget>,
    pub(crate) test_target_error: Option<String>,

    draft: ProxyConfig,
    view: EngineView,
    draft_epoch: u64,
    busy: bool,
    last_failed: bool,
    auth_panel_expanded: bool,
    window_hidden: bool,
    window_closed: bool,
    exiting: bool,
    tray_available: bool,
    effects: Vec<UiEffect>,
    dialog: Option<DialogView>,
    pending_apply: Option<PendingApply>,

    status_text: String,
    status_tone: Tone,
    banner_open: bool,
    banner_severity: Tone,
    banner_message: String,

    auto_start_on: bool,
    auto_start_error: String,

    test_generation: u64,
    test_running: bool,
    has_test_results: bool,
    test_just_canceled: bool,
    test_cancel: Option<TestCancellation>,
    test_tx: Sender<(u64, Vec<ChannelTestResult>)>,
    test_rx: Receiver<(u64, Vec<ChannelTestResult>)>,
    test_result_text: String,
    test_result_tone: Tone,
    http_test_visible: bool,
    http_test_text: String,
    http_test_tone: Tone,
    socks_test_visible: bool,
    socks_test_text: String,
    socks_test_tone: Tone,
}

impl Controller {
    /// `MainWindow` ctor logic: locked => `ProxyConfig::initial()`, else `engine.reload_saved(None).saved_config`;
    /// initial AutoStart read-only from `startup.read_enabled()`; zero env/config/autostart writes.
    pub fn new(
        runtime: AppRuntimeOptions,
        engine: ProxyEngine,
        startup: StartupRegistration,
        test_target: Option<ProxyTestTarget>,
        test_target_error: Option<String>,
    ) -> Self {
        let initial_draft = if runtime.configuration_error.is_some() {
            ProxyConfig::initial()
        } else {
            engine.reload_saved(None).saved_config
        };
        let auto_start_on = startup.read_enabled().unwrap_or(false);
        let tray_available = Self::tray_feature_enabled(&runtime);
        let (test_tx, test_rx) = channel();

        let mut c = Self {
            runtime,
            engine,
            startup,
            test_target,
            test_target_error,
            draft: initial_draft,
            // Placeholder overwritten by load_draft -> refresh_ui before returning.
            view: EngineView {
                saved_config: ProxyConfig::initial(),
                has_saved_config: false,
                config_corrupted: false,
                config_warning: None,
                state_corrupted: false,
                state_warning: None,
                needs_recovery: false,
                owned: false,
                has_external_changes: false,
                proxy_active_in_env: false,
                revision: 0,
                variables: Vec::new(),
                actionable_conflicts: Vec::new(),
                unsupported_type_vars: Vec::new(),
            },
            draft_epoch: 0,
            busy: false,
            last_failed: false,
            auth_panel_expanded: false,
            window_hidden: false,
            window_closed: false,
            exiting: false,
            tray_available,
            effects: Vec::new(),
            dialog: None,
            pending_apply: None,
            status_text: String::new(),
            status_tone: Tone::Note,
            banner_open: false,
            banner_severity: Tone::Note,
            banner_message: String::new(),
            auto_start_on,
            auto_start_error: String::new(),
            test_generation: 0,
            test_running: false,
            has_test_results: false,
            test_just_canceled: false,
            test_cancel: None,
            test_tx,
            test_rx,
            test_result_text: String::new(),
            test_result_tone: Tone::Note,
            http_test_visible: false,
            http_test_text: String::new(),
            http_test_tone: Tone::Note,
            socks_test_visible: false,
            socks_test_text: String::new(),
            socks_test_tone: Tone::Note,
        };

        let d = c.draft.clone();
        c.load_draft(d);
        c
    }

    /// Matches C# `MainWindow.IsTrayFeatureEnabled`: `configuration_error.is_none() && (!is_isolated || PROXYENV2_VERIFY_TRAY == "1")`.
    pub fn tray_feature_enabled(runtime: &AppRuntimeOptions) -> bool {
        runtime.configuration_error.is_none()
            && (!runtime.is_isolated || std::env::var("PROXYENV2_VERIFY_TRAY").ok().as_deref() == Some("1"))
    }

    pub fn snapshot(&self) -> UiSnapshot {
        let draft = &self.draft;
        let view = &self.view;
        let runtime_error = self.runtime.configuration_error.as_deref();

        let window_title = if runtime_error.is_some() {
            "ProxyEnv · 参数已锁定"
        } else if self.runtime.is_isolated {
            "ProxyEnv · 隔离验证"
        } else {
            "ProxyEnv"
        }
        .to_string();
        let mode_badge_text = if runtime_error.is_some() {
            "参数错误 · 已锁定"
        } else if self.runtime.is_isolated {
            "隔离验证 · 独立键与临时目录"
        } else {
            "HKCU 真实环境 · 点击应用生效"
        }
        .to_string();
        let mode_badge_tone = if runtime_error.is_some() {
            Tone::Error
        } else if self.runtime.is_isolated {
            Tone::Accent
        } else {
            Tone::Note
        };

        let dirty = !view.has_saved_config || draft != &view.saved_config;
        let write_count = view.variables.iter().filter(|v| v.would_write).count();
        let has_actionable_conflict = !view.actionable_conflicts.is_empty();
        let valid = draft.is_valid();

        let actual_text = if view.proxy_active_in_env {
            "●  Windows 已设置代理"
        } else {
            "●  Windows 未启用代理"
        }
        .to_string();
        let actual_tone = if view.proxy_active_in_env { Tone::Success } else { Tone::Note };
        let scope_text = if view.owned {
            "当前用户 · 本应用接管中"
        } else {
            "当前用户 · 未由本应用接管"
        }
        .to_string();

        let saved = &view.saved_config;
        let saved_info_text = if view.config_corrupted {
            "已保存配置：文件损坏（保持原样，不静默覆盖）".to_string()
        } else if view.has_saved_config {
            format!(
                "已保存配置：{} · HTTP {}:{}{}",
                if saved.enabled { "启用" } else { "停用" },
                saved.http_address.host,
                saved.http_address.port,
                if dirty { " · 草稿与已保存配置不同" } else { " · 草稿与已保存配置一致" }
            )
        } else {
            "尚未保存新版配置（当前为默认草稿）".to_string()
        };
        let saved_info_tone = if view.config_corrupted { Tone::Warning } else { Tone::Note };

        let power_hint = if view.needs_recovery {
            "存在未完成的更改，请先点击「立即恢复」；启动本身不会自动修改环境。"
        } else if !draft.enabled {
            if view.owned {
                "应用停用后恢复仍由本应用控制的变量，保留外部修改与通道配置。"
            } else {
                "停用草稿：应用后保存配置；非本应用接管的变量不会被改动。"
            }
        } else if dirty {
            "总开关与表单只改草稿；点击「应用」后才保存配置并写入环境。"
        } else {
            "草稿与已保存配置一致；右侧上方为草稿目标，下方为 Windows 实时只读现值。"
        }
        .to_string();

        let uses_http = draft.uses_http_address();
        let host_header = if !draft.http && uses_http { "共享代理地址" } else { "代理地址" }.to_string();
        let needed_http = draft.enabled && uses_http;
        let needed_socks = draft.enabled && draft.socks && !draft.reuse;
        let host_error = if needed_http && !draft.http_address.is_host_valid() {
            "请输入主机名或 IPv4 地址，不含协议。".to_string()
        } else {
            String::new()
        };
        let port_error = if needed_http && !draft.http_address.is_port_valid() {
            "请输入 1–65535".to_string()
        } else {
            String::new()
        };
        let socks_host_error = if needed_socks && !draft.socks_address.is_host_valid() {
            "请输入主机名或 IPv4 地址，不含协议。".to_string()
        } else {
            String::new()
        };
        let socks_port_error = if needed_socks && !draft.socks_address.is_port_valid() {
            "请输入 1–65535".to_string()
        } else {
            String::new()
        };
        let bypass_error = if draft.enabled && !draft.is_bypass_valid() {
            "请检查直连地址，使用英文逗号分隔。".to_string()
        } else {
            String::new()
        };
        let auth_error = if draft.enabled && draft.auth && draft.username.is_empty() {
            "启用认证时请填写用户名。".to_string()
        } else {
            String::new()
        };

        let preview_rows = view
            .variables
            .iter()
            .map(|v| PreviewRow {
                name: v.name.clone(),
                target_display: v.target_display.clone(),
                would_write: v.would_write,
                changed_label: if v.would_write { "· 将写入".to_string() } else { String::new() },
            })
            .collect();

        let summary_visible = dirty || write_count > 0 || has_actionable_conflict || view.config_corrupted;
        let changes_tone = if !valid || view.state_corrupted { Tone::Error } else { Tone::Accent };
        let changes_text = if !valid {
            "配置有误".to_string()
        } else if view.state_corrupted {
            "状态受阻".to_string()
        } else if has_actionable_conflict {
            "外部冲突待处理".to_string()
        } else if write_count > 0 {
            format!("{write_count} 项将写入")
        } else if dirty {
            "配置待保存".to_string()
        } else {
            "无变更".to_string()
        };
        let preview_title = if draft.enabled { "草稿将写入（已脱敏）" } else { "停用后目标（恢复/保留）" }.to_string();
        let preview_help = if draft.auth {
            "认证信息点击应用才写入并 DPAPI 加密保存；认证 URL 写入环境后同用户进程仍可读。"
        } else {
            "上方为草稿目标（不改动项保持原状）；外部现值不会自动填入草稿。"
        }
        .to_string();

        let current_rows = view
            .variables
            .iter()
            .map(|v| {
                let badge = if v.externally_changed {
                    "外部变更（已保留）"
                } else if v.managed_by_us {
                    "本应用接管"
                } else {
                    "未接管"
                };
                CurrentRow {
                    name: v.name.clone(),
                    meta: format!("· {} · {}", v.kind_label, badge),
                    value: v.current_display.clone(),
                }
            })
            .collect();

        // UpdateTestControls (non-persistent parts; TestResult text/tone are updated in refresh_ui).
        let can_start = runtime_error.is_none()
            && self.test_target.is_some()
            && !self.busy
            && ProxyTester::can_run_test(draft);
        let (test_enabled, test_label) = if self.test_running {
            (runtime_error.is_none(), "取消测试".to_string())
        } else {
            (can_start, "测试连接".to_string())
        };
        let test_target_note = match &self.test_target {
            Some(t) => format!("{} · 仅点击时经代理测试，不写环境", t.describe_for_ui(self.runtime.is_isolated)),
            None => "当前环境未启用测试连接".to_string(),
        };
        let test_tooltip = if let Some(err) = &self.test_target_error {
            err.clone()
        } else if self.test_running {
            "点击取消正在进行的测试".to_string()
        } else if can_start {
            "按当前草稿测试已启用通道；只发起网络连接，不写入环境变量、不保存配置、不回退直连".to_string()
        } else if !draft.enabled {
            "请先开启总开关草稿并启用至少一个要测试的通道（测试本身不写入环境）".to_string()
        } else {
            "请修正已启用通道的地址、端口或认证用户名后再测试".to_string()
        };

        let discard_enabled = runtime_error.is_none() && !self.busy && (draft != saved || !view.has_saved_config);
        let state_blocked =
            view.state_corrupted || view.needs_recovery || self.busy || runtime_error.is_some();
        let apply_enabled = runtime_error.is_none()
            && !self.busy
            && valid
            && !state_blocked
            && view.unsupported_type_vars.is_empty()
            && (dirty || write_count > 0 || has_actionable_conflict);
        let apply_label = if self.last_failed {
            "重试应用"
        } else if !draft.enabled {
            if view.owned { "应用停用" } else { "保存停用配置" }
        } else if !view.owned {
            "应用启用"
        } else {
            "应用更改"
        }
        .to_string();

        let auto_start_error_visible = !self.auto_start_error.trim().is_empty();
        let (theme, theme_index) = match draft.theme.as_str() {
            "light" => ("light".to_string(), 1),
            "dark" => ("dark".to_string(), 2),
            _ => ("system".to_string(), 0),
        };

        let data_path_note = if let Some(err) = runtime_error {
            err.to_string()
        } else if self.runtime.is_isolated {
            format!(
                "当前为隔离验证运行：数据目录 {}，环境键 HKCU\\{}（不触碰真实用户环境，不广播）。",
                self.runtime.data_dir.to_string_lossy(),
                self.runtime.env_sub_key
            )
        } else {
            format!(
                "新版数据目录：{}（独立路径；不读取、不迁移、不覆盖旧版 %APPDATA%\\ProxyEnv 配置）。",
                self.runtime.data_dir.to_string_lossy()
            )
        };
        let connection_test_note = match &self.test_target {
            Some(t) if t.is_loopback_fixture => {
                "当前为隔离回环验证：「测试连接」只向上述 127.0.0.1 本机夹具端点发请求，不访问公网。".to_string()
            }
            Some(_) => format!(
                "「测试连接」仅在点击时读取当前草稿，分别测试已启用的 HTTP/HTTPS 与 SOCKS 通道：经对应代理访问固定目标 {}（预期 HTTP 204），会把目标域名交给代理，不经 NO_PROXY 绕行、不跟随重定向、不回退直连、不跳过 TLS 证书校验、不写环境或保存配置。取消方式：运行中再点按钮、修改草稿、放弃更改或关闭窗口。",
                ProxyTestTarget::FIXED_PUBLIC_TARGET_URL
            ),
            None => format!(
                "{}（正常生产模式不使用隔离回环配置。）",
                self.test_target_error.as_deref().unwrap_or("")
            ),
        };

        // SyncTrayState
        let tray_enabled = view.has_saved_config && view.saved_config.enabled;
        let tray_can_toggle = !self.busy
            && self.dialog.is_none()
            && !self.window_closed
            && !self.exiting
            && runtime_error.is_none()
            && !view.state_corrupted
            && !view.needs_recovery
            && (!view.has_saved_config || draft == &view.saved_config);

        UiSnapshot {
            window_title,
            mode_badge_text,
            mode_badge_tone,
            actual_text,
            actual_tone,
            scope_text,
            saved_info_text,
            saved_info_tone,
            power_on: draft.enabled,
            power_hint,
            http_on: draft.http,
            http_off_text: if draft.enabled { "" } else { "启用时使用" }.to_string(),
            host_header,
            host_enabled: uses_http,
            port_enabled: uses_http,
            socks_on: draft.socks,
            scheme_index: if draft.scheme == "socks5" { 0 } else { 1 },
            scheme_enabled: draft.socks,
            reuse_on: draft.reuse,
            reuse_enabled: draft.socks,
            socks_fields_visible: !draft.reuse,
            socks_host_enabled: draft.socks && !draft.reuse,
            socks_port_enabled: draft.socks && !draft.reuse,
            auth_on: draft.auth,
            auth_state_text: if draft.auth { "草稿已启用" } else { "未启用" }.to_string(),
            auth_panel_expanded: self.auth_panel_expanded,
            username_enabled: draft.auth,
            password_enabled: draft.auth,
            host_error,
            port_error,
            socks_host_error,
            socks_port_error,
            bypass_error,
            auth_error,
            banner_open: self.banner_open,
            banner_severity: self.banner_severity,
            banner_message: self.banner_message.clone(),
            show_recover_button: view.needs_recovery,
            show_reset_state_button: view.state_corrupted,
            preview_title,
            changes_text,
            changes_tone,
            summary_visible,
            preview_rows,
            preview_help,
            current_rows,
            test_enabled,
            test_label,
            test_tooltip,
            test_target_note,
            test_result_text: self.test_result_text.clone(),
            test_result_tone: self.test_result_tone,
            http_test_visible: self.http_test_visible,
            http_test_text: self.http_test_text.clone(),
            http_test_tone: self.http_test_tone,
            socks_test_visible: self.socks_test_visible,
            socks_test_text: self.socks_test_text.clone(),
            socks_test_tone: self.socks_test_tone,
            discard_enabled,
            apply_enabled,
            apply_label,
            status_text: self.status_text.clone(),
            status_tone: self.status_tone,
            auto_start_enabled: runtime_error.is_none(),
            auto_start_on: self.auto_start_on,
            auto_start_error: self.auto_start_error.clone(),
            auto_start_error_visible,
            theme,
            theme_index,
            data_path_note,
            connection_test_note,
            draft: draft.clone(),
            draft_epoch: self.draft_epoch,
            dialog: self.dialog.clone(),
            tray_enabled,
            tray_can_toggle,
            tray_available: self.tray_available && Self::tray_feature_enabled(&self.runtime),
        }
    }

    pub fn draft(&self) -> ProxyConfig { self.draft.clone() }
    pub fn engine(&self) -> &ProxyEngine { &self.engine }
    pub fn current_view(&self) -> &EngineView { &self.view }

    // Draft edits (`Changed`: cancel active test with clearResults=true, lastFailed=false, Refresh()).
    pub fn set_power(&mut self, on: bool) {
        if !self.can_interact() {
            return;
        }
        self.draft.enabled = on;
        self.changed();
    }
    pub fn set_http(&mut self, on: bool) {
        if !self.can_interact() {
            return;
        }
        self.draft.http = on;
        self.changed();
    }
    pub fn set_socks(&mut self, on: bool) {
        if !self.can_interact() {
            return;
        }
        self.draft.socks = on;
        self.changed();
    }
    pub fn set_scheme(&mut self, scheme: &str) {
        if !self.can_interact() {
            return;
        }
        self.draft.scheme = if scheme.eq_ignore_ascii_case("socks5") { "socks5" } else { "socks5h" }.to_string();
        self.changed();
    }
    pub fn set_reuse(&mut self, reuse: bool) {
        if !self.can_interact() {
            return;
        }
        self.draft.reuse = reuse;
        self.changed();
    }
    pub fn set_auth(&mut self, on: bool) {
        if !self.can_interact() {
            return;
        }
        self.draft.auth = on;
        self.changed();
    }
    pub fn set_http_host(&mut self, text: &str) {
        if !self.can_interact() {
            return;
        }
        self.draft.http_address.host = text.to_string();
        self.changed();
    }
    pub fn set_http_port(&mut self, text: &str) {
        if !self.can_interact() {
            return;
        }
        self.draft.http_address.port = text.to_string();
        self.changed();
    }
    pub fn set_socks_host(&mut self, text: &str) {
        if !self.can_interact() {
            return;
        }
        self.draft.socks_address.host = text.to_string();
        self.changed();
    }
    pub fn set_socks_port(&mut self, text: &str) {
        if !self.can_interact() {
            return;
        }
        self.draft.socks_address.port = text.to_string();
        self.changed();
    }
    pub fn set_bypass(&mut self, text: &str) {
        if !self.can_interact() {
            return;
        }
        self.draft.bypass = text.to_string();
        self.changed();
    }
    pub fn set_username(&mut self, text: &str) {
        if !self.can_interact() {
            return;
        }
        self.draft.username = text.to_string();
        self.changed();
    }
    pub fn set_password(&mut self, text: &str) {
        if !self.can_interact() {
            return;
        }
        self.draft.password = text.to_string();
        self.changed();
    }
    pub fn set_theme_index(&mut self, index: usize) {
        // ThemeChanged: no CancelActiveTest, no lastFailed reset; theme is part of draft.
        if !self.can_interact() {
            return;
        }
        self.draft.theme = match index {
            1 => "light".to_string(),
            2 => "dark".to_string(),
            _ => "system".to_string(),
        };
        self.refresh_ui();
    }
    pub fn set_auth_panel_expanded(&mut self, expanded: bool) {
        // Local expander state only; does not touch draft.auth or trigger Changed.
        self.auth_panel_expanded = expanded;
    }

    pub fn discard(&mut self) {
        if self.busy || !self.can_interact() {
            return;
        }
        self.last_failed = false;
        let saved = self.engine.reload_saved(None).saved_config;
        self.load_draft(saved);
        self.status_text = if self.view.has_saved_config {
            "已放弃草稿修改并重新加载已保存配置。".to_string()
        } else {
            "已恢复为默认草稿（尚未保存配置）。".to_string()
        };
    }

    pub fn refresh_external(&mut self) {
        if self.busy || !self.can_interact() {
            return;
        }
        self.refresh_ui();
        self.status_text = "已只读刷新 Windows 当前变量。".to_string();
    }

    pub fn begin_apply(&mut self) {
        // Fail closed when runtime isolation parameters are invalid (Apply button is disabled in UI).
        if self.runtime.configuration_error.is_some()
            || self.busy
            || self.dialog.is_some()
            || !self.can_interact()
        {
            return;
        }
        self.cancel_active_test(true);
        self.busy = true;
        self.last_failed = false;
        self.refresh_ui();
        self.start_apply_flow(self.draft.clone(), false);
    }

    pub fn begin_recover(&mut self) {
        if self.runtime.configuration_error.is_some() || self.busy || !self.can_interact() {
            return;
        }
        self.busy = true;
        self.refresh_ui();
        let result = self.engine.recover_pending();
        self.last_failed = !result.is_success();
        self.busy = false;
        if result.is_success() {
            let saved = self.engine.reload_saved(None).saved_config;
            self.load_draft(saved);
        } else {
            self.refresh_ui();
        }
        self.status_tone = if result.is_success() { Tone::Success } else { Tone::Error };
        self.status_text = if result.is_success() { "恢复完成" } else { "恢复未完成" }.to_string();
        self.show_banner(if result.is_success() { Tone::Success } else { Tone::Error }, result.message);
    }

    pub fn begin_reset_state(&mut self) {
        if self.busy || !self.can_interact() || self.dialog.is_some() {
            return;
        }
        // busy stays false while the confirmation dialog is open (C# ResetStateClick).
        self.dialog = Some(DialogView {
            kind: DialogKind::ResetState,
            title: "备份损坏的状态文件？".to_string(),
            message: "损坏的 state.json 将被重命名为 state.json.corrupt-时间.bak 保留，不会删除。Windows 环境变量完全不会被修改；之后不再追踪旧接管关系，下次启用按当前环境重新快照。".to_string(),
            primary_label: "备份并重建".to_string(),
            secondary_label: None,
            close_label: Some("取消".to_string()),
        });
    }

    pub fn open_preferences(&mut self) {
        if !self.can_interact() || self.dialog.is_some() {
            return;
        }
        self.dialog = Some(DialogView {
            kind: DialogKind::Preferences,
            title: "设置".to_string(),
            message: String::new(),
            primary_label: "完成".to_string(),
            secondary_label: None,
            close_label: None,
        });
        self.refresh_ui();
    }

    pub fn dialog_primary(&mut self) {
        if !self.can_interact() {
            return;
        }
        let Some(kind) = self.dialog.as_ref().map(|d| d.kind) else { return };
        match kind {
            DialogKind::ConfigBackup => {
                let Some(p) = self.pending_apply.as_mut() else { return };
                if p.stage != ApplyStage::AwaitConfigBackup {
                    return;
                }
                self.dialog = None;
                p.confirm_config_backup = true;
                p.stage = ApplyStage::RunEngine;
                self.step_apply_flow();
            }
            DialogKind::ExternalConflict => {
                let Some(p) = self.pending_apply.as_mut() else { return };
                if p.stage != ApplyStage::AwaitExternalConflict {
                    return;
                }
                self.dialog = None;
                p.mode = ConflictMode::KeepExternal;
                p.stage = ApplyStage::RunEngine;
                self.step_apply_flow();
            }
            DialogKind::ConcurrentReload => {
                let Some(p) = self.pending_apply.as_ref() else { return };
                if p.stage != ApplyStage::AwaitConcurrentReload {
                    return;
                }
                let is_tray = p.is_tray_toggle;
                self.dialog = None;
                let saved = self.engine.reload_saved(None).saved_config;
                self.load_draft(saved);
                let result = self.pending_apply.as_ref().and_then(|p| p.last_result.clone());
                self.finish_apply_flow(
                    ApplyFlowOutcome {
                        result,
                        status_text: Some("已重新加载最新保存配置与修订基准；请确认草稿后再点击应用。".to_string()),
                        status_tone: Some(Tone::Note),
                        last_failed: false,
                        banner_text: None,
                        banner_severity: Tone::Note,
                    },
                    is_tray,
                );
            }
            DialogKind::ResetState => {
                self.dialog = None;
                self.busy = true;
                self.refresh_ui();
                let result = self.engine.backup_and_reset_corrupted_state();
                self.last_failed = !result.is_success();
                self.busy = false;
                let saved = self.engine.reload_saved(None).saved_config;
                self.load_draft(saved);
                self.status_tone = if result.is_success() { Tone::Success } else { Tone::Error };
                self.status_text = if result.is_success() { "状态文件已备份重建" } else { "备份失败" }.to_string();
                self.show_banner(if result.is_success() { Tone::Warning } else { Tone::Error }, result.message);
            }
            DialogKind::Preferences => {
                self.dialog = None;
                if self.can_interact() {
                    self.refresh_ui();
                }
            }
        }
    }

    pub fn dialog_secondary(&mut self) {
        if !self.can_interact() {
            return;
        }
        let Some(kind) = self.dialog.as_ref().map(|d| d.kind) else { return };
        if kind != DialogKind::ExternalConflict {
            return; // no secondary button on other dialogs
        }
        let Some(p) = self.pending_apply.as_mut() else { return };
        if p.stage != ApplyStage::AwaitExternalConflict {
            return;
        }
        self.dialog = None;
        p.mode = ConflictMode::Overwrite;
        p.stage = ApplyStage::RunEngine;
        self.step_apply_flow();
    }

    pub fn close_dialog_cancel(&mut self) {
        if !self.can_interact() {
            return;
        }
        let Some(kind) = self.dialog.as_ref().map(|d| d.kind) else { return };
        self.dialog = None;
        match kind {
            DialogKind::ConfigBackup => {
                self.finish_apply_flow(ApplyFlowOutcome::empty(), self.pending_is_tray());
            }
            DialogKind::ExternalConflict => {
                self.finish_apply_flow(
                    ApplyFlowOutcome {
                        result: None,
                        status_text: Some("已取消应用，环境变量未改动。".to_string()),
                        status_tone: Some(Tone::Note),
                        last_failed: false,
                        banner_text: None,
                        banner_severity: Tone::Note,
                    },
                    self.pending_is_tray(),
                );
            }
            DialogKind::ConcurrentReload => {
                let result = self.pending_apply.as_ref().and_then(|p| p.last_result.clone());
                let msg = result.as_ref().map(|r| r.message.clone()).unwrap_or_default();
                self.finish_apply_flow(
                    ApplyFlowOutcome {
                        result,
                        status_text: Some("已取消覆盖，环境未改动。".to_string()),
                        status_tone: Some(Tone::Warning),
                        last_failed: true,
                        banner_text: Some(msg),
                        banner_severity: Tone::Warning,
                    },
                    self.pending_is_tray(),
                );
            }
            DialogKind::ResetState => {
                // Cancel: close only, state untouched.
            }
            DialogKind::Preferences => {
                if self.can_interact() {
                    self.refresh_ui();
                }
            }
        }
    }

    pub fn on_auto_start_toggled(&mut self, on: bool) {
        if !self.can_interact() {
            return;
        }
        // AutoStart.IsEnabled == (runtimeConfigError == null); locked mode only reads back.
        if self.runtime.configuration_error.is_some() {
            self.auto_start_on = self.startup.read_enabled().unwrap_or(on);
            return;
        }

        let want = on;
        match self.startup.set_enabled(want) {
            Ok(()) => {
                let actual = self.startup.read_enabled().unwrap_or(want);
                self.auto_start_on = actual;
                self.auto_start_error.clear();
                self.status_tone = Tone::Success;
                self.status_text = if actual {
                    "已开启开机自启（登录后以 --startup 静默启动到托盘，启动只读）。".to_string()
                } else {
                    "已关闭开机自启。".to_string()
                };
            }
            Err(err) => {
                let message = if err.trim().is_empty() {
                    "保存开机自启设置失败，请稍后重试。".to_string()
                } else {
                    err
                };
                self.auto_start_on = self.startup.read_enabled().unwrap_or(!want);
                self.auto_start_error = message.clone();
                self.status_tone = Tone::Error;
                self.status_text = message;
            }
        }
    }

    /// Test button click: if running -> cancel ("已取消本次测试。"), else start background test on exact draft snapshot.
    /// Worker thread sends `Vec<ChannelTestResult>` to internal mpsc channel; `poll()` applies results.
    pub fn on_test_clicked(&mut self) {
        if self.test_running {
            self.cancel_active_test(false);
            self.test_just_canceled = true;
            self.test_result_text = "已取消本次测试。".to_string();
            self.test_result_tone = Tone::Note;
            self.refresh_ui();
            return;
        }

        let draft = self.draft.clone(); // exact draft snapshot at click time
        if self.runtime.configuration_error.is_some()
            || self.test_target.is_none()
            || !ProxyTester::can_run_test(&draft)
            || self.busy
            || !self.can_interact()
        {
            return;
        }

        self.cancel_active_test(true);
        let gen = self.test_generation; // CancelActiveTest incremented it; use it as this run's generation
        let cancel = TestCancellation::new();
        self.test_cancel = Some(cancel.clone());
        self.test_running = true;

        let channels = ProxyTester::enabled_channels(&draft);
        self.http_test_visible = channels.contains(&ProxyTestChannel::Http);
        self.socks_test_visible = channels.contains(&ProxyTestChannel::Socks);
        self.http_test_tone = Tone::Note;
        self.socks_test_tone = Tone::Note;
        self.http_test_text = "HTTP/HTTPS：正在通过草稿代理测试目标…".to_string();
        self.socks_test_text = "SOCKS：正在通过草稿代理测试目标…".to_string();
        self.test_result_text = "正在测试（目标见下方说明；不修改环境与配置）…".to_string();
        self.test_result_tone = Tone::Note;
        self.refresh_ui();

        let Some(target) = self.test_target.clone() else {
            self.cancel_active_test(true);
            self.refresh_ui();
            return;
        };
        let tx = self.test_tx.clone();
        std::thread::spawn(move || {
            let results = ProxyTester::new().run(&draft, &target, &cancel);
            let _ = tx.send((gen, results));
        });
    }

    /// Called periodically (e.g. every 50 ms) by `ui.rs`; drains finished test results, applies generation check.
    /// Returns true if snapshot changed.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        loop {
            match self.test_rx.try_recv() {
                Ok((gen, results)) => {
                    // Never write back results from superseded/canceled/closed runs.
                    if self.window_closed || self.exiting || gen != self.test_generation || !self.test_running {
                        continue;
                    }
                    self.test_cancel = None;
                    self.test_running = false;

                    if results.is_empty() {
                        self.has_test_results = false;
                        self.http_test_visible = false;
                        self.socks_test_visible = false;
                        self.test_result_text = "测试已取消，未返回结果。".to_string();
                        self.test_result_tone = Tone::Note;
                        self.refresh_ui();
                        changed = true;
                        continue;
                    }

                    for r in &results {
                        let text = format!("{}：{}", r.channel.channel_label(), r.summary);
                        let tone = if r.success {
                            Tone::Success
                        } else if r.failure_kind == Some(ProxyTestFailureKind::Cancelled) {
                            Tone::Note
                        } else {
                            Tone::Error
                        };
                        match r.channel {
                            ProxyTestChannel::Http => {
                                self.http_test_text = text;
                                self.http_test_tone = tone;
                                self.http_test_visible = true;
                            }
                            ProxyTestChannel::Socks => {
                                self.socks_test_text = text;
                                self.socks_test_tone = tone;
                                self.socks_test_visible = true;
                            }
                        }
                    }

                    let ok_count = results.iter().filter(|r| r.success).count();
                    self.has_test_results = true;
                    self.test_result_text = if ok_count == results.len() {
                        format!("测试完成：{ok_count}/{} 个通道通过（按草稿测试，未写入环境）", results.len())
                    } else if ok_count > 0 {
                        format!("测试完成：{ok_count}/{} 个通道通过，其余未通过（未回退直连）", results.len())
                    } else {
                        "测试完成：已测通道未通过（未回退直连，未写环境）".to_string()
                    };
                    self.test_result_tone = if ok_count == results.len() { Tone::Success } else { Tone::Warning };
                    self.refresh_ui();
                    changed = true;
                }
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }
        changed
    }

    /// `HideWindowToTray()` body (after HWND already hidden by native subclass): cancel test clearResults, close dialogs as None, sync tray.
    pub fn on_window_hidden_to_tray(&mut self) {
        self.cancel_active_test(true);
        // Close open dialogs silently without pushing any Show/Activate effect (window must stay hidden).
        self.dialog = None;
        self.pending_apply = None;
        self.busy = false;
        self.window_hidden = true;
        self.refresh_ui();
    }

    /// Tray commands: 1001 open -> ShowAndActivateWindow effect; 1002 toggle -> ToggleFromTray gates & flow; 1003 exit -> ExitApp effect.
    pub fn on_tray_command(&mut self, command: u16) {
        match command {
            1001 => {
                // OpenFromTray -> ShowAndActivateWindow() (C# calls SyncTrayState only, NOT Refresh(), so Status is preserved).
                self.show_and_activate_window();
            }
            1002 => self.toggle_from_tray(),
            1003 => {
                // ExitFromTray
                if self.exiting || self.window_closed {
                    return;
                }
                self.exiting = true;
                self.cancel_active_test(false);
                self.dialog = None;
                self.pending_apply = None;
                self.busy = false;
                self.effects.push(UiEffect::ExitApp);
            }
            _ => {}
        }
    }

    pub fn set_tray_available(&mut self, available: bool) {
        if self.window_closed || self.exiting {
            return;
        }
        self.tray_available = available;
        // C# OnTrayAvailabilityChanged calls SyncTrayState only (not Refresh()), preserving status text.
        // Explorer restart or shell loss must never leave a hidden window unreachable.
        if !available && Self::tray_feature_enabled(&self.runtime) && self.window_hidden {
            self.show_and_activate_window();
        }
    }

    /// True window close (non-tray close or ExitApp): cancels test, marks closed so no late state writes.
    pub fn on_window_closed(&mut self) {
        if self.window_closed {
            return;
        }
        self.window_closed = true;
        self.exiting = true;
        self.test_generation += 1;
        if let Some(c) = self.test_cancel.take() {
            c.cancel();
        }
        self.test_running = false;
        self.dialog = None;
        self.pending_apply = None;
        self.busy = false;
        // snapshot() computes tray_can_toggle=false when window_closed/exiting; no extra Refresh needed.
    }

    pub fn take_effects(&mut self) -> Vec<UiEffect> {
        std::mem::take(&mut self.effects)
    }

    // ------------------------------------------------------------------
    // Internal helpers
    // ------------------------------------------------------------------

    fn can_interact(&self) -> bool {
        !self.window_closed && !self.exiting
    }

    fn cancel_active_test(&mut self, clear_results: bool) {
        self.test_generation = self.test_generation.wrapping_add(1); // invalidate in-flight continuations
        if let Some(c) = self.test_cancel.take() {
            c.cancel();
        }
        let was_running = self.test_running;
        self.test_running = false;
        self.test_just_canceled = false;
        if clear_results {
            self.has_test_results = false;
            self.http_test_visible = false;
            self.socks_test_visible = false;
            if was_running {
                self.test_just_canceled = true;
                self.test_result_text = "测试已取消（草稿或状态已变更）。".to_string();
                self.test_result_tone = Tone::Note;
            }
        }
    }

    fn changed(&mut self) {
        self.cancel_active_test(true);
        self.last_failed = false;
        self.refresh_ui();
    }

    fn load_draft(&mut self, c: ProxyConfig) {
        self.cancel_active_test(true);
        let mut next = c.clone();
        // Controls round-trip via SelectedIndex / SelectedIndex==0 in Draft().
        next.scheme = if c.scheme == "socks5" { "socks5".to_string() } else { "socks5h".to_string() };
        next.theme = match c.theme.as_str() {
            "light" => "light".to_string(),
            "dark" => "dark".to_string(),
            _ => "system".to_string(),
        };
        self.draft = next;
        self.auth_panel_expanded = c.auth;
        self.draft_epoch = self.draft_epoch.wrapping_add(1);
        self.refresh_ui();
    }

    fn refresh_ui(&mut self) {
        let draft = self.draft.clone();
        self.view = self.engine.refresh(Some(&draft));
        let view = &self.view;

        let dirty = !view.has_saved_config || draft != view.saved_config;
        let write_count = view.variables.iter().filter(|v| v.would_write).count();
        let has_actionable_conflict = !view.actionable_conflicts.is_empty();
        let valid = draft.is_valid();
        let state_blocked = view.state_corrupted
            || view.needs_recovery
            || self.busy
            || self.runtime.configuration_error.is_some();

        self.status_tone = if !valid || state_blocked {
            Tone::Error
        } else if dirty || write_count > 0 || has_actionable_conflict {
            Tone::Warning
        } else {
            Tone::Note
        };
        self.status_text = if self.runtime.configuration_error.is_some() {
            "隔离参数无效，已锁定写入"
        } else if !valid {
            "请修正草稿配置"
        } else if view.state_corrupted {
            "请先处理上方状态提示"
        } else if view.needs_recovery {
            "请先完成恢复"
        } else if dirty {
            "草稿尚未保存/应用"
        } else if write_count > 0 {
            "环境变量有差异待写入"
        } else if has_actionable_conflict {
            "有外部修改待处理（点应用选择方式）"
        } else {
            ""
        }
        .to_string();

        self.update_state_banner();

        // UpdateTestControls TestResult branch (preserves result/cancel text unless reset conditions hold).
        if self.test_target_error.is_some() && !self.test_running {
            self.test_result_text = self.test_target_error.clone().unwrap_or_default();
            self.test_result_tone = Tone::Warning;
        } else if !self.test_running && !self.has_test_results && !self.test_just_canceled {
            self.test_result_text = if self.test_target.is_none() {
                "测试连接不可用"
            } else {
                "测试连接：按点击时草稿分别测试已启用通道"
            }
            .to_string();
            self.test_result_tone = Tone::Note;
        }
    }

    fn update_state_banner(&mut self) {
        let view = &self.view;
        if let Some(err) = &self.runtime.configuration_error {
            self.show_banner(Tone::Error, err.clone());
        } else if view.state_corrupted {
            self.show_banner(Tone::Error, view.state_warning.clone().unwrap_or_else(|| "环境状态异常。".to_string()));
        } else if view.needs_recovery {
            self.show_banner(
                Tone::Warning,
                "存在未完成或未完整回滚的更改，恢复信息已保留。为保护现场，启动与预览均未改动环境；请点击「立即恢复」完成回滚。".to_string(),
            );
        } else if view.config_corrupted {
            self.show_banner(Tone::Warning, view.config_warning.clone().unwrap_or_else(|| "配置文件损坏。".to_string()));
        } else if view.has_external_changes || !view.actionable_conflicts.is_empty() {
            let names = if !view.actionable_conflicts.is_empty() {
                view.actionable_conflicts.join("、")
            } else {
                view.variables
                    .iter()
                    .filter(|v| v.externally_changed)
                    .map(|v| v.name.as_str())
                    .collect::<Vec<_>>()
                    .join("、")
            };
            self.show_banner(
                Tone::Warning,
                format!("以下接管变量被外部修改：{names}。可点击「应用」选择覆盖或保留；停用会保留外部修改并恢复其余仍由本应用控制的变量。"),
            );
        } else if !view.unsupported_type_vars.is_empty() {
            self.show_banner(
                Tone::Error,
                format!(
                    "以下变量不是字符串类型（{}），启用/更新已阻止。可将总开关关闭后点「应用停用」：外部非字符串值会被保留，其余仍由本应用控制的变量会恢复原值。",
                    view.unsupported_type_vars.join("、")
                ),
            );
        } else {
            self.banner_open = false;
        }
    }

    fn show_banner(&mut self, tone: Tone, message: String) {
        self.banner_severity = tone;
        self.banner_message = message;
        self.banner_open = true;
    }

    fn show_and_activate_window(&mut self) {
        if self.window_closed || self.exiting {
            return;
        }
        self.window_hidden = false;
        self.effects.push(UiEffect::ShowAndActivateWindow);
    }

    fn show_and_activate_if_hidden(&mut self) {
        if self.window_hidden && !self.window_closed && !self.exiting {
            self.window_hidden = false;
            self.effects.push(UiEffect::ShowAndActivateWindowIfHidden);
        }
    }

    // --- Apply flow (RunApplyFlowAsync + caller continuation) ---

    fn start_apply_flow(&mut self, apply_draft: ProxyConfig, is_tray_toggle: bool) {
        self.pending_apply = Some(PendingApply {
            apply_draft,
            is_tray_toggle,
            confirm_config_backup: false,
            mode: ConflictMode::Fail,
            confirmed_token: None,
            stage: ApplyStage::CheckConfigBackup,
            last_result: None,
        });
        self.step_apply_flow();
    }

    fn step_apply_flow(&mut self) {
        loop {
            if self.window_closed || self.exiting {
                self.pending_apply = None;
                self.dialog = None;
                self.busy = false;
                return;
            }
            let Some(stage) = self.pending_apply.as_ref().map(|p| p.stage) else {
                self.busy = false;
                return;
            };
            match stage {
                ApplyStage::CheckConfigBackup => {
                    if self.view.config_corrupted {
                        self.show_and_activate_if_hidden();
                        if let Some(p) = self.pending_apply.as_mut() {
                            p.stage = ApplyStage::AwaitConfigBackup;
                        }
                        self.dialog = Some(DialogView {
                            kind: DialogKind::ConfigBackup,
                            title: "配置文件损坏".to_string(),
                            message: "config.json 无法解析或凭据无法解密。继续应用会先将原文件原样备份为 config.json.corrupt-时间.bak，再保存新配置。是否继续？".to_string(),
                            primary_label: "备份并应用".to_string(),
                            secondary_label: None,
                            close_label: Some("取消".to_string()),
                        });
                        return;
                    }
                    if let Some(p) = self.pending_apply.as_mut() {
                        p.stage = ApplyStage::RunEngine;
                    }
                }
                ApplyStage::RunEngine => {
                    let Some(p) = self.pending_apply.as_ref() else { return };
                    let result = self.engine.apply(
                        &p.apply_draft,
                        p.mode,
                        p.confirm_config_backup,
                        false,
                        p.confirmed_token.as_ref(),
                    );

                    if result.status == ApplyStatus::Conflict {
                        let valid_token = result.token.as_ref().filter(|t| !t.items.is_empty()).cloned();
                        let Some(token) = valid_token else {
                            let is_tray = p.is_tray_toggle;
                            self.finish_apply_flow(
                                ApplyFlowOutcome {
                                    result: None,
                                    status_text: Some("外部冲突已变化或消失，本次未写入。请查看最新现值。".to_string()),
                                    status_tone: Some(Tone::Note),
                                    last_failed: false,
                                    banner_text: None,
                                    banner_severity: Tone::Note,
                                },
                                is_tray,
                            );
                            return;
                        };
                        let names = token.items.iter().map(|i| i.name.as_str()).collect::<Vec<_>>().join("、");
                        let message = format!(
                            "本次确认仅对应变量：{names}。\n{}\n\n「保留外部值」：跳过这些变量且不再接管（以后停用也不动它们）。\n「覆盖外部修改」：用草稿目标覆盖，首次接管的原快照不变。\n（若确认期间变量集合或数值再变，会要求重新确认，绝不覆盖未确认值。）",
                            result.message
                        );
                        if let Some(p) = self.pending_apply.as_mut() {
                            p.confirmed_token = Some(token);
                            p.last_result = Some(result);
                            p.stage = ApplyStage::AwaitExternalConflict;
                        }
                        self.show_and_activate_if_hidden();
                        self.dialog = Some(DialogView {
                            kind: DialogKind::ExternalConflict,
                            title: "接管变量存在外部修改".to_string(),
                            message,
                            primary_label: "保留外部值".to_string(),
                            secondary_label: Some("覆盖外部修改".to_string()),
                            close_label: Some("取消".to_string()),
                        });
                        return;
                    }

                    if result.status == ApplyStatus::ConcurrentModified {
                        let message = format!("{}\n是否重新加载最新保存配置与状态？", result.message);
                        if let Some(p) = self.pending_apply.as_mut() {
                            p.last_result = Some(result);
                            p.stage = ApplyStage::AwaitConcurrentReload;
                        }
                        self.show_and_activate_if_hidden();
                        self.dialog = Some(DialogView {
                            kind: DialogKind::ConcurrentReload,
                            title: "其他实例已修改状态".to_string(),
                            message,
                            primary_label: "重新加载".to_string(),
                            secondary_label: None,
                            close_label: Some("取消".to_string()),
                        });
                        return;
                    }

                    let is_success = result.is_success();
                    let rolled_back = result.rolled_back;
                    let is_tray = p.is_tray_toggle;
                    let target_enabled = p.apply_draft.enabled;
                    let tone = if is_success {
                        Tone::Success
                    } else if rolled_back {
                        Tone::Warning
                    } else {
                        Tone::Error
                    };
                    let text = if is_success {
                        (if is_tray {
                            if target_enabled { "已从托盘启用代理并保存" } else { "已从托盘停用代理并保存" }
                        } else if target_enabled {
                            "已应用并保存"
                        } else {
                            "已处理停用配置"
                        })
                        .to_string()
                    } else {
                        let base = if rolled_back { "失败 · 已回滚" } else { "未生效" };
                        if is_tray { format!("{base}：{}", result.message) } else { base.to_string() }
                    };
                    let mut banner_text = None;
                    let mut banner_tone = Tone::Note;
                    if !is_success
                        || result.env_mutations > 0
                        || result.message.contains("保留")
                        || result.message.contains("备份")
                    {
                        banner_text = Some(result.message.clone());
                        banner_tone = if is_success {
                            Tone::Success
                        } else if rolled_back {
                            Tone::Warning
                        } else {
                            Tone::Error
                        };
                    }

                    self.finish_apply_flow(
                        ApplyFlowOutcome {
                            result: Some(result),
                            status_text: Some(text),
                            status_tone: Some(tone),
                            last_failed: !is_success,
                            banner_text,
                            banner_severity: banner_tone,
                        },
                        is_tray,
                    );
                    return;
                }
                ApplyStage::AwaitConfigBackup
                | ApplyStage::AwaitExternalConflict
                | ApplyStage::AwaitConcurrentReload => {
                    // Waiting for modal dialog response; busy stays true while dialog is open.
                    return;
                }
            }
        }
    }

    fn pending_is_tray(&self) -> bool {
        self.pending_apply.as_ref().is_some_and(|p| p.is_tray_toggle)
    }

    fn finish_apply_flow(&mut self, outcome: ApplyFlowOutcome, is_tray_toggle: bool) {
        self.busy = false;
        self.pending_apply = None;
        self.dialog = None;
        if self.window_closed || self.exiting {
            return;
        }

        if is_tray_toggle && outcome.result.as_ref().is_some_and(|r| r.is_success()) {
            let saved = self.engine.reload_saved(None).saved_config;
            self.load_draft(saved);
        }

        self.last_failed = outcome.last_failed;
        self.refresh_ui();
        if let Some(tone) = outcome.status_tone {
            self.status_tone = tone;
        }
        if let Some(text) = outcome.status_text {
            self.status_text = text;
        }
        if let Some(banner) = outcome.banner_text {
            self.show_banner(outcome.banner_severity, banner);
        }
        if is_tray_toggle
            && (outcome.last_failed || outcome.result.as_ref().is_some_and(|r| !r.is_success()))
        {
            self.show_and_activate_if_hidden();
        }
    }

    // --- Tray ---

    fn set_lifecycle_status(&mut self, tone: Tone, text: &str, with_banner: bool) {
        if self.window_closed || self.exiting {
            return;
        }
        self.status_tone = tone;
        self.status_text = text.to_string();
        if with_banner {
            self.show_banner(if tone == Tone::Error { Tone::Error } else { Tone::Warning }, text.to_string());
        }
    }

    fn toggle_from_tray(&mut self) {
        if !Self::tray_feature_enabled(&self.runtime)
            || !self.can_interact()
            || self.busy
            || self.dialog.is_some()
        {
            return;
        }

        let fresh = self.engine.reload_saved(None);
        if self.runtime.configuration_error.is_some() {
            self.refresh_ui();
            self.show_and_activate_window();
            self.set_lifecycle_status(Tone::Error, "隔离参数无效，托盘启停已锁定。", false);
            return;
        }

        if fresh.config_corrupted || !fresh.has_saved_config || fresh.state_corrupted || fresh.needs_recovery {
            self.refresh_ui(); // updates view/canToggle only; form draft is never reset here
            self.show_and_activate_window();
            if fresh.config_corrupted {
                self.set_lifecycle_status(
                    Tone::Error,
                    "已保存配置文件损坏：请在主窗口查看提示并确认处理后再切换，托盘本次未做任何写入。",
                    true,
                );
            } else if !fresh.has_saved_config {
                self.set_lifecycle_status(
                    Tone::Warning,
                    "尚未保存配置：请先确认配置并点击「应用更改」后，再从托盘切换启停。",
                    true,
                );
            } else if fresh.state_corrupted {
                self.set_lifecycle_status(Tone::Error, "环境状态异常：请先处理窗口上方提示后再切换。", true);
            } else {
                self.set_lifecycle_status(
                    Tone::Warning,
                    "存在未完成的更改：请先点击「立即恢复」完成回滚后再切换。",
                    true,
                );
            }
            return;
        }

        if self.draft != fresh.saved_config {
            self.refresh_ui();
            self.show_and_activate_window();
            self.set_lifecycle_status(
                Tone::Warning,
                "草稿与已保存配置不同（含未保存修改或配置已外部变更），托盘切换已停用；请在主窗口应用或放弃更改。",
                false,
            );
            return;
        }

        let mut target = fresh.saved_config.clone();
        target.enabled = !fresh.saved_config.enabled;

        self.cancel_active_test(true);
        self.busy = true;
        self.last_failed = false;
        self.refresh_ui();
        self.start_apply_flow(target, true);
    }
}
