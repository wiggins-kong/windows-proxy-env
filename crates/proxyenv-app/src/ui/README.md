# ProxyEnv GPUI 界面（`ui.rs`，T6）

本文件说明 T6 界面与 UIA / 原生生命周期设计。所有实现细节以 `src/ui.rs` 为准；外部唯一公开入口为 `pub fn run_app()`。

## 1. 关键 UIA / AccessKit 规则（结合本地源码核实）

- **入树条件**：GPUI 0.3.0 `element.rs:443-457` 只在元素同时具有 `.id(...)` 与非 `GenericContainer` 的 `.role(...)` 时创建 AccessKit 节点。`.accessibility_id(...)` 仅写入 `author_id`，由 `accesskit_windows` 映射为 UIA `AutomationId`（`node.rs` `automation_id()` -> `author_id()`）。
- **纯文本节点**：`Role::Label` 在 `accesskit_consumer/src/node.rs:727` 的 `label_comes_from_value()` 恒为 `true`；`accesskit_windows/src/node.rs:404-412` 据此让 UIA `Name` 取自 `value`（`.aria_value(text)`），`ControlType` 为 `Text`（`Role::Label -> UIA_TextControlTypeId`）。`text_node()` 因此使用 `.id(...).role(Role::Label).accessibility_id(...).aria_value(text).child(text)`；内层字符串（`String` -> `SharedString`）无 `id` 且 `a11y_role() == None`，不产生额外节点。隐藏即条件不渲染。
- **按钮与开关直派 `Action::Click`**：UIA `InvokePattern.Invoke()` 与 `TogglePattern.Toggle()` 都向目标节点发送 `Action::Click`（`accesskit_windows/src/node.rs:1335` `Toggle -> self.click()`）。GPUI `Window::handle_a11y_action`（`window.rs:8072-8086`）先查 `a11y.action_listeners`，命中 `on_a11y_action(Action::Click)` 后执行并直接 `return`，不再合成坐标鼠标事件。我们的 `button_node` / `switch_node` 同时绑定 `.on_click`（物理鼠标 + 键盘 Enter/Space）和 `.on_a11y_action(Action::Click)`（UIA 直派），因此按钮 Invoke、开关 Toggle 不受滚动裁剪或遮挡影响，且每条路径只触发一次。禁用时不挂这两个回调并套 `.a11y_disabled(true)` 写 `node.set_disabled()`（UIA `IsEnabled=false`）。
- **`Switch` 语义**：`switch_node` 用 `div` 自建（`Role::Switch` + `aria_toggled(Toggled)`），`ControlType` 为 `Button`（`accesskit_windows/src/node.rs:102`），`TogglePattern` 因 `toggled().is_some()` 且非 SelectionItem 而暴露。`aria_label` 提供可访问名称，`toggled` 精确同步 `ToggleState::On/Off`。
- **开关回调值**：若改用 `gpui-component` `Switch`，其 `on_change`/`on_click` 收到的是**新值** `!checked`（`gpui-base/src/switch.rs:395` `on_change(!checked, ...)`）。本实现自建 `Switch` 闭包按当前渲染快照取 `!snapshot.xxx_on` 直接传给 `controller.set_xxx(...)`，不做二次取反。
- **`Input` 绑定**：
  - 普通框：`.accessibility_id(...).aria_label(...).disabled(...)`；`Input::render` 内 `state.set_disabled` 并设置 `InputAccessibility`（`input.rs:776,898-906`），编辑区节点 `role=TextInput`、`author_id` 为 AutomationId、`value` 为当前文本（`exposes_accessibility_value=true` 且非掩码 → 暴露 `ValuePattern`）。
  - `ValuePattern.SetValue` -> `Input` 内建 `on_a11y_action(SetValue)` -> `replace_all` -> 发出 `InputEvent::Change`（`state.rs:1388-1400`）；`InputState::set_value`（程序回填）内部 `emit_events=false` 不发 `Change`，天然不会形成回调回环，仍保留 `syncing_inputs` 守卫。
  - 密码框：状态构造即 `.masked(true)`（视觉与 AccessKit 全程掩码），`Input` 设 `.content_type(InputContentType::Password)`（角色 `Role::PasswordInput` -> UIA `IsPassword=true`，`value_exposed=false` 不暴露 `value`），**不调用 `.mask_toggle()`**（该方法无参数、调用即开启眼睛按钮，`input.rs:465`）。键盘 / `WM_CHAR` 输入与 UIA 聚焦输入均经 `InputEvent::Change` 同步到 `controller.set_password(...)`。
  - 草稿回填仅在 `draft_epoch` 变化时执行 `InputState::set_value`（且当前值不同才写），平时用户打字不重置光标；`Scheme` / `Theme` `Select` 按 `scheme_index` / `theme_index` 用 `set_selected_index` 同步（不发 `Confirm` 事件）。
- **`Select`**：`SelectState<Vec<String>>`（`Vec<String>` 直接实现 `SearchableListDelegate`），选项文本精确为 `"SOCKS5"`/`"SOCKS5h"` 与 `"跟随系统"`/`"浅色"`/`"深色"`；不设 `title_prefix`（默认 `None` → `accessibility_value()` 返回纯选中项标题 `select.rs:604`），`BaseSelect` 触发器为 `Role::ComboBox` + `aria_expanded` + `aria_value` + `author_id`（`gpui-base/src/select.rs:271-280`），自带 `Click`/`Expand`/`Collapse` 的 `on_a11y_action`（`select.rs:298-309`）。订阅 `SelectEvent::Confirm(Some(value))` 映射到 `controller.set_scheme("socks5"/"socks5h")` 或 `controller.set_theme_index(0/1/2)`。
- **`AuthPanel` 展开三通道兼容**：容器 `AuthPanel` 为 `Role::Group` + `aria_expanded` + `on_a11y_action(Expand/Collapse)`（支持 `ExpandCollapsePattern.Expand()` 直派）；内部顶部 header 为无 AutomationId 的 `Role::Button`（`aria_label("代理认证")`、高度 ≥32px、无 `aria_expanded` 故 `is_invocable` 为真 → 带 `InvokePattern`），同时覆盖脚本 Fallback 1（找非 `Auth` 的子 Button Invoke）与 Fallback 2（点击面板左上 `Y+16` 区域）；`AuthState` 在 header 内始终渲染，4 个内容元素（`Auth`/`Username`/`Password`/`AuthError`）仅在 `auth_panel_expanded` 时渲染。
- **Esc 关闭模态框**：使用 `App::intercept_keystrokes`（在 `ProxyView::new` 注册并持有 `Subscription`），在按键匹配 keybinding/action **之前**拦截 `escape`（`app.rs:2983` 注释明确说明时机；`window.rs:7176-7190` 若被 `Escape` action 消费则不会走 `on_key_down` 监听器，这是不用单纯 `on_key_down` 的原因）。仅当 `dialog.is_some()` 且无 Ctrl/Alt/平台修饰键时调 `controller.close_dialog_cancel()` 并 `cx.stop_propagation()`。

## 2. 启动 / 单实例 / 托盘 / 关闭串联（`run_app`）

1. `AppRuntimeOptions::from_environment()`；`startup_launch`（`--startup`/`--silent` 忽略大小写）；`tray_feature_enabled = Controller::tray_feature_enabled(&runtime)`。
2. `tray_feature_enabled` 时先建 `SingleInstanceScope::new(&runtime)`（在 GPUI 启动前）：非主实例计算 `signaled = !startup_launch && scope.signal_existing()`，drop 后若 `startup_launch || signaled` 直接 `std::process::exit(0)`（零窗口、零闪烁）；手动启动信号失败回落 `scope=None` 继续自开窗口。`!tray_feature_enabled`（legacy 隔离/锁定）不建 scope、不建托盘、不做单实例。
3. `WindowOptions`：`960×660` DIP（`WindowBounds::centered`）、`window_min_size = 380×640`、`titlebar: Some(TitlebarOptions { title, appears_transparent: false, .. })`（原生 Windows 标题栏：`gpui_platform_windows/src/window.rs:487-491` 仅 `appears_transparent=true` 或 `titlebar=None` 时 `hide_title_bar=true`）。`show = !(startup_launch && tray_feature_enabled)`，避免 `--startup` 托盘启动闪窗（平台层 `show:false` 不调用 `SetWindowPlacement`、从不自动 `ShowWindow`，`window.rs:590-601` 与全文 `ShowWindow` 调用点已核查）。
4. 窗口闭包内一次性挂载：
   - `hwnd_from_window` → `attach_window_hooks(hwnd, 380, 640, tx)`、`set_window_icon_from_resources(hwnd)`、`SetWindowPos`（`SWP_NOACTIVATE | SWP_NOZORDER`，不改可见性）把窗口尺寸/居中位置精确设为 960×660 DIP（避免 `show:false` 时 `initial_placement` 未消费导致停留在 `CW_USEDEFAULT` 尺寸）。
   - `tray_feature_enabled` 时创建 `TrayIcon::new(hwnd, tx)` 并 `controller.set_tray_available(t.is_available())`（失败为 `None` 并置 `false`）；主实例 `scope.start_listening(tx)`（`scope` 存 View 字段保活）。
   - 初始 `set_close_to_tray(tray_feature_enabled && tray_available)`；`--startup` 且托盘可用则 `native::hide_window` + `controller.on_window_hidden_to_tray()`（保持隐藏并同步 `window_hidden=true`），否则 `native::show_and_activate`。
   - 不调用 GPUI `window.activate_window()`（它会消费 `initial_placement` 调 `SetWindowPlacement`），显隐统一用 `native::show_and_activate` / `native::hide_window`。
5. View 内 `cx.spawn` 40ms 定时循环（`WeakEntity` + `AnyWindowHandle::update`，窗口销毁后自动退出）：轮询 `controller.poll()`、排空 `native_rx`（`HiddenToTray` → `on_window_hidden_to_tray()`；`TrayLeftClick`/`ActivateExisting` → `on_tray_command(1001)` 只打开不 toggle；`TrayCommand(c)` → `on_tray_command(c)`；`TrayAvailabilityChanged` → `set_tray_available`），处理 `take_effects()`，同步 `window_title`、`theme`（`Theme::change` / system 跟随 `window.appearance()`）、`tray.set_state` 和 `close_to_tray`。UI 回调后亦立即执行 `apply_effects` 与同步，降低延迟。
6. 真正退出路径：
   - 托盘退出 `UiEffect::ExitApp` / 非托盘 `WM_CLOSE` 触发 `on_window_should_close`：先 `set_close_to_tray(false)`、drop `TrayIcon`（`NIM_DELETE`）与 `SingleInstanceScope`（停止监听并关句柄）、`controller.on_window_closed()`；`ExitApp` 另调 `window.remove_window()` + `cx.quit()`（`PostQuitMessage(0)`），普通 `WM_CLOSE` 返回 `true` 交 GPUI 关窗（最后窗口关闭时 `QuitMode::Default` 在 Windows 自动 `cx.quit()`）。两条路径均 `main` 正常返回，退出码 0。

## 3. 布局与 68 个 AutomationId 绑定

- 布局（干净的三段式纵向流，互不叠放）：
  - `Root`：`size_full` + `flex` `flex_col`（`display:flex`）+ `overflow_hidden`。
  - `Bar`：固定高 46px、`flex_shrink_0`，正常占流（含 `ModeBadge`、`Settings`/`SettingsLabel`）。
  - `ContentScroll`：`flex_1` + `min_h(0)` + `overflow_y_scroll`，严格位于 `Bar` 底部与 `Footer` 顶部之间，绝不延伸进 Bar 或 Footer 底下。
  - `Footer`：正常流式排在根容器最后，`flex_shrink_0`，固定紧凑高度：宽 `>=680` 为 `80px`（横向单排，`py=6px`），宽 `<680` 为 `120px`（`TestArea` 上、`Actions` 下两行，`py=6px`）；不再使用绝对定位叠加。
  - `Workspace` 正常内边距（非紧凑 `px=20pt=14`，紧凑 `px=12pt=12`）+ 底部 padding（非紧凑 32px、紧凑 28px），保证末部元素（含密码框）可滚入 `ContentScroll` 视口。
  - `Status` 仍挂 `accessibility_id("Status")` 且 `aria_value` 为完整 `status_text`（UIA `Name` 不截短）；视觉通过 `.line_clamp(2).line_height(px(16.)).max_h(px(36.))`（`gpui` `styled.rs:145` `line_clamp` 设置 `text_style.line_clamp` 并 `overflow_hidden`，`shape_text(..., max_lines=line_clamp)` 在 `text.rs:762` 限制行数）限制为最多 2 行（实测 ≤32px 高，远低于 80px）。Footer 内 `TestResult`/`HttpTestResult`/`SocksTestResult`/`TestTargetNote` 同样 `.line_clamp(1).line_height(px(14.))` 保证固定高度内不溢出。
- 断点：`<760` 单栏（`Editor` 上 `RightColumn` 下）；`<680` Footer `TestArea`/`Actions` 上下堆叠、`Status` 左对齐（flex 顺序调整 + 间距）、`Workspace` padding 12、`SettingsLabel` 不渲染；`<440` `Bar` 副标题 `"2.0"` 不渲染。
- 68 个 AutomationId 全部覆盖（逐项清单见测试与最终报告）：
  - `Role::Group`（`group_node`）：`Root, Bar, BannerGroup, BannerActions, Editor, SocksFields, AuthPanel, Preview, Summary, Variables, CurrentVariables, RightColumn, Footer, TestArea, Actions, ContentScroll, Workspace, Preferences`。
  - `Role::Label` + `aria_value`（`text_node`，`Name` = 文本）：`ModeBadge, SettingsLabel, Actual, Scope, SavedInfo, PowerHint, Banner, Changes, PreviewTitle, PreviewHelp, AuthState, HostError, PortError, SocksHostError, SocksPortError, BypassLabel, BypassError, AuthError, TestLabel, TestResult, HttpTestResult, SocksTestResult, TestTargetNote, Status, AutoStartError, AutoStartNote, DataPathNote, ConnectionTestNote`。
  - `button_node`（`Role::Button` + `aria_label` + `accessibility_id`）：`Settings, RecoverButton, ResetStateButton, RefreshCurrent, Test, Discard, Apply`。
  - `switch_node`（`Role::Switch` + `aria_toggled` + `aria_label` + `accessibility_id`）：`Power, Http, Socks, Reuse, Auth, AutoStart`。
  - `Input`（自带 `.accessibility_id`）：`Host, Port, SocksHost, SocksPort, Bypass, Username, Password`（最后一个仅出现在密码字段构建处）。
  - `Select`（自带 `.accessibility_id`）：`Scheme, Theme`。
  - 条件渲染与 CONTRACT 5.2 完全一致：未满足条件时对应元素不生成（不在 UIA 树）。

## 4. 自测（全程无可见窗口、不启动 EXE、不跑 UIA）

- `src/ui/tests.rs` + `tests/ui_smoke.rs`：纯断点与映射单测、各元素构建器 `write_a11y_info` AccessKit `Node` 断言、真实 `Controller`（内存 mock 引擎/FileStore/Protector，隔离只读未写入的 Run 子键路径）注入完整 `ProxyView` 的 GPUI `test-support` 无头测试：
  - 全部 AutomationId 唯一且 `GlobalElementId` path 无冲突；条件渲染开/关两态均断言。
  - `TestLabel`/`ModeBadge`/`Status` 的 `Role::Label` 与 `value`，`Power` `checked`，`Host`/`Password` 的 `role` 与 `value`（密码不暴露 value），`Preferences` 开闭元素出现/消失、无 `"取消"` 按钮。
  - 真实 `Window::dispatch_keystroke` Escape 关对话框、`window.click` 开关/按钮/取消按钮回调链路。
  - 640 最小高度与 380 最小宽度下 Footer 固定底部且 `Test`/`Apply`/`Discard` 在可视区内；`ContentScroll` 滚轮事件真实滚动内容。
