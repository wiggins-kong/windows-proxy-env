//! GPUI Kit main window view and native lifecycle wiring.
//! Owner: Task T6 (Wave B). Only public entry point is `pub fn run_app()`.

use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use gpui_kit::base::A11yDisabledExt;
use gpui_kit::component::input::{Input, InputContentType, InputEvent, InputState};
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::theme::{Theme, ThemeMode};
use gpui_kit::component::{ActiveTheme, IndexPath};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    App, AppContext, ClickEvent, Context, Entity, FocusHandle, FontWeight, Hsla, InteractiveElement,
    IntoElement, MouseButton, ParentElement, Render, Role, StatefulInteractiveElement,
    Styled, Subscription, TaskExt, TestSupportExt, Toggled, Window, WindowBounds, WindowOptions,
    accesskit, div, init, px, size,
};
use proxyenv_core::{AppRuntimeOptions, ProxyTestTargetResolver, StartupRegistration};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows::Win32::UI::WindowsAndMessaging::{SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER};

use crate::controller::{Controller, DialogKind, Tone, UiEffect, UiSnapshot};
use crate::native::{self, NativeEvent, COMMAND_OPEN};
use crate::single_instance::SingleInstanceScope;
use crate::tray::TrayIcon;

const MIN_WIDTH_DIP: f32 = 380.0;
const MIN_HEIGHT_DIP: f32 = 640.0;
const INITIAL_WIDTH_DIP: f32 = 960.0;
const INITIAL_HEIGHT_DIP: f32 = 660.0;

const BYPASS_NOTE: &str = "多个地址用逗号分隔；留空则不改动未接管的原 NO_PROXY，或恢复已接管的 NO_PROXY";
const AUTH_PRIVACY_NOTE: &str = "凭据用当前用户 DPAPI 加密保存在新版目录。认证 URL 写入用户环境变量后，同用户下的其他进程仍可读取；预览与外部现值均脱敏显示。";
const CURRENT_NOTE: &str = "读取自当前用户环境，只读展示并脱敏；不会自动填入草稿或在停用时写回外部修改。";
const PREF_APPLY_NOTE: &str = "仅点击「应用」才会保存新版配置并修改当前用户环境变量（HKCU\\Environment 下 4 个变量）并广播一次。点「放弃更改」恢复为磁盘已保存配置。";
/// Exact fixed text from `MainWindow.xaml` `AutoStartNote` (line 281); not in `UiSnapshot`.
const AUTO_START_NOTE_TEXT: &str = "开启后登录 Windows 自动带 --startup 启动并隐藏到系统托盘（启动只读，不自动应用或修改环境变量）。程序移动目录后请重新关闭再开启以刷新路径。主窗口点关闭会保留草稿并隐藏到托盘，完全退出请用托盘菜单「退出」。";

const SCHEME_LABELS: [&str; 2] = ["SOCKS5", "SOCKS5h"];
const THEME_LABELS: [&str; 3] = ["跟随系统", "浅色", "深色"];

// ---------------------------------------------------------------------------
// Pure layout & mapping helpers (unit tested without a window)
// ---------------------------------------------------------------------------

fn is_single_column(width: f32) -> bool {
    width < 760.0
}

fn is_compact(width: f32) -> bool {
    width < 680.0
}

fn show_bar_subtitle(width: f32) -> bool {
    width >= 440.0
}

fn scheme_label_to_value(label: &str) -> Option<&'static str> {
    match label {
        "SOCKS5" => Some("socks5"),
        "SOCKS5h" => Some("socks5h"),
        _ => None,
    }
}

fn theme_label_to_index(label: &str) -> Option<usize> {
    match label {
        "跟随系统" => Some(0),
        "浅色" => Some(1),
        "深色" => Some(2),
        _ => None,
    }
}

fn desired_theme_mode(theme_name: &str, appearance: gpui_kit::WindowAppearance) -> ThemeMode {
    match theme_name {
        "light" => ThemeMode::Light,
        "dark" => ThemeMode::Dark,
        _ => ThemeMode::from(appearance),
    }
}

fn tone_color(theme: &Theme, tone: Tone) -> Hsla {
    match tone {
        Tone::Note => theme.muted_foreground,
        Tone::Accent => theme.primary,
        Tone::Success => theme.success,
        Tone::Warning => theme.warning,
        Tone::Error => theme.danger,
    }
}

// ---------------------------------------------------------------------------
// Accessibility-first element builders
//
// Verified against local gpui 0.3.0 / accesskit_windows 0.34.0 sources:
// - `element.rs:443-457`: a node is created only when `.id(...)` AND a non-GenericContainer
//   `.role(...)` are both set.
// - `accesskit_consumer` (`node.rs:727`): `Role::Label` has `label_comes_from_value() == true`,
//   so UIA `Name` is taken from `node.value()` (`aria_value`), and `ControlType` is `Text`
//   (`accesskit_windows/src/node.rs:65`). Inner text (`String` -> `SharedString`) has no id and
//   default `a11y_role() == None` (`element.rs`), so it produces no extra accesskit node.
// - UIA `TogglePattern.Toggle()` and `InvokePattern.Invoke()` both send `Action::Click`
//   (`accesskit_windows/src/node.rs:1335` `Toggle -> self.click()`). GPUI's `handle_a11y_action`
//   (`window.rs:8072-8086`) runs registered `on_a11y_action` listeners FIRST and returns before
//   synthesizing coordinate mouse events — so our buttons/switches never miss due to scroll clip.
// ---------------------------------------------------------------------------

type UiAction = Rc<dyn Fn(&mut Window, &mut App)>;

fn text_node(
    id: &str,
    automation_id: Option<&str>,
    text: &str,
    color: Hsla,
    font_size: f32,
    bold: bool,
) -> impl IntoElement + Styled {
    let mut el = div()
        .id(id.to_string())
        .test_support()
        .role(Role::Label)
        .aria_value(text.to_string())
        .text_color(color)
        .text_size(px(font_size))
        .whitespace_normal()
        .min_w(px(2.))
        .min_h(px(14.))
        .when(bold, |d| d.font_weight(FontWeight::SEMIBOLD))
        .child(text.to_string());
    if let Some(aid) = automation_id {
        el = el.accessibility_id(aid.to_string());
    }
    el
}

fn group_node(id: &str, automation_id: &str) -> impl ParentElement + Styled + StatefulInteractiveElement + IntoElement {
    div()
        .id(id.to_string())
        .test_support()
        .role(Role::Group)
        .accessibility_id(automation_id.to_string())
}

fn button_node(
    theme: &Theme,
    id: &str,
    automation_id: Option<&str>,
    label: &str,
    aria_label: &str,
    enabled: bool,
    primary: bool,
    focus_handle: &FocusHandle,
    custom_child: Option<gpui_kit::AnyElement>,
    on_activate: UiAction,
) -> impl IntoElement {
    let fg = if !enabled {
        theme.muted_foreground
    } else if primary {
        theme.primary_foreground
    } else {
        theme.button_foreground
    };
    let bg = if !enabled {
        theme.muted
    } else if primary {
        theme.primary
    } else {
        theme.button
    };
    let border = if primary { theme.primary } else { theme.border };

    let mut el = div()
        .id(id.to_string())
        .test_support()
        .role(Role::Button)
        .aria_label(aria_label.to_string())
        .bg(bg)
        .text_color(fg)
        .border_1()
        .border_color(border)
        .rounded(px(6.))
        .px_3()
        .py_1()
        .min_h(px(32.))
        .flex()
        .items_center()
        .justify_center();

    if let Some(aid) = automation_id {
        el = el.accessibility_id(aid.to_string());
    }

    if enabled {
        el = el
            .cursor_pointer()
            .track_focus(&focus_handle.clone().tab_index(0).tab_stop(true));
        let h1 = on_activate.clone();
        el = el.on_click(move |_: &ClickEvent, window, cx| (h1)(window, cx));
        let h2 = on_activate.clone();
        el = el.on_a11y_action(accesskit::Action::Click, move |_, window, cx| (h2)(window, cx));
    }

    el = match custom_child {
        Some(child) => el.child(child),
        None => el.child(label.to_string()),
    };

    el.a11y_disabled(!enabled)
}

fn switch_node(
    theme: &Theme,
    id: &str,
    automation_id: &str,
    aria_label: &str,
    checked: bool,
    enabled: bool,
    focus_handle: &FocusHandle,
    on_toggle: UiAction,
) -> impl IntoElement {
    let track_bg = if !enabled {
        theme.muted
    } else if checked {
        theme.primary
    } else {
        theme.switch
    };
    let thumb_bg = if enabled { theme.switch_thumb } else { theme.muted_foreground };

    let thumb = div()
        .w(px(16.))
        .h(px(16.))
        .rounded(px(8.))
        .bg(thumb_bg)
        .ml(if checked { px(14.) } else { px(0.) })
        .flex_shrink_0();

    let mut el = div()
        .id(id.to_string())
        .test_support()
        .role(Role::Switch)
        .accessibility_id(automation_id.to_string())
        .aria_label(aria_label.to_string())
        .aria_toggled(if checked { Toggled::True } else { Toggled::False })
        .w(px(36.))
        .h(px(22.))
        .p(px(2.))
        .rounded(px(12.))
        .flex()
        .items_center()
        .bg(track_bg)
        .flex_shrink_0()
        .child(thumb);

    if enabled {
        el = el
            .cursor_pointer()
            .track_focus(&focus_handle.clone().tab_index(0).tab_stop(true));
        let h1 = on_toggle.clone();
        el = el.on_click(move |_: &ClickEvent, window, cx| (h1)(window, cx));
        let h2 = on_toggle.clone();
        el = el.on_a11y_action(accesskit::Action::Click, move |_, window, cx| (h2)(window, cx));
    }

    el.a11y_disabled(!enabled)
}

fn card(theme: &Theme) -> gpui_kit::Div {
    div()
        .flex().flex_col()
        .bg(theme.popover)
        .border_1()
        .border_color(theme.border)
        .rounded(px(8.))
        .p(px(12.))
        .px_4()
}

// ---------------------------------------------------------------------------
// View state
// ---------------------------------------------------------------------------

struct InputEntities {
    host: Entity<InputState>,
    port: Entity<InputState>,
    socks_host: Entity<InputState>,
    socks_port: Entity<InputState>,
    bypass: Entity<InputState>,
    username: Entity<InputState>,
    password: Entity<InputState>,
}

struct FocusSet {
    settings: FocusHandle,
    refresh_current: FocusHandle,
    recover: FocusHandle,
    reset_state: FocusHandle,
    test: FocusHandle,
    discard: FocusHandle,
    apply: FocusHandle,
    auth_header: FocusHandle,
    power: FocusHandle,
    http: FocusHandle,
    socks: FocusHandle,
    reuse: FocusHandle,
    auth: FocusHandle,
    auto_start: FocusHandle,
    dialog_primary: FocusHandle,
    dialog_secondary: FocusHandle,
    dialog_close: FocusHandle,
}

impl FocusSet {
    fn new(cx: &mut App) -> Self {
        Self {
            settings: cx.focus_handle(),
            refresh_current: cx.focus_handle(),
            recover: cx.focus_handle(),
            reset_state: cx.focus_handle(),
            test: cx.focus_handle(),
            discard: cx.focus_handle(),
            apply: cx.focus_handle(),
            auth_header: cx.focus_handle(),
            power: cx.focus_handle(),
            http: cx.focus_handle(),
            socks: cx.focus_handle(),
            reuse: cx.focus_handle(),
            auth: cx.focus_handle(),
            auto_start: cx.focus_handle(),
            dialog_primary: cx.focus_handle(),
            dialog_secondary: cx.focus_handle(),
            dialog_close: cx.focus_handle(),
        }
    }
}

struct NativeParts {
    hwnd: Option<HWND>,
    native_rx: Receiver<NativeEvent>,
    tray: Option<TrayIcon>,
    scope: Option<SingleInstanceScope>,
    tray_feature_enabled: bool,
}

pub struct ProxyView {
    controller: Controller,
    inputs: InputEntities,
    scheme_select: Entity<SelectState<Vec<String>>>,
    theme_select: Entity<SelectState<Vec<String>>>,
    focus: FocusSet,
    hwnd: Option<HWND>,
    native_rx: Receiver<NativeEvent>,
    tray: Option<TrayIcon>,
    scope: Option<SingleInstanceScope>,
    tray_feature_enabled: bool,
    weak_self: gpui_kit::WeakEntity<ProxyView>,
    exiting: bool,
    last_draft_epoch: Option<u64>,
    last_window_title: Option<String>,
    last_tray_state: Option<(bool, bool)>,
    last_close_to_tray: Option<bool>,
    syncing_inputs: bool,
    #[allow(dead_code)]
    subscriptions: Vec<Subscription>,
}

impl ProxyView {
    #[allow(clippy::too_many_arguments)]
    fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        controller: Controller,
        inputs: InputEntities,
        scheme_select: Entity<SelectState<Vec<String>>>,
        theme_select: Entity<SelectState<Vec<String>>>,
        native: NativeParts,
    ) -> Self {
        let mut subscriptions = Vec::new();

        macro_rules! subscribe_input {
            ($field:ident, $method:ident) => {{
                let entity = inputs.$field.clone();
                subscriptions.push(cx.subscribe_in(
                    &entity,
                    window,
                    move |view, state, event: &InputEvent, _window, cx| {
                        if matches!(event, InputEvent::Change) && !view.syncing_inputs {
                            let value = state.read(cx).value().to_string();
                            view.controller.$method(&value);
                            cx.notify();
                        }
                    },
                ));
            }};
        }

        subscribe_input!(host, set_http_host);
        subscribe_input!(port, set_http_port);
        subscribe_input!(socks_host, set_socks_host);
        subscribe_input!(socks_port, set_socks_port);
        subscribe_input!(bypass, set_bypass);
        subscribe_input!(username, set_username);
        subscribe_input!(password, set_password);

        subscriptions.push(cx.subscribe_in(
            &scheme_select,
            window,
            move |view, _state, event, _window, cx| {
                if let SelectEvent::Confirm(Some(value)) = event {
                    if let Some(scheme) = scheme_label_to_value(value.as_str()) {
                        view.controller.set_scheme(scheme);
                        cx.notify();
                    }
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &theme_select,
            window,
            move |view, _state, event, _window, cx| {
                if let SelectEvent::Confirm(Some(value)) = event {
                    if let Some(index) = theme_label_to_index(value.as_str()) {
                        view.controller.set_theme_index(index);
                        cx.notify();
                    }
                }
            },
        ));

        // Escape interceptor runs before key bindings (e.g. Input/Select/global Escape actions) so
        // modal dialogs always close on Esc via controller.close_dialog_cancel().
        let weak_esc = cx.entity().downgrade();
        let esc_sub = cx.intercept_keystrokes(move |event, window, app_cx| {
            if event.keystroke.key.as_str() != "escape"
                || event.keystroke.modifiers.control
                || event.keystroke.modifiers.alt
                || event.keystroke.modifiers.platform
            {
                return;
            }
            let _ = weak_esc.update(app_cx, |view, cx| {
                if !view.exiting && view.controller.snapshot().dialog.is_some() {
                    view.controller.close_dialog_cancel();
                    view.after_action(window, cx);
                    cx.stop_propagation();
                }
            });
        });
        subscriptions.push(esc_sub);

        let focus = FocusSet::new(cx);
        let weak_self = cx.entity().downgrade();
        Self {
            controller,
            inputs,
            scheme_select,
            theme_select,
            focus,
            hwnd: native.hwnd,
            native_rx: native.native_rx,
            tray: native.tray,
            scope: native.scope,
            tray_feature_enabled: native.tray_feature_enabled,
            weak_self,
            exiting: false,
            last_draft_epoch: None,
            last_window_title: None,
            last_tray_state: None,
            last_close_to_tray: None,
            syncing_inputs: false,
            subscriptions,
        }
    }

    /// Sync `InputState` text ONLY on `draft_epoch` changes so typing never resets the caret,
    /// and keep `Select` indices aligned with controller state.
    fn sync_stateful_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let snapshot = self.controller.snapshot();
        if self.last_draft_epoch != Some(snapshot.draft_epoch) {
            self.last_draft_epoch = Some(snapshot.draft_epoch);
            self.syncing_inputs = true;
            let d = &snapshot.draft;
            let values = [
                (self.inputs.host.clone(), d.http_address.host.clone()),
                (self.inputs.port.clone(), d.http_address.port.clone()),
                (self.inputs.socks_host.clone(), d.socks_address.host.clone()),
                (self.inputs.socks_port.clone(), d.socks_address.port.clone()),
                (self.inputs.bypass.clone(), d.bypass.clone()),
                (self.inputs.username.clone(), d.username.clone()),
                (self.inputs.password.clone(), d.password.clone()),
            ];
            for (entity, value) in values {
                entity.update(cx, |state, cx| {
                    if state.value().as_ref() != value.as_str() {
                        state.set_value(value, window, cx);
                    }
                });
            }
            self.syncing_inputs = false;
        }

        let scheme_idx = snapshot.scheme_index.min(1);
        let scheme_sel = self.scheme_select.read(cx).selected_index(cx);
        if scheme_sel != Some(IndexPath::new(scheme_idx)) {
            self.scheme_select.update(cx, |state, cx| {
                state.set_selected_index(Some(IndexPath::new(scheme_idx)), window, cx);
            });
        }
        let theme_idx = snapshot.theme_index.min(2);
        let theme_sel = self.theme_select.read(cx).selected_index(cx);
        if theme_sel != Some(IndexPath::new(theme_idx)) {
            self.theme_select.update(cx, |state, cx| {
                state.set_selected_index(Some(IndexPath::new(theme_idx)), window, cx);
            });
        }
    }

    fn apply_effects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for effect in self.controller.take_effects() {
            match effect {
                UiEffect::ShowAndActivateWindow => {
                    if let Some(hwnd) = self.hwnd {
                        native::show_and_activate(hwnd);
                    }
                }
                UiEffect::ShowAndActivateWindowIfHidden => {
                    if let Some(hwnd) = self.hwnd {
                        if !native::is_window_visible(hwnd) {
                            native::show_and_activate(hwnd);
                        }
                    }
                }
                UiEffect::ExitApp => {
                    self.exiting = true;
                    self.shutdown_native();
                    self.controller.on_window_closed();
                    window.remove_window();
                    cx.quit();
                    return;
                }
            }
        }
    }

    fn shutdown_native(&mut self) {
        if let Some(hwnd) = self.hwnd {
            native::set_close_to_tray(hwnd, false);
        }
        // Drop removes tray icon (NIM_DELETE) and stops the single-instance listener thread.
        self.tray.take();
        self.scope.take();
    }

    fn sync_native_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let snapshot = self.controller.snapshot();
        if self.last_window_title.as_deref() != Some(snapshot.window_title.as_str()) {
            window.set_window_title(&snapshot.window_title);
            self.last_window_title = Some(snapshot.window_title.clone());
        }

        let mode = desired_theme_mode(&snapshot.theme, window.appearance());
        if cx.theme().mode != mode {
            Theme::change(mode, None, cx);
        }

        let tray_available_now = self.tray.as_ref().map(|t| t.is_available()).unwrap_or(false);
        let close_to_tray = self.tray_feature_enabled && tray_available_now && !self.exiting;
        if self.last_close_to_tray != Some(close_to_tray) {
            if let Some(hwnd) = self.hwnd {
                native::set_close_to_tray(hwnd, close_to_tray);
            }
            self.last_close_to_tray = Some(close_to_tray);
        }

        if let Some(tray) = self.tray.as_mut() {
            let state = (snapshot.tray_enabled, snapshot.tray_can_toggle);
            if self.last_tray_state != Some(state) {
                tray.set_state(state.0, state.1);
                self.last_tray_state = Some(state);
            }
        }
    }

    fn after_action(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_effects(window, cx);
        if !self.exiting {
            self.sync_stateful_controls(window, cx);
            self.sync_native_state(window, cx);
            cx.notify();
        }
    }

    fn tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.exiting {
            return;
        }
        let mut changed = self.controller.poll();
        loop {
            match self.native_rx.try_recv() {
                Ok(NativeEvent::HiddenToTray) => {
                    self.controller.on_window_hidden_to_tray();
                    changed = true;
                }
                Ok(NativeEvent::TrayLeftClick) => {
                    // C# OpenFromTray: left click always opens window (never toggles).
                    self.controller.on_tray_command(COMMAND_OPEN);
                    changed = true;
                }
                Ok(NativeEvent::TrayCommand(cmd)) => {
                    self.controller.on_tray_command(cmd);
                    changed = true;
                }
                Ok(NativeEvent::ActivateExisting) => {
                    self.controller.on_tray_command(COMMAND_OPEN);
                    changed = true;
                }
                Ok(NativeEvent::TrayAvailabilityChanged(available)) => {
                    self.controller.set_tray_available(available);
                    changed = true;
                }
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }

        // Tray availability can also flip inside `set_state` (`try_add_icon` / `NIM_MODIFY` retry).
        if let Some(tray) = self.tray.as_ref() {
            let avail = tray.is_available();
            if avail != self.controller.snapshot().tray_available {
                self.controller.set_tray_available(avail);
                changed = true;
            }
        }

        self.apply_effects(window, cx);
        if self.exiting {
            return;
        }
        self.sync_stateful_controls(window, cx);
        self.sync_native_state(window, cx);
        if changed {
            cx.notify();
        }
    }

    fn weak_action(&self, f: impl Fn(&mut Controller) + 'static) -> UiAction {
        let weak = self.weak_self.clone();
        Rc::new(move |window, app_cx| {
            let _ = weak.update(app_cx, |view, cx| {
                f(&mut view.controller);
                view.after_action(window, cx);
            });
        })
    }

    fn switch_action(
        &self,
        f: impl Fn(&mut Controller, bool) + 'static,
        next: bool,
    ) -> UiAction {
        self.weak_action(move |controller| f(controller, next))
    }

    // -----------------------------------------------------------------------
    // Sections (pure functions of `UiSnapshot` + `&self` state)
    // -----------------------------------------------------------------------

    fn render_bar(&self, snapshot: &UiSnapshot, width: f32, theme: &Theme) -> gpui_kit::AnyElement {
        let compact = is_compact(width);
        let badge_color = tone_color(theme, snapshot.mode_badge_tone);

        let mut gear_and_label = div()
            .flex()
            .items_center()
            .gap_2()
            .child(text_node("settings-gear-icon", None, "⚙", theme.button_foreground, 13.0, false));
        if !compact {
            gear_and_label = gear_and_label.child(text_node(
                "settings-label-text",
                Some("SettingsLabel"),
                "设置",
                theme.button_foreground,
                13.0,
                false,
            ));
        }

        let settings = button_node(
            theme,
            "settings-btn",
            Some("Settings"),
            "设置",
            "打开设置",
            true,
            false,
            &self.focus.settings,
            Some(gear_and_label.into_any_element()),
            self.weak_action(|c| c.open_preferences()),
        );

        group_node("bar", "Bar")
            .w_full()
            .h(px(46.))
            .flex_shrink_0()
            .flex()
            .flex().flex_row()
            .items_center()
            .justify_between()
            .px_4()
            .bg(theme.background)
            .border_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(text_node("bar-title", None, "ProxyEnv", theme.foreground, 14.0, true))
                    .when(show_bar_subtitle(width), |d| {
                        d.child(text_node("bar-subtitle", None, "2.0", theme.muted_foreground, 12.0, false))
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded(px(6.))
                            .bg(theme.muted)
                            .child(text_node(
                                "mode-badge-text",
                                Some("ModeBadge"),
                                &snapshot.mode_badge_text,
                                badge_color,
                                12.0,
                                snapshot.mode_badge_tone != Tone::Note,
                            )),
                    )
                    .child(settings),
            )
            .into_any_element()
    }

    fn render_header_block(&self, snapshot: &UiSnapshot, theme: &Theme) -> gpui_kit::AnyElement {
        let actual_color = tone_color(theme, snapshot.actual_tone);
        let power_switch = switch_node(
            theme,
            "power-switch",
            "Power",
            "代理环境变量总开关草稿",
            snapshot.power_on,
            true,
            &self.focus.power,
            self.switch_action(|c, on| c.set_power(on), !snapshot.power_on),
        );

        div()
            .w_full()
            .flex()
            .flex().flex_row()
            .justify_between()
            .items_start()
            .gap_3()
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .flex().flex_col()
                    .gap_1()
                    .child(text_node("heading-main", None, "代理环境变量", theme.foreground, 22.0, true))
                    .child(
                        div()
                            .flex()
                            .flex().flex_row()
                            .items_center()
                            .gap_2()
                            .child(text_node("actual-text", Some("Actual"), &snapshot.actual_text, actual_color, 13.0, false))
                            .child(text_node("scope-text", Some("Scope"), &snapshot.scope_text, theme.muted_foreground, 12.0, false)),
                    )
                    .child(text_node(
                        "saved-info-text",
                        Some("SavedInfo"),
                        &snapshot.saved_info_text,
                        tone_color(theme, snapshot.saved_info_tone),
                        12.0,
                        false,
                    ))
                    .child(text_node("power-hint-text", Some("PowerHint"), &snapshot.power_hint, theme.muted_foreground, 12.0, false)),
            )
            .child(
                div()
                    .flex()
                    .flex().flex_row()
                    .items_center()
                    .gap_2()
                    .mt_1()
                    .flex_shrink_0()
                    .child(text_node("power-label", None, "总开关", theme.foreground, 14.0, true))
                    .child(power_switch),
            )
            .into_any_element()
    }

    fn render_banner(&self, snapshot: &UiSnapshot, theme: &Theme) -> Option<gpui_kit::AnyElement> {
        let group_visible = snapshot.banner_open || snapshot.show_recover_button || snapshot.show_reset_state_button;
        if !group_visible {
            return None;
        }
        let mut group = group_node("banner-group", "BannerGroup").w_full().flex().flex_col().gap_2();
        if snapshot.banner_open {
            let color = tone_color(theme, snapshot.banner_severity);
            group = group.child(
                div()
                    .w_full()
                    .p_2()
                    .px_3()
                    .rounded(px(6.))
                    .bg(color.opacity(0.12))
                    .border_1()
                    .border_color(color.opacity(0.4))
                    .child(text_node(
                        "banner-box",
                        Some("Banner"),
                        &snapshot.banner_message,
                        theme.foreground,
                        13.0,
                        false,
                    ))
                    .into_any_element(),
            );
        }
        let mut actions = group_node("banner-actions", "BannerActions").w_full().flex().flex_row().gap_2();
        if snapshot.show_recover_button {
            actions = actions.child(button_node(
                theme,
                "recover-button",
                Some("RecoverButton"),
                "立即恢复",
                "立即恢复未完成的环境更改",
                true,
                true,
                &self.focus.recover,
                None,
                self.weak_action(|c| c.begin_recover()),
            ));
        }
        if snapshot.show_reset_state_button {
            actions = actions.child(button_node(
                theme,
                "reset-state-button",
                Some("ResetStateButton"),
                "备份损坏的状态文件…",
                "备份损坏的状态文件并重建",
                true,
                false,
                &self.focus.reset_state,
                None,
                self.weak_action(|c| c.begin_reset_state()),
            ));
        }
        group = group.child(actions);
        Some(group.into_any_element())
    }

    fn render_editor(&self, snapshot: &UiSnapshot, theme: &Theme) -> gpui_kit::AnyElement {
        let mut editor = group_node("editor", "Editor").flex_1().min_w(px(0.)).flex().flex_col().gap_2();

        // HTTP / HTTPS card
        let host_error: Option<gpui_kit::AnyElement> = if !snapshot.host_error.is_empty() {
            Some(text_node("host-error-text", Some("HostError"), &snapshot.host_error, theme.danger, 12.0, false).into_any_element())
        } else {
            None
        };
        let port_error: Option<gpui_kit::AnyElement> = if !snapshot.port_error.is_empty() {
            Some(text_node("port-error-text", Some("PortError"), &snapshot.port_error, theme.danger, 12.0, false).into_any_element())
        } else {
            None
        };

        let http_switch = switch_node(
            theme,
            "http-switch",
            "Http",
            "HTTP 和 HTTPS 代理",
            snapshot.http_on,
            true,
            &self.focus.http,
            self.switch_action(|c, on| c.set_http(on), !snapshot.http_on),
        );

        let host_input = Input::new(&self.inputs.host)
            .accessibility_id("Host")
            .aria_label(snapshot.host_header.clone())
            .disabled(!snapshot.host_enabled);
        let port_input = Input::new(&self.inputs.port)
            .accessibility_id("Port")
            .aria_label("HTTP 端口")
            .disabled(!snapshot.port_enabled);

        editor = editor.child(
            card(theme)
                .gap_2()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(text_node("http-title", None, "HTTP / HTTPS", theme.foreground, 14.0, true))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .when(!snapshot.http_off_text.is_empty(), |d| {
                                    d.child(text_node("http-off-note", None, &snapshot.http_off_text, theme.muted_foreground, 11.0, false))
                                })
                                .child(http_switch),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex().flex_row()
                        .items_start()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex().flex_col()
                                .gap_1()
                                .child(text_node("host-header-text", None, &snapshot.host_header, theme.muted_foreground, 12.0, false))
                                .child(div().w_full().child(host_input))
                                .children(host_error),
                        )
                        .child(
                            div()
                                .w(px(100.))
                                .flex_shrink_0()
                                .flex().flex_col()
                                .gap_1()
                                .child(text_node("port-header-text", None, "端口", theme.muted_foreground, 12.0, false))
                                .child(div().w_full().child(port_input))
                                .children(port_error),
                        ),
                ),
        );

        // SOCKS card
        let socks_switch = switch_node(
            theme,
            "socks-switch",
            "Socks",
            "SOCKS 代理",
            snapshot.socks_on,
            true,
            &self.focus.socks,
            self.switch_action(|c, on| c.set_socks(on), !snapshot.socks_on),
        );
        let reuse_switch = switch_node(
            theme,
            "reuse-switch",
            "Reuse",
            "复用 HTTP 地址",
            snapshot.reuse_on,
            snapshot.reuse_enabled,
            &self.focus.reuse,
            self.switch_action(|c, on| c.set_reuse(on), !snapshot.reuse_on),
        );
        let scheme_select = Select::new(&self.scheme_select)
            .accessibility_id("Scheme")
            .accessibility_label("SOCKS 协议")
            .disabled(!snapshot.scheme_enabled);

        let mut socks_card = card(theme)
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(text_node("socks-title", None, "SOCKS", theme.foreground, 14.0, true))
                    .child(socks_switch),
            )
            .child(
                div()
                    .flex()
                    .flex().flex_row()
                    .items_center()
                    .gap_3()
                    .child(div().w(px(126.)).flex_shrink_0().child(scheme_select))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(text_node("reuse-label-text", None, "复用 HTTP 地址", theme.foreground, 13.0, false))
                            .child(reuse_switch),
                    ),
            );

        if snapshot.socks_fields_visible {
            let socks_host_error: Option<gpui_kit::AnyElement> = if !snapshot.socks_host_error.is_empty() {
                Some(text_node(
                    "socks-host-error-text",
                    Some("SocksHostError"),
                    &snapshot.socks_host_error,
                    theme.danger,
                    12.0,
                    false,
                ).into_any_element())
            } else {
                None
            };
            let socks_port_error: Option<gpui_kit::AnyElement> = if !snapshot.socks_port_error.is_empty() {
                Some(text_node(
                    "socks-port-error-text",
                    Some("SocksPortError"),
                    &snapshot.socks_port_error,
                    theme.danger,
                    12.0,
                    false,
                ).into_any_element())
            } else {
                None
            };
            let socks_host = Input::new(&self.inputs.socks_host)
                .accessibility_id("SocksHost")
                .aria_label("SOCKS 地址")
                .disabled(!snapshot.socks_host_enabled);
            let socks_port = Input::new(&self.inputs.socks_port)
                .accessibility_id("SocksPort")
                .aria_label("SOCKS 端口")
                .disabled(!snapshot.socks_port_enabled);
            socks_card = socks_card.child(
                group_node("socks-fields", "SocksFields")
                    .w_full()
                    .flex().flex_col()
                    .child(
                        div()
                            .flex()
                            .flex().flex_row()
                            .items_start()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .flex().flex_col()
                                    .gap_1()
                                    .child(text_node("socks-host-header", None, "代理地址", theme.muted_foreground, 12.0, false))
                                    .child(div().w_full().child(socks_host))
                                    .children(socks_host_error),
                            )
                            .child(
                                div()
                                    .w(px(100.))
                                    .flex_shrink_0()
                                    .flex().flex_col()
                                    .gap_1()
                                    .child(text_node("socks-port-header", None, "端口", theme.muted_foreground, 12.0, false))
                                    .child(div().w_full().child(socks_port))
                                    .children(socks_port_error),
                            ),
                    ),
            );
        }
        editor = editor.child(socks_card);

        // NO_PROXY card
        editor = editor.child(
            card(theme)
                .gap_2()
                .child(text_node(
                    "bypass-label-text",
                    Some("BypassLabel"),
                    "NO_PROXY · 直连地址",
                    theme.foreground,
                    14.0,
                    true,
                ))
                .child(Input::new(&self.inputs.bypass).accessibility_id("Bypass").aria_label("NO_PROXY · 直连地址"))
                .child(text_node("bypass-note-text", None, BYPASS_NOTE, theme.muted_foreground, 12.0, false))
                .when(!snapshot.bypass_error.is_empty(), |d| {
                    d.child(text_node(
                        "bypass-error-text",
                        Some("BypassError"),
                        &snapshot.bypass_error,
                        theme.danger,
                        12.0,
                        false,
                    ))
                }),
        );

        // Auth Expander (`AuthPanel` group always present, `AuthState` in header always present)
        let expanded = snapshot.auth_panel_expanded;
        let weak_expand = self.weak_self.clone();
        let weak_collapse = self.weak_self.clone();

        let mut auth_panel = group_node("auth-panel", "AuthPanel")
            .w_full()
            .flex().flex_col()
            .bg(theme.popover)
            .border_1()
            .border_color(theme.border)
            .rounded(px(8.))
            .aria_expanded(expanded)
            .on_a11y_action(accesskit::Action::Expand, move |_, window, cx| {
                let _ = weak_expand.update(cx, |view, cx| {
                    view.controller.set_auth_panel_expanded(true);
                    view.after_action(window, cx);
                });
            })
            .on_a11y_action(accesskit::Action::Collapse, move |_, window, cx| {
                let _ = weak_collapse.update(cx, |view, cx| {
                    view.controller.set_auth_panel_expanded(false);
                    view.after_action(window, cx);
                });
            });

        let header = button_node(
            theme,
            "auth-panel-header",
            None,
            "代理认证",
            "代理认证",
            true,
            false,
            &self.focus.auth_header,
            Some(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(text_node("auth-arrow", None, if expanded { "▾" } else { "▸" }, theme.foreground, 12.0, false))
                    .child(text_node("auth-title-text", None, "代理认证", theme.foreground, 14.0, true))
                    .child(text_node("auth-state-text", Some("AuthState"), &snapshot.auth_state_text, theme.muted_foreground, 12.0, false))
                    .into_any_element(),
            ),
            self.weak_action(move |c| c.set_auth_panel_expanded(!expanded)),
        );
        auth_panel = auth_panel.child(header);

        if expanded {
            let auth_switch = switch_node(
                theme,
                "auth-switch",
                "Auth",
                "启用代理认证",
                snapshot.auth_on,
                true,
                &self.focus.auth,
                self.switch_action(|c, on| c.set_auth(on), !snapshot.auth_on),
            );
            let username_input = Input::new(&self.inputs.username)
                .accessibility_id("Username")
                .aria_label("认证用户名")
                .disabled(!snapshot.username_enabled);
            let password_input = Input::new(&self.inputs.password)
                .accessibility_id("Password")
                .aria_label("认证密码")
                .content_type(InputContentType::Password)
                .disabled(!snapshot.password_enabled);

            let mut body = div()
                .flex().flex_col()
                .gap_2()
                .px_3()
                .pb_3()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(text_node("auth-enable-label", None, "启用代理认证", theme.foreground, 13.0, false))
                        .child(auth_switch),
                )
                .child(
                    div()
                        .flex()
                        .flex().flex_row()
                        .items_start()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex().flex_col()
                                .gap_1()
                                .child(text_node("username-header", None, "用户名", theme.muted_foreground, 12.0, false))
                                .child(username_input),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex().flex_col()
                                .gap_1()
                                .child(text_node("password-header", None, "密码（可选）", theme.muted_foreground, 12.0, false))
                                .child(password_input),
                        ),
                );
            if !snapshot.auth_error.is_empty() {
                body = body.child(text_node(
                    "auth-error-text",
                    Some("AuthError"),
                    &snapshot.auth_error,
                    theme.danger,
                    12.0,
                    false,
                ));
            }
            body = body.child(text_node("auth-privacy-note", None, AUTH_PRIVACY_NOTE, theme.muted_foreground, 11.0, false));
            auth_panel = auth_panel.child(body);
        }

        editor.child(auth_panel).into_any_element()
    }

    fn render_right_column(&self, snapshot: &UiSnapshot, theme: &Theme) -> gpui_kit::AnyElement {
        let mut preview_header = div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .pb_2()
            .child(text_node(
                "preview-title-text",
                Some("PreviewTitle"),
                &snapshot.preview_title,
                theme.foreground,
                14.0,
                true,
            ));

        if snapshot.summary_visible {
            preview_header = preview_header.child(
                group_node("summary-badge", "Summary")
                    .flex_shrink_0()
                    .px_2()
                    .py_1()
                    .rounded(px(4.))
                    .bg(theme.accent)
                    .child(text_node(
                        "changes-text",
                        Some("Changes"),
                        &snapshot.changes_text,
                        tone_color(theme, snapshot.changes_tone),
                        12.0,
                        true,
                    )),
            );
        }

        let mut variables = group_node("variables", "Variables").w_full().flex().flex_col();
        for (i, row) in snapshot.preview_rows.iter().enumerate() {
            variables = variables.child(
                div()
                    .w_full()
                    .flex().flex_col()
                    .gap_1()
                    .py_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .flex()
                            .flex().flex_row()
                            .items_center()
                            .gap_2()
                            .child(text_node(
                                &format!("preview-name-{i}"),
                                None,
                                &row.name,
                                theme.muted_foreground,
                                12.0,
                                true,
                            ))
                            .when(!row.changed_label.is_empty(), |d| {
                                d.child(text_node(
                                    &format!("preview-changed-{i}"),
                                    None,
                                    &row.changed_label,
                                    theme.primary,
                                    11.0,
                                    true,
                                ))
                            }),
                    )
                    .child(text_node(
                        &format!("preview-value-{i}"),
                        None,
                        &row.target_display,
                        if row.would_write { theme.primary } else { theme.foreground },
                        12.0,
                        row.would_write,
                    )),
            );
        }

        let preview_card = group_node("preview", "Preview")
            .flex().flex_col()
            .bg(theme.popover)
            .border_1()
            .border_color(theme.border)
            .rounded(px(8.))
            .p(px(12.))
            .px_4()
            .gap_1()
            .child(preview_header)
            .child(variables)
            .child(
            div()
                .w_full()
                .pt_2()
                .border_t_1()
                .border_color(theme.border)
                .child(text_node("preview-help-text", Some("PreviewHelp"), &snapshot.preview_help, theme.muted_foreground, 12.0, false)),
        );

        let refresh_btn = button_node(
            theme,
            "refresh-current-btn",
            Some("RefreshCurrent"),
            "刷新",
            "重新读取 Windows 当前变量",
            true,
            false,
            &self.focus.refresh_current,
            None,
            self.weak_action(|c| c.refresh_external()),
        );

        let mut current_rows = group_node("current-variables", "CurrentVariables").w_full().flex().flex_col();
        for (i, row) in snapshot.current_rows.iter().enumerate() {
            current_rows = current_rows.child(
                div()
                    .w_full()
                    .flex().flex_col()
                    .gap_1()
                    .py_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .flex()
                            .flex().flex_row()
                            .items_center()
                            .gap_2()
                            .child(text_node(&format!("current-name-{i}"), None, &row.name, theme.muted_foreground, 12.0, true))
                            .child(text_node(&format!("current-meta-{i}"), None, &row.meta, theme.muted_foreground, 11.0, false)),
                    )
                    .child(text_node(&format!("current-value-{i}"), None, &row.value, theme.foreground, 12.0, false)),
            );
        }

        let current_card = card(theme)
            .gap_1()
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .pb_1()
                    .child(text_node("current-title", None, "Windows 当前变量（只读）", theme.foreground, 14.0, true))
                    .child(refresh_btn),
            )
            .child(current_rows)
            .child(text_node("current-note-text", None, CURRENT_NOTE, theme.muted_foreground, 11.0, false));

        group_node("right-column", "RightColumn")
            .flex_1()
            .min_w(px(0.))
            .flex().flex_col()
            .gap_3()
            .child(preview_card)
            .child(current_card)
            .into_any_element()
    }

    fn render_footer(&self, snapshot: &UiSnapshot, width: f32, theme: &Theme) -> gpui_kit::AnyElement {
        let compact = is_compact(width);

        let test_btn = button_node(
            theme,
            "test-btn",
            Some("Test"),
            &snapshot.test_label,
            &snapshot.test_label,
            snapshot.test_enabled,
            false,
            &self.focus.test,
            Some(text_node(
                "test-label-node",
                Some("TestLabel"),
                &snapshot.test_label,
                theme.button_foreground,
                13.0,
                false,
            ).line_clamp(1).into_any_element()),
            self.weak_action(|c| c.on_test_clicked()),
        );

        // Each row clamps to exactly one 14px line (min_h in text_node is 14) so Footer height stays bounded.
        let mut test_results = div().flex().flex_col().gap(px(2.)).flex_1().min_w(px(0.)).min_h(px(0.));
        test_results = test_results.child(
            text_node(
                "test-result-text",
                Some("TestResult"),
                &snapshot.test_result_text,
                tone_color(theme, snapshot.test_result_tone),
                12.0,
                false,
            )
            .line_clamp(1)
            .line_height(px(14.)),
        );
        if snapshot.http_test_visible {
            test_results = test_results.child(
                text_node(
                    "http-test-result-text",
                    Some("HttpTestResult"),
                    &snapshot.http_test_text,
                    tone_color(theme, snapshot.http_test_tone),
                    11.0,
                    false,
                )
                .line_clamp(1)
                .line_height(px(14.)),
            );
        }
        if snapshot.socks_test_visible {
            test_results = test_results.child(
                text_node(
                    "socks-test-result-text",
                    Some("SocksTestResult"),
                    &snapshot.socks_test_text,
                    tone_color(theme, snapshot.socks_test_tone),
                    11.0,
                    false,
                )
                .line_clamp(1)
                .line_height(px(14.)),
            );
        }
        test_results = test_results.child(
            text_node(
                "test-target-note-text",
                Some("TestTargetNote"),
                &snapshot.test_target_note,
                theme.muted_foreground,
                11.0,
                false,
            )
            .line_clamp(1)
            .line_height(px(14.)),
        );

        let test_area = group_node("test-area", "TestArea")
            .flex_1()
            .min_w(px(0.))
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .child(test_btn)
            .child(test_results);

        // Status keeps full untruncated aria_value (UIA Name); visual display is clamped to <= 2 lines (32px).
        let status_label = text_node(
            "status-text",
            Some("Status"),
            &snapshot.status_text,
            tone_color(theme, snapshot.status_tone),
            12.0,
            false,
        )
        .line_clamp(2)
        .line_height(px(16.))
        .max_h(px(36.))
        .flex_1()
        .min_w(px(2.));

        let actions_row = group_node("actions", "Actions")
            .flex_1()
            .min_w(px(0.))
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .child(status_label)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .flex_shrink_0()
                    .child(button_node(
                        theme,
                        "discard-btn",
                        Some("Discard"),
                        "放弃更改",
                        "放弃更改",
                        snapshot.discard_enabled,
                        false,
                        &self.focus.discard,
                        None,
                        self.weak_action(|c| c.discard()),
                    ))
                    .child(button_node(
                        theme,
                        "apply-btn",
                        Some("Apply"),
                        &snapshot.apply_label,
                        &snapshot.apply_label,
                        snapshot.apply_enabled,
                        true,
                        &self.focus.apply,
                        None,
                        self.weak_action(|c| c.begin_apply()),
                    )),
            );

        // Fixed compact flow row at the bottom (never absolute/overlapping ContentScroll):
        // - >=680 DIP: 80px single row, py=6px -> inner 67px >= TestArea max 62px.
        // - <680 DIP: 120px stacked rows, py=6px + gap=2px -> inner 107px >= 62 + 2 + ~36 = 100px.
        let footer = group_node("footer", "Footer")
            .w_full()
            .flex_shrink_0()
            .bg(theme.popover)
            .border_t_1()
            .border_color(theme.border)
            .px_5()
            .py(px(6.));
        let footer = if compact {
            footer
                .h(px(120.))
                .px_3()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(test_area)
                .child(actions_row)
        } else {
            footer
                .h(px(80.))
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .child(test_area)
                .child(actions_row)
        };
        footer.into_any_element()
    }
    fn render_dialog(&self, snapshot: &UiSnapshot, theme: &Theme) -> Option<gpui_kit::AnyElement> {
        let dialog = snapshot.dialog.as_ref()?;
        let mut card_content = div()
            .w_full()
            .max_w(px(440.))
            .flex().flex_col()
            .gap_3()
            .p_4()
            .rounded(px(10.))
            .bg(theme.popover)
            .border_1()
            .border_color(theme.border);

        if dialog.kind == DialogKind::Preferences {
            let theme_select = Select::new(&self.theme_select)
                .accessibility_id("Theme")
                .accessibility_label("外观");

            let next_auto_start = !snapshot.auto_start_on;
            let auto_switch = switch_node(
                theme,
                "auto-start-switch",
                "AutoStart",
                "开机自启",
                snapshot.auto_start_on,
                snapshot.auto_start_enabled,
                &self.focus.auto_start,
                self.weak_action(move |c| c.on_auto_start_toggled(next_auto_start)),
            );

            let mut pref_body = group_node("preferences-panel", "Preferences")
                .w_full()
                .flex().flex_col()
                .gap_2()
                .child(text_node("pref-title-text", None, &dialog.title, theme.foreground, 16.0, true))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(text_node("theme-row-label", None, "外观", theme.foreground, 13.0, false))
                        .child(div().w(px(136.)).flex_shrink_0().child(theme_select)),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(text_node("autostart-row-label", None, "开机自启", theme.foreground, 13.0, false))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(text_node(
                                    "autostart-state-text",
                                    None,
                                    if snapshot.auto_start_on { "开启" } else { "关闭" },
                                    theme.muted_foreground,
                                    12.0,
                                    false,
                                ))
                                .child(auto_switch),
                        ),
                );
            if snapshot.auto_start_error_visible && !snapshot.auto_start_error.is_empty() {
                pref_body = pref_body.child(text_node(
                    "autostart-error-text",
                    Some("AutoStartError"),
                    &snapshot.auto_start_error,
                    theme.danger,
                    12.0,
                    false,
                ));
            }
            pref_body = pref_body
                .child(text_node("autostart-note-text", Some("AutoStartNote"), AUTO_START_NOTE_TEXT, theme.muted_foreground, 12.0, false))
                .child(text_node("pref-apply-note-text", None, PREF_APPLY_NOTE, theme.muted_foreground, 12.0, false))
                .child(text_node("data-path-note-text", Some("DataPathNote"), &snapshot.data_path_note, theme.muted_foreground, 12.0, false))
                .child(text_node(
                    "connection-test-note-text",
                    Some("ConnectionTestNote"),
                    &snapshot.connection_test_note,
                    theme.muted_foreground,
                    12.0,
                    false,
                ));

            let done_btn = button_node(
                theme,
                "pref-done-btn",
                None,
                &dialog.primary_label,
                &dialog.primary_label,
                true,
                true,
                &self.focus.dialog_primary,
                None,
                self.weak_action(|c| c.dialog_primary()),
            );
            pref_body = pref_body.child(div().w_full().flex().justify_end().pt_2().child(done_btn));
            card_content = card_content.child(pref_body);
        } else {
            let mut buttons = div().w_full().flex().items_center().justify_end().gap_2().pt_2();
            if let Some(close_label) = dialog.close_label.as_deref() {
                buttons = buttons.child(button_node(
                    theme,
                    "dialog-close-btn",
                    None,
                    close_label,
                    close_label,
                    true,
                    false,
                    &self.focus.dialog_close,
                    None,
                    self.weak_action(|c| c.close_dialog_cancel()),
                ));
            }
            if let Some(secondary_label) = dialog.secondary_label.as_deref() {
                buttons = buttons.child(button_node(
                    theme,
                    "dialog-secondary-btn",
                    None,
                    secondary_label,
                    secondary_label,
                    true,
                    false,
                    &self.focus.dialog_secondary,
                    None,
                    self.weak_action(|c| c.dialog_secondary()),
                ));
            }
            buttons = buttons.child(button_node(
                theme,
                "dialog-primary-btn",
                None,
                &dialog.primary_label,
                &dialog.primary_label,
                true,
                true,
                &self.focus.dialog_primary,
                None,
                self.weak_action(|c| c.dialog_primary()),
            ));

            card_content = card_content
                .child(text_node("dialog-title-text", None, &dialog.title, theme.foreground, 16.0, true))
                .child(text_node("dialog-message-text", None, &dialog.message, theme.foreground, 13.0, false))
                .child(buttons);
        }

        Some(
            div()
                .id("modal-overlay")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .p_4()
                .bg(gpui_kit::rgba(0x0000_0080))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .child(card_content)
                .into_any_element(),
        )
    }
}

impl Render for ProxyView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_stateful_controls(window, cx);
        self.sync_native_state(window, cx);

        let snapshot = self.controller.snapshot();
        let width: f32 = f32::from(window.viewport_size().width);
        let theme = cx.theme().clone();

        let single = is_single_column(width);
        let compact = is_compact(width);

        let editor = self.render_editor(&snapshot, &theme);
        let right = self.render_right_column(&snapshot, &theme);

        let columns = if !single {
            div().w_full().flex().flex_row().items_start().gap_3().child(editor).child(right)
        } else {
            div().w_full().flex().flex_col().gap_3().child(editor).child(right)
        };

        let mut workspace = group_node("workspace", "Workspace")
            .w_full()
            .flex().flex_col()
            .gap_3()
            .child(self.render_header_block(&snapshot, &theme));
        if let Some(banner) = self.render_banner(&snapshot, &theme) {
            workspace = workspace.child(banner);
        }
        workspace = workspace.child(columns);
        // Normal flow Workspace padding + modest bottom padding (24~40px) so the last items scroll cleanly into view.
        workspace = if compact {
            workspace.px_3().pt_3().pb(px(28.))
        } else {
            workspace.px_5().pt(px(14.)).pb(px(32.))
        };

        let scroll = group_node("content-scroll", "ContentScroll")
            .flex_1()
            .min_h(px(0.))
            .w_full()
            .overflow_y_scroll()
            .bg(theme.background)
            .child(workspace);

        // Clean three-section vertical flow: Bar (fixed) + ContentScroll (flex_1) + Footer (fixed), no overlap.
        let mut root = group_node("root", "Root")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(self.render_bar(&snapshot, width, &theme))
            .child(scroll)
            .child(self.render_footer(&snapshot, width, &theme));

        if let Some(overlay) = self.render_dialog(&snapshot, &theme) {
            root = root.child(overlay);
        }

        root.into_any_element()
    }
}

// ---------------------------------------------------------------------------
// Native window setup and application entry
// ---------------------------------------------------------------------------

/// Position (and size) initial window to 960x660 DIP centered on monitor work area without
/// changing visibility (`SetWindowPos` without `SWP_SHOWWINDOW`). Needed because with
/// `WindowOptions.show = false`, `gpui_platform_windows` (`window.rs:596-600`) defers
/// `SetWindowPlacement` to `activate()`, leaving HWND at `CW_USEDEFAULT` size until shown.
fn position_initial_window(hwnd: HWND) {
    unsafe {
        let scale = native::window_dpi(hwnd) as f32 / 96.0;
        let target_w_init = (INITIAL_WIDTH_DIP * scale).round() as i32;
        let target_h_init = (INITIAL_HEIGHT_DIP * scale).round() as i32;
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let work_w = (info.rcWork.right - info.rcWork.left).max(1);
            let work_h = (info.rcWork.bottom - info.rcWork.top).max(1);
            let min_w = (MIN_WIDTH_DIP * scale).ceil() as i32;
            let min_h = ((MIN_HEIGHT_DIP * scale).ceil() as i32).min(work_h);
            let target_w = target_w_init.min(work_w).max(min_w.min(work_w));
            let target_h = target_h_init.min(work_h).max(min_h);
            let x = info.rcWork.left + (work_w - target_w) / 2;
            let y = info.rcWork.top + (work_h - target_h) / 2;
            let _ = SetWindowPos(hwnd, None, x, y, target_w, target_h, SWP_NOACTIVATE | SWP_NOZORDER);
        } else {
            let _ = SetWindowPos(hwnd, None, 40, 40, target_w_init, target_h_init, SWP_NOACTIVATE | SWP_NOZORDER);
        }
    }
}

pub fn run_app() {
    let runtime = AppRuntimeOptions::from_environment();
    let startup_launch = std::env::args().skip(1).any(|arg| {
        let a = arg.as_str();
        a.eq_ignore_ascii_case("--startup") || a.eq_ignore_ascii_case("--silent")
    });
    let tray_feature_enabled = Controller::tray_feature_enabled(&runtime);

    // Single-instance must run before GPUI/window creation so secondary instances never flash a window.
    let mut scope: Option<SingleInstanceScope> = None;
    if tray_feature_enabled {
        let candidate = SingleInstanceScope::new(&runtime);
        if !candidate.is_primary {
            let signaled = !startup_launch && candidate.signal_existing();
            drop(candidate);
            if startup_launch || signaled {
                std::process::exit(0);
            }
            // Manual open where SetEvent failed: fall through and open our own window (C# parity).
        } else {
            scope = Some(candidate);
        }
    }

    let engine = proxyenv_core::engine::build_engine_for_runtime(&runtime);
    let exe_path = std::env::current_exe().ok();
    let startup = StartupRegistration::new(&runtime, exe_path.as_deref());
    let loopback_cfg = std::env::var(ProxyTestTargetResolver::LOOPBACK_FILE_ENV_VAR).ok();
    let (test_target, test_target_error) =
        ProxyTestTargetResolver::resolve(&runtime, loopback_cfg.as_deref(), None);
    let mut controller = Controller::new(runtime, engine, startup, test_target, test_target_error);
    let initial_title = controller.snapshot().window_title;
    // With `show: false` GPUI never calls ShowWindow during draw, so `--startup` + tray starts
    // completely hidden (zero flash); legacy non-tray mode always starts visible.
    let initial_show = !(startup_launch && tray_feature_enabled);

    let (native_tx, native_rx) = mpsc::channel::<NativeEvent>();

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            init(cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::centered(None, size(px(INITIAL_WIDTH_DIP), px(INITIAL_HEIGHT_DIP)), cx)),
                titlebar: Some(gpui_kit::TitlebarOptions {
                    title: Some(initial_title.into()),
                    appears_transparent: false,
                    traffic_light_position: None,
                }),
                show: initial_show,
                focus: initial_show,
                window_min_size: Some(size(px(MIN_WIDTH_DIP), px(MIN_HEIGHT_DIP))),
                is_resizable: true,
                is_minimizable: true,
                ..Default::default()
            };

            gpui_kit::open_window(options, cx, move |window, cx| {
                let initial_draft = controller.draft();
                let inputs = InputEntities {
                    host: cx.new(|cx| InputState::new(window, cx).default_value(initial_draft.http_address.host.clone()).placeholder("代理地址")),
                    port: cx.new(|cx| InputState::new(window, cx).default_value(initial_draft.http_address.port.clone()).placeholder("端口")),
                    socks_host: cx.new(|cx| InputState::new(window, cx).default_value(initial_draft.socks_address.host.clone()).placeholder("SOCKS 地址")),
                    socks_port: cx.new(|cx| InputState::new(window, cx).default_value(initial_draft.socks_address.port.clone()).placeholder("端口")),
                    bypass: cx.new(|cx| InputState::new(window, cx).default_value(initial_draft.bypass.clone()).placeholder("NO_PROXY")),
                    username: cx.new(|cx| InputState::new(window, cx).default_value(initial_draft.username.clone()).placeholder("用户名")),
                    password: cx.new(|cx| {
                        InputState::new(window, cx)
                            .default_value(initial_draft.password.clone())
                            .placeholder("密码（可选）")
                            .masked(true)
                    }),
                };
                let scheme_select = cx.new(|cx| {
                    SelectState::new(
                        SCHEME_LABELS.iter().map(|s| s.to_string()).collect::<Vec<String>>(),
                        Some(IndexPath::new(if initial_draft.scheme == "socks5" { 0 } else { 1 })),
                        window,
                        cx,
                    )
                });
                let theme_select = cx.new(|cx| {
                    SelectState::new(
                        THEME_LABELS.iter().map(|s| s.to_string()).collect::<Vec<String>>(),
                        Some(IndexPath::new(match initial_draft.theme.as_str() {
                            "light" => 1,
                            "dark" => 2,
                            _ => 0,
                        })),
                        window,
                        cx,
                    )
                });

                let hwnd = native::hwnd_from_window(window);
                let mut tray: Option<TrayIcon> = None;
                if let Some(hwnd) = hwnd {
                    native::attach_window_hooks(hwnd, MIN_WIDTH_DIP, MIN_HEIGHT_DIP, native_tx.clone());
                    native::set_window_icon_from_resources(hwnd);
                    position_initial_window(hwnd);
                    window.bounds_changed(cx);
                }

                if tray_feature_enabled {
                    if let Some(hwnd) = hwnd {
                        match TrayIcon::new(hwnd, native_tx.clone()) {
                            Ok(t) => {
                                let available = t.is_available();
                                controller.set_tray_available(available);
                                tray = Some(t);
                            }
                            Err(_) => {
                                controller.set_tray_available(false);
                            }
                        }
                    }
                } else {
                    controller.set_tray_available(false);
                }

                if let Some(scope_ref) = scope.as_ref() {
                    if scope_ref.is_primary {
                        scope_ref.start_listening(native_tx.clone());
                    }
                }

                let tray_available_now = tray.as_ref().map(|t| t.is_available()).unwrap_or(false);
                if let Some(hwnd) = hwnd {
                    native::set_close_to_tray(hwnd, tray_feature_enabled && tray_available_now);
                    let hide_on_startup = startup_launch && tray_feature_enabled && tray_available_now;
                    if hide_on_startup {
                        native::hide_window(hwnd);
                        controller.on_window_hidden_to_tray();
                    } else {
                        native::show_and_activate(hwnd);
                    }
                }
                let initial_window_title = controller.snapshot().window_title;
                window.set_window_title(&initial_window_title);

                let view = cx.new(|cx| {
                    ProxyView::new(
                        window,
                        cx,
                        controller,
                        inputs,
                        scheme_select,
                        theme_select,
                        NativeParts {
                            hwnd,
                            native_rx,
                            tray,
                            scope,
                            tray_feature_enabled,
                        },
                    )
                });

                let weak_close = view.downgrade();
                window.on_window_should_close(cx, move |_window, app_cx| {
                    weak_close
                        .update(app_cx, |view, _cx| {
                            if view.exiting {
                                return true;
                            }
                            view.exiting = true;
                            view.shutdown_native();
                            view.controller.on_window_closed();
                            true
                        })
                        .unwrap_or(false)
                });

                let weak_tick = view.downgrade();
                let window_handle = window.window_handle();
                cx.spawn(async move |cx| {
                    loop {
                        cx.background_executor().timer(Duration::from_millis(40)).await;
                        let alive = window_handle
                            .update(cx, |_root, window, app_cx| {
                                weak_tick.update(app_cx, |view, cx| view.tick(window, cx)).is_ok()
                            })
                            .unwrap_or(false);
                        if !alive {
                            break;
                        }
                    }
                })
                .detach();

                view
            })
            .detach_and_log_err(cx);
        });
}

#[cfg(test)]
mod tests;
