# ProxyEnv Rust (GPUI + AccessKit) UIA 验证脚本（T7 适配版）

本目录是 `tests/Verify-UiIsolated.ps1`、`tests/Verify-UiConnectionTest.ps1`、`tests/Verify-UiTray.ps1` 针对 **Rust `ProxyEnv.exe`（GPUI 0.3.0 自绘窗口 + AccessKit Windows UIA 提供程序）** 的适配副本。原版 WinUI 脚本与 `tests/*.cs` **一字未改**。

> **运行阶段红线（CONTRACT.md §0.5）**：三个脚本会启动真实可见 GUI 窗口、发送鼠标键盘与 UIA 模式调用、测试托盘。**Wave A / Wave B 阶段严禁执行任何本目录脚本的主体、严禁做桌面 UIA**（T7 阶段仅做了静态 AST 解析、文本比对与内嵌 C# 的离线编译检查，未启动任何 GUI、未运行 UIA）。只能在主会话统一安排的 **Wave C 串行独占桌面窗口** 内、无其他代理并行操作桌面时执行。

## 1. 运行环境与用法

### PowerShell 版本（重要）
- 本机已安装：**Windows PowerShell 5.1.26100.9444**（Desktop）与 **`pwsh` 7.7.1**（Core），以及 **dotnet 10.0.405**。
- 原脚本使用 .NET 5+ 才有的 `[System.Security.Cryptography.SHA256]::HashData(...)` 和 `[Convert]::ToHexString(...)`（`Verify-UiTray.ps1` 原版第 17 行就强制检查 PS 7+），因此**必须用 `pwsh`（PowerShell 7+）执行脚本主体，不能用 `powershell.exe`（5.1）**。三个新脚本均已带显式 PS 7+ 守卫。
- 三个 `.ps1` 均以 **UTF-8 with BOM** 保存，中文文案字面量无乱码风险；`Parser::ParseFile` 在 5.1 与 7.7.1 下均返回 `errors = 0`（语法本身不含 PS7 专有语法）。原无 BOM 的 `tests/*.ps1` 在 5.1 `ParseFile` 下会按 ANSI/GBK 误读中文，属原版已知现象，不影响 `pwsh` 7 运行。

### 默认参数

| 脚本 | `-ExePath` 默认值 | `-OutputDir` 默认值（相互独立，证据不互相覆盖） | 其他参数（与原版一致） | 主摘要文件 |
|---|---|---|---|---|
| `Verify-UiIsolated.ps1` | `<repo>\target\release\ProxyEnv.exe` | `<repo>\dist\rust-proof\isolated` | — | `summary.json` |
| `Verify-UiConnectionTest.ps1` | `<repo>\target\release\ProxyEnv.exe` | `<repo>\dist\rust-proof\connection` | — | `conn-test-summary.json` |
| `Verify-UiTray.ps1` | `<repo>\target\release\ProxyEnv.exe` | `<repo>\dist\rust-proof\tray` | `-AutoStartToggleId "AutoStart"`、`-StartupTimeoutSec 45` | `tray-summary.json` |

其中 `<repo>` = 脚本所在目录 `tests/gpui` 上溯两级（`Split-Path (Split-Path $PSScriptRoot -Parent) -Parent`）。截图文件名与原版保持一致，写入各自的 `$OutputDir`。

### 调用示例（仅在主会话批准的 Wave C 桌面窗口内）

```powershell
$OutputEncoding = [Text.Encoding]::UTF8
[Console]::OutputEncoding = [Text.Encoding]::UTF8
$env:DOTNET_CLI_TELEMETRY_OPTOUT = "1"

pwsh -NoProfile -ExecutionPolicy Bypass -File tests\gpui\Verify-UiIsolated.ps1
pwsh -NoProfile -ExecutionPolicy Bypass -File tests\gpui\Verify-UiConnectionTest.ps1
pwsh -NoProfile -ExecutionPolicy Bypass -File tests\gpui\Verify-UiTray.ps1
# 也可由验收方指定 EXE 与证据目录：
pwsh -NoProfile -ExecutionPolicy Bypass -File tests\gpui\Verify-UiIsolated.ps1 -ExePath 'D:\...\ProxyEnv.exe' -OutputDir 'D:\...\proof\isolated'
```

### 回环夹具复用（ConnectionTest）
- `Run-LoopbackFixture.cs` 路径解析：**优先** `$PSScriptRoot\Run-LoopbackFixture.cs`，找不到时**回退** `(Join-Path (Split-Path $PSScriptRoot -Parent) 'Run-LoopbackFixture.cs')`，因此直接复用仓库原文件 `tests/Run-LoopbackFixture.cs`（不复制到本目录，也不修改它）。其 `#:include ../tests/LoopbackFixture.cs` 相对于该 `.cs` 自身所在目录 `tests/` 解析，不受调用脚本位置影响。
- 子进程以 `dotnet run --file <绝对路径> -- <fixtureDir> <loopbackJson>` 启动（`UseShellExecute = $false`），并在父进程和 `$fpsi.Environment` 上设置 `DOTNET_CLI_TELEMETRY_OPTOUT=1` 与 UTF-8 编码。夹具进程通过 `stop.signal` 文件正常退出，无需强杀（`finally` 仍保留原有超时强杀兜底）。

## 2. 真实环境保护与隔离规则（与 CONTRACT.md 第 0、3.1、3.6 节对齐）

- 仅使用 `HKCU\Software\ProxyEnv2.IsolatedTests\<唯一实例ID>\Environment` 与 `<TEMP>\ProxyEnv2.IsolatedTests\<唯一实例目录名>`（每轮运行以新 GUID 命名）；生产默认路径 `%LOCALAPPDATA%\ProxyEnv2` 只读快照校验存在性/文件名/哈希。
- `PROXYENV2_VERIFY_TRAY=1` 只按需设置到**单个子进程的 `ProcessStartInfo.Environment`**（Tray 脚本的托盘用例），且 Isolated / ConnectionTest 启动子进程时显式 `Remove("PROXYENV2_VERIFY_TRAY")` 与 `Remove("PROXYENV2_LOOPBACK_TEST_FILE")`（Isolated 普通隔离用例，防止宿主机环境残留误开托盘单实例或误改回环策略）；ConnectionTest 保留其显式回环变量。Tray 脚本启动前仍拒绝与任何已在运行的 `ProxyEnv` / `ProxyEnv.App` 进程并存，绝不关闭非本脚本创建的进程。
- **清理收敛**：只删除本实例创建的精确 GUID 叶注册表子树（Isolated 的 `UiVerification.<guid>`、ConnectionTest 的 `ConnUi.<runId>` 与 `ConnUiNoLoop.<runId>`、Tray 的 `TrayUi.<guid>` 与 `TrayLegacy.<guid>`）与本实例 GUID 目录。**删除了原 Isolated/ConnectionTest `finally` 中“父键/父目录为空时删除共享 `Software\ProxyEnv2.IsolatedTests` 和 `<TEMP>\ProxyEnv2.IsolatedTests`”的代码**（与原版 Tray 的安全规则一致，杜绝误删并行实例共享父级）。这不减少任何断言：原 `isolatedTestKeyRemoved`、`isolatedRegistryTreesRemoved`、`isolatedDataDirectoriesRemoved` 断言全部原样保留。
- 真实环境前后对比：三个脚本均保留真实 `HKCU\Environment` 前后哈希指纹一致性断言；Tray 原样保留真实 `Run` 值、写时间戳与 `ProxyEnv2` 全部断言；另外在 **Isolated 与 ConnectionTest 各新增 1 个断言 `$summary.checks["realHkcuRunUnchanged"]`**（前后对真实 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 所有值哈希做逐行比较），满足红线 #5 对所有脚本“真实 Environment 与真实 Run 前后对比”的要求（纯增量，0 删改）。
- 凭据与敏感值保护：日志、dump 与错误信息不打印密码/用户名输入值明文；UIA 文本聚合与 dump 均只读取元素标签 `Name`，**绝不读取 `Edit`/`Password` 的 `ValuePattern` 值**；原 `noPlaintextSecretInConfigOrStateFiles`、`uiWindowTextNeverShowsPassword`、`externalValueMaskedInRealWindowText`、`proxyCredentialsNeverSentInsideTlsToTarget` 等脱敏断言原样保留。

## 3. 与原版差异点与 AccessKit 适配辅助函数行为

三个脚本各自内嵌全部公共辅助函数与 Win32 P/Invoke（`Win32Shot` / `Win32ConnShot` + `Win32ConnMove` / `Win32TrayVerify` 类中追加方法，不覆盖原方法），**完全自包含，不 dot-source 外部辅助脚本**。公共函数库在三个脚本间保持一致（因此 Isolated/Tray 也内嵌了 `Select-ComboOption` 等公共函数，主流程按需调用）。

### 3.1 进程与主窗口定位（不依赖进程名或 ClassName）
- **不硬编码** `ProxyEnv.App` 进程名、`WinUIDesktopWin32WindowClass`（已置 `$null`）或 GPUI 类名（如 `Zed::Window`）。
- `Get-MainWindowHandleForPid([uint32]$processId, [bool]$wantVisible = $true)`：先用 `AndCondition(ProcessIdProperty == pid, ControlTypeProperty == Window)` 枚举 `RootElement` 顶层 `ControlType.Window` 窗口，按可见性与最大面积选主窗口 HWND；找不到时用 `EnumWindows`（按精确 PID，排除 `IME`/`MSCTFIME UI`/`#32768`/`OleMainThreadWndClass`/`*Popup*` 等类，尺寸 ≥ 300×200）兜底，可找隐藏 HWND。
- `Get-MainWindowHandleForPid` 用于启动等待循环（保留原 45s 超时、3000/3500ms 稳定等待和原超时 throw 文本）及窗口句柄获取；原 check 中的 `$p1.MainWindowHandle -eq [IntPtr]::Zero`（隐藏判定）等表达式原样保留，并在读取前调用 `$p.Refresh()`。
- Tray 的 `Find-MainHwndForPid` 保留原签名 `($processId, $wantVisible, $matchTrayHwnd)`，改为按 PID 顶层未拥有非子窗口 + (`UIA ControlType.Window` 或窗口矩形 ≥ 300×200)，并在 `matchTrayHwnd` 时仍严格用 `Test-TrayRegisteredOnHwnd`（`Shell_NotifyIconGetRect`，`uID = 1`）验证是挂托盘图标的精确 HWND。

### 3.2 元素查找、可见性与按钮查找（只读函数绝不点击/移动鼠标/改焦点）
- `Find-ById($root, $id)` / `Find-OptionalById($root, $id)`：先在 `$root` 下按 `AutomationIdProperty` 找 `Descendants`；找不到时再搜索**同 `ProcessId` 的其他顶层 UIA 窗口**（兼容 T6 把对话框渲染成 GPUI `Root` 内 overlay 或独立顶层 HWND 两种情况）。找不到时 `Find-ById` 的 throw 文案与原版逐字一致。
- `Test-ElementVisibleObj($el)` / `Test-ElementVisible($root, $id)`：
  - 元素不存在（`$null`）→ `$false`；
  - `Current.IsOffscreen -eq $true` → `$false`；
  - `Current.BoundingRectangle` 的 `Width <= 0` 或 `Height <= 0` → `$false`；
  - 否则 `$true`。
  - 依据：`accesskit_windows 0.34` 源码中 `IsOffscreenPropertyId` 未显式实现（返回 `Variant::empty()`），因此 GPUI 隐藏控件主要靠**不渲染（不在 UIA 树中）**，辅以 0 尺寸矩形判定不可见。对应替换了 ConnectionTest 的 `$socksOffscreen`（`$socksOffscreen = -not (Test-ElementVisible ...)`）、Tray 的 `$prefNotOpened`、`AutoStart` 两处 `Wait-Until`、`Get-OptionalErrorText`（额外加 0 尺寸判断）与 `-OnlyOnscreen` 按钮过滤。
- `Find-ButtonInProcess`：强制 `AndCondition(ControlType == Button, Name == 目标文本)`（不会匹配同名静态文本 `Text`），遍历目标 PID 的所有顶层 UIA 窗口，并用 `RootElement.FindFirst(Descendants, AndCondition(ProcessId, Button, Name))` 覆盖独立对话框 HWND，持续轮询。保留各脚本原超时语义：
  - Isolated：默认 `8000ms`，超时 `throw "Button '$name' not found in process $processId within timeout."`（原文未改）；
  - Tray（及 ConnectionTest 内嵌公共版）：默认 `6000ms`，超时返回 `$null`，保留 `[switch]$OnlyOnscreen`。

### 3.3 Invoke、Toggle、可见区滚动（基于 GPUI AccessKit 源码核实的行为）
本地 `gpui-0.3.0` / `gpui-base-1.2.0` / `gpui-component-1.2.0` / `accesskit_windows-0.34.0` 源码确认：
- `Button`（`Role::Button`）暴露 `InvokePattern`，`Switch`/`CheckBox` 因 `aria_toggled` 暴露 `TogglePattern`（其 UIA `ControlType` 分别为 `Button` 和 `CheckBox`），二者在 `accesskit_windows` 中最终都走 `Action::Click`。
- AccessKit action 由适配器异步派发给 GPUI UI 线程处理（不能调用后 0ms 立刻读状态重试）。GPUI `handle_a11y_action` 对 `Click` 的内建处理是在节点 bounds 中心合成 `MouseDown`/`MouseUp` 走内部 `dispatch_event` —— 不要求窗口在前台 Z-order 最前（不遮挡内部命中测试），但**要求节点中心位于窗口当前可见视口内**（被滚动出 `ContentScroll` 裁剪区则点不到）。

因此辅助函数行为如下：
- `Ensure-ElementInView($el)`（仅交互函数调用，只读函数不调用）：先试 `ScrollItemPattern.ScrollIntoView()`（GPUI 0.3.0 未实现，做了 `try/catch`），再检查元素中心是否在所属窗口矩形安全区内（避开原生标题栏 `Top+56` 与底边 `Bottom-24`）；超出则用 `PostMessageW(WM_MOUSEWHEEL)`（`PostWheel` 纯消息投递，不移动物理鼠标）对窗口内安全点上下滚轮直到可见（最多 8 步）。隐藏窗口不滚动、不前置。
- `Invoke-Button($el)`：保留 Tray 原有的 `IsEnabled` 守卫 throw（其他两脚本与原逻辑一致不额外拦截 disabled）；调 `Ensure-ElementInView` 后用 `InvokePattern.Invoke()`；无 `InvokePattern` 时回退中心物理鼠标点击（`SetCursorPos` + `mouse_event`）。**绝不自动重试 Invoke**（防止对 `Test` 按钮点两次变成“开始又取消”）；Tray 的 `Invoke-ButtonByIdWhenEnabled` 原循环原样保留。
- `Get-ToggleState($el)` / `Get-ToggleOn($el)` / `Set-Toggle($el, $on)` / `Set-ToggleOn` / `Set-ToggleOff`：
  - 读取优先 `TogglePattern.Current.ToggleState`（无该 pattern 返回 `$null`，`Get-ToggleOn` 为 `$false`）。Isolated 原 L345 的直接 `GetCurrentPattern(TogglePattern)` 已收敛为 `$authToggleState = Get-ToggleState ...`（原 check RHS 未改）。
  - 写入先比较当前状态与目标状态，不同才调一次 `Toggle()`，随后轮询最多 2.5s（100ms 间隔）等状态到达目标即返回（防异步未生效时重复点击导致双翻转）。
  - 兜底（无 `TogglePattern` 或超时未达目标）：先复查状态避免重复切换，再对缺失 TogglePattern 的情况尝试一次 `InvokePattern.Invoke()`，最后兜底一次中心鼠标点击并轮询确认。
  - 保留 Tray 的 `IsEnabled` throw 守卫与结尾 `[void]` 式 3s 状态等待语义。

### 3.4 文本框、密码框与 AuthPanel 展开
- `Set-TextValue($el, $value)` / `Get-TextValue($el)`（普通非掩码 Input）：
  - `Get-TextValue` 读 `ValuePattern.Current.Value`（GPUI `Input` 设置了 `aria_value`），失败回退 `TextPattern.DocumentRange.GetText(-1)`，再失败返回 `""`。
  - `Set-TextValue` **先试 `ValuePattern.SetValue`** 并轮询 2s 确认文本一致（GPUI `handle_accessibility_set_value` 走 `replace_all` → `replace_text_in_range` → `emit_change` 发出 `InputEvent::Change`，会触发 Controller 草稿更新；且无需前台焦点，对 Isolated 的 A/B 双进程后台窗口编辑特别友好）。若不可用或未生效，走键盘兜底（聚焦 + Ctrl+A + Unicode 输入）并再轮询 2s，仍失败才显式 throw 辅助错误。
- `Set-PasswordValue($el, $value)`（`Password` 字段）：GPUI 掩码输入为安全设计不暴露 `value`（`value_exposed=false`），通常**没有 UIA `ValuePattern`**。辅助函数先试 `ValuePattern`（兼容未掩码情形），失败/不支持则用键盘兜底：`SetFocus()` + `SetForegroundWindow(所属窗口)` + 中心点击聚焦，再 `SendInput` 发送 `Ctrl+A`（每次按键间隔 30–45ms，确保 GPUI `GetKeyState(VK_CONTROL)` 读到按下态），最后以 `KEYEVENTF_UNICODE`（`SendInput`）逐 UTF-16 码元发送 `$value` —— 直接产生 `WM_CHAR` 进入 GPUI `input_handler.replace_text_in_range`，**支持中文 `中文` 与 `@`、`:` 等符号，不受键盘布局或 IME 影响**。
  - 注：掩码密码读回 `Get-TextValue` 会返回 `""`（不抛错）。原脚本 Isolated 的 `$restoredPass`（原 L344）虽然被读取，但原 check `restartRestoresSavedFields` 只断言 `$restoredPort`、`$restoredUser` 与 `$authToggleState`（未读 `$restoredPass`）；密码恢复正确性由原有 `restartReappliedExactDecryptedPassword`（重新改端口应用并比对隔离键 URL 精确凭据编码）功能验证，未减少任何断言。
- `Ensure-ElementExpanded($root, [string]$containerId, [string]$probeId, [int]$timeoutMs = 8000)`（`AuthPanel`，**Wave C 第一轮修复后改为传 ID 字符串**）：
  - 背景：折叠时 `ui.rs` 不渲染 `Auth`（符合契约），旧写法在参数位置写 `(Find-ById ... "Auth")` 会在进入 helper 前因 PowerShell 参数提前求值而抛错。现所有调用点只传 `$root` 与字符串字面量：Isolated 为 `Ensure-ElementExpanded $root1 "AuthPanel" "Auth"`，ConnectionTest 为 `Ensure-ElementExpanded $root "AuthPanel" "Auth"`（经 AST `CommandAst` 审计确认全仓库 3 脚本调用点 0 处传 `Find-ById`）。Tray 主流程不调用此函数，但内嵌了同一公共定义。
  - helper 内部所有查找均用**非抛错 `Find-OptionalById` / `Test-ElementVisible`**：每次动作与轮询重新查探针元素，先检查探针 `Auth` 是否已存在且可见——已可见直接返回，**绝不反向折叠**；
  - 未找到或不可见时按有界总超时（默认 8000ms）依次尝试：`ExpandCollapsePattern.Expand()`（其后轮询最多 2s 或剩余预算）→ 容器内可见头部 `Button` 子元素（排除 `$probeId` 自身，`Invoke-Button` 点击后轮询最多 2s 或剩余预算）→ 容器顶部标题条点击并轮询至 `$timeoutMs` 超时；
  - 若超时仍不可见，helper **安静返回不抛新错**，紧接着调用点原有的 `Set-ToggleOn (Find-ById $root1 "Auth")` / `Set-Toggle (Find-ById $root "Auth")` 中**原封不动的 `Find-ById`** 按原语义抛原错（断言强度未减），其后 `Start-Sleep -Milliseconds 900`（Isolated）/ `600`（ConnectionTest）稳定等待亦原样保留。
- **其它自定义 helper 参数提前求值审计（第一轮新增）**：用 AST 列出全部把 `(Find-ById ...)` 结果作为参数传入自定义 helper 的调用点逐一排查——
  - `Set-Toggle`/`Set-TextValue`/`Set-PasswordValue`/`Invoke-Button` 的参数都是**调用那一刻按契约就应已渲染**的常驻或刚展开完成的控件（`Auth`/`Username` 在 `Ensure-ElementExpanded` 轮询确认 `Auth` 可见 + 原 900/600ms sleep 之后；`SocksHost`/`SocksPort` 在 `Set-Toggle Reuse $false` 已轮询确认 ToggleState 为 Off + 原 400ms sleep 之后；`Port`/`Host`/`Power`/`Http`/`Discard`/`Apply`/`Test`/`Scheme` 常驻），无需把"找元素"职责交给这些写值 helper；
  - 针对刚展开/切换状态后控件 `IsEnabled` 可能晚一帧同步的情况，在 Isolated/ConnectionTest 的 `Set-Toggle` 开头、`Set-TextValue`/`Set-PasswordValue` 键盘兜底前加了**非抛错 `IsEnabled` 就绪短等待（最多 1.5s）**，`Set-TextValue`/`Set-PasswordValue` 键盘写入也最多做 2 轮尝试（仅防止控件刚可编辑时第一帧按键被丢弃，最终值匹配要求与失败 throw 不变）；
  - ConnectionTest 的 `Wait-TestIdle`/`Run-TestAndWaitIdle`/`Wait-ElementName` 三个测试等待循环体内改用 `Find-OptionalById` + `try/catch` 非抛错读取 `TestLabel`/`TestResult`/`$id` 文本，防止 AccessKit 树刷新瞬间读空打断轮询（**成功判定条件与全部原超时 throw 语句 AST 文本逐字未变**）；
  - Isolated 重启后读 `$authToggleState`（原 L345）改为先做最多 3s 的非抛错 `Find-OptionalById` 就绪轮询，仍拿不到再执行原 `Get-ToggleState (Find-ById $root2 "Auth")` 兜底抛原错，`restartRestoresSavedFields` 的 check 表达式原样未改。

### 3.5 ComboBox / Select（`Scheme` 与 `Theme`）
源码确认 `gpui-component 1.2.0` 的 `Select`（底层 `gpui-base` `BaseSelect`）：
- 触发器角色 `Role::ComboBox`（`ControlType.ComboBox`），带 `aria_expanded(open)`（暴露 `ExpandCollapsePattern` 并原生注册 `AccessibleAction::Expand`/`Collapse` 处理器）和 `aria_value`（`accessibility_value` = 当前选中项文本，暴露 `ValuePattern`，`Current.Value` 即选中项文本如 `"SOCKS5"`）。由于关闭弹窗时选项节点不在树中，`SelectionPattern.GetSelection()` 常为空，故 **`Get-ComboSelectedText` 优先读 `ValuePattern.Current.Value`**，再回退 `SelectionPattern` 与已知选项 `Name`。
- 下拉选项行为 `Role::ListItem`（`ControlType.ListItem`），`aria_label` = 选项标题（`Name` 精确等于 `"SOCKS5"`/`"SOCKS5h"` 或 `"跟随系统"`/`"浅色"`/`"深色"`）且带 `aria_selected`（`SelectionItemPattern` 可用，`Select()` 映射为对节点的 `Click` action → 触发列表项 `on_click` 确认选中）。
- `Select-ComboOption($combo, $itemName, [string[]]$Options = $null)`（保留 `Select-ComboItemByName` 兼容包装函数）：
  1. `$Options` 未传时按 AutomationId 推断：`Scheme` → `@('SOCKS5','SOCKS5h')`，`Theme` → `@('跟随系统','浅色','深色')`（ConnectionTest 主流程也显式传了 `-Options`）。索引回退用 `[Array]::IndexOf`。
  2. 在 10s 轮询窗口内：先用 `ExpandCollapsePattern.Expand()` 展开（无该 pattern 则聚焦点击/按 Down 展开）→ 在 `$combo` 子树及该 PID 所有顶层窗口下找 `Name` **精确等于** `$itemName` 且 `ControlType` 属于 `ListItem`/`MenuItem`/`Button`/`Custom`（排除静态 `Text` 标签）的选项。
  3. 依次尝试并验证选中结果：`SelectionItemPattern.Select()` → `InvokePattern.Invoke()` → 选项矩形中心物理鼠标点击 → 键盘 `Home`（`SelectFirst`）+ `Down` × `$targetIndex`（`SelectDown`）+ `Enter`（`Confirm`）。每种方式后都轮询 `Get-ComboSelectedText` 确认。
  4. 确认选中后调用 `Close-ComboPopup`（`ExpandCollapsePattern.Collapse()`，原生触发 GPUI `Collapse` 关闭弹窗；未收起再按 Escape）并 `Start-Sleep 300ms` 再次确认值保持为 `$itemName` 才返回（沿用原版“先确认选中再收起并复验”的语义）。
  5. 超时 `throw "Combo selection did not reach '$itemName' (current: '$(Get-ComboSelectedText $combo)')"` —— 与 ConnectionTest 原 throw **逐字一致**。
- 注：原 3 个脚本只在 ConnectionTest 选择 `Scheme`，没有对 `Theme` 的操作或断言（`Theme` 支持已在 `Select-ComboOption` 中就绪，供需要时调用，未向原脚本强加新 Theme 流程）。

### 3.6 全窗口文本聚合与状态文本读取
- `Get-AllTextUnder` / `Get-AllText`（共用 `Get-UiTextAggregate`）：原版只收集 `ControlType.Text` 的 `Name`；GPUI 下文本角色主要是 `Role::Label`（`ControlType.Text`），而对话框标题/按钮文字可能在 `Button`（`ControlType.Button`）或状态容器上。为兼容 GPUI 角色并保持原业务含义，聚合 `ControlType` ∈ {`Text`, `Button`, `StatusBar`, `ListItem`, `MenuItem`} 的**可见元素 `Current.Name`**（用服务端 `OrCondition` 过滤保证轮询性能），**排除 `Edit`/`ComboBox` 输入值与 `IsPassword` 节点**；同时覆盖同 PID 的其他可见顶层窗口（兼容独立 HWND 对话框），用 `" | "` 连接。正向 `.Contains(...)` 与脱敏 `-not .Contains(密码)` 检查语义不变（脱敏检查覆盖范围只严不松）。
- `Get-TextBlockName`（Tray）：优先返回原 `$el.Current.Name`；仅当其 `Name` 为空且元素可见时，回退聚合其下 `ControlType.Text` 后代 `Name`（防 T6 用无自身 Name 的容器包裹 `Status`/`Banner`）。原 check 表达式未改。

### 3.7 窗口尺寸、截图、关窗与托盘原生消息
- `MoveWindow`/`GetWindowRect`/`GetDpiForWindow` 与 `PrintWindow`（`Save-WindowShot`/`Capture-OwnWindow`/`Save-PrintWindowPng`）及 `BitBlt` 兜底（保留中心像素 `BelongsToProcessAtCenter` 属主 PID 校验与原安全 throw）全部保留。
- **`minimumWindowHeight640DipEnforced` 公式按 C# 原公式修正工作区钳制（Wave C 第一轮修复 #2）**：
  - 原脚本公式漏算了 C# 的最小高度显示器工作区上限：`src/ProxyEnv.App/MainWindow.xaml.cs:149-151`（`SetMinimumSize` 方法体 145–153 行，公式在第 151 行）原文为 `var workArea = DisplayArea.GetFromWindowId(AppWindow.Id, DisplayAreaFallback.Primary).WorkArea; presenter.PreferredMinimumHeight = Math.Min(workArea.Height, (int)Math.Ceiling(640 * scale));`。注：本轮提示中提到的 `:158-160` 经核对源文件实际已是 `ResizeLayout` 代码，公式在 **151** 行，此处按真实行号引用。
  - 本机实测：屏幕物理 Bounds = 1280×1024、WorkingArea = 1280×952（物理高度 **952 px**），DPI = 144（`scale = 1.5`），`ceil(640×1.5) = 960`，C# 正确最小高度 = `min(952, 960)` = **952 px**（T4 `native.rs` 与窗口实测最小高度均为 952，产品代码正确）。原脚本期望 `minExpectedPx=960` 因而误判失败。
  - 新脚本（Isolated L1143–1158）保留原 `MoveWindow(..., 300, ...)` 强缩 300px 与 500ms 等待，改用 `[System.Windows.Forms.Screen]::FromHandle($hwnd1).WorkingArea.Height` 取窗口所在监视器工作区物理高度，`$expectedMinPx = [Math]::Min($workAreaHeightPx, [int][Math]::Ceiling(640 * $scale))`，断言改为：
    `$summary.checks["minimumWindowHeight640DipEnforced"] = (($minHeightPx -ge ($expectedMinPx - 2)) -and ($minHeightPx -le ($expectedMinPx + 2)) -and ($minHeightPx -gt 300))`
    既验证 300px 强缩被托住（`> 300`），又验证精确卡在预期最小高度 ±2px（而非仅仅下限，原上限 `640*scale+12` 过宽，新判定比原判定更严格且公式与 C# 一致）。
  - Isolated 的 `$summary` 新增 `observations = [ordered]@{}`，记录 `minHeightScale`、`minHeightWorkAreaPx`、`minHeightExpectedPx`、`minHeightActualPx` 四个观测值（写入 `summary.json`）。check 键名不变。
- `Close-ProcessMainWindowNoKill($p, $hwnd = 0)`：先调原 `$p.CloseMainWindow()`（向 `MainWindowHandle` 发 `WM_CLOSE`）；仅当其返回 `$false`/异常时才向已知 `$hwnd`（或按 PID 找到的 UIA `Window` HWND）`PostMessageW(WM_CLOSE)`。**不执行任何强杀**，保持原 `WaitForExit` 超时与退出码断言。Tray 中所有主流程关窗调用都传入原已验证的精确主 HWND（如 `$hwnd1`、`$hwndS`），确保触发 T4 `attach_window_hooks` 的 close-to-tray 隐藏。
- 托盘交互**原样保留 Win32 原生消息与 Shell 坐标方式**（脚本本身不使用鼠标点托盘坐标，而是用托盘回调消息 + 原生 HMENU/WM_COMMAND）：
  - 回调消息 `RegisterWindowMessageW("ProxyEnv.TrayIcon.Callback")` 与 `lParam`（`WM_CONTEXTMENU` 0x7B、`WM_RBUTTONUP` 0x205、`WM_LBUTTONUP` 0x202）→ `PostMessageW` 到主 HWND；
  - `EnumWindows` 按 PID + `#32768` + `IsWindowVisible` 找原生弹出菜单；`MN_GETHMENU`/`GetMenuItemID`/`GetMenuState`/`GetMenuStringW` 读精确 ID（1001/1002/1003）、标题（`"打开设置"`/`"退出"`/`"启用代理"`/`"停用代理"`）和 `MF_GRAYED`；`PostMessageW` 定向 ESC 关菜单确认关闭后发 `WM_COMMAND`（`wParam = 1001/1002/1003`）到主 HWND；
  - 直接 `PostMessageW` `WM_COMMAND` 1002 测 `canToggle` 门禁、左键回调恢复窗口、`Shell_NotifyIconGetRect(uID=1)` 校验图标注册/释放、Explorer 自身 UIA（`Shell_TrayWnd`/`NotifyItemIcon`/溢出窗口，均为系统 Shell 类名非 WinUI 类名）读托盘 tooltip 等全部原样保留。
- **隐藏恢复窗口后的联合 UI 状态读取加有界轮询（Wave C 第一轮修复 #3）**：
  - `trayHiddenToggleSyncedPowerOnAndStatusAfterRestore`（Tray 新 L1770–1793）：保留原有 `Invoke-TrayMenuCommandViaMenu ... CmdOpen`、可见性 `Wait-Until` 和 `$root1 = Get-RootFromHwnd $hwnd1`；随后用 `Wait-Until`（**3000ms 上限、120ms 间隔**）轮询，每次循环重新调用 `$rCur = Get-RootFromHwnd $hwnd1` 获取最新 UIA root，内部用 `Find-OptionalById $rCur "Power"` 与 `Get-TextBlockName $rCur "Status"` 加 `try/catch` 防瞬态找不到抛错；循环条件为 `$pwOn -and $stTxt.Contains("已从托盘启用代理并保存")`。
  - 循环结束后用最终读数计算 `$trayHiddenSyncedOk = ($trayHiddenPower -and $trayHiddenStatus.Contains("已从托盘启用代理并保存"))`（与原联合断言条件完全一致、不放宽），赋给原 check 键 `$summary.checks["trayHiddenToggleSyncedPowerOnAndStatusAfterRestore"] = $trayHiddenSyncedOk`；最终实际读到的 `power` 与 `status` 写入 `$summary.observations["trayHiddenRestorePowerOn"]` 和 `$summary.observations["trayHiddenRestoreStatus"]`。
  - 其它“从隐藏恢复窗口”位置已逐一审计：Phase 3（无配置 1002 恢复、菜单 1001 恢复、左键恢复）、Phase 5b（外部删配置/损坏配置恢复）、Phase 7（隐藏态失败恢复）原本就已在读联合状态前有 `Wait-Until` 轮询窗口可见性或 `Status` 文本（且 `Wait-Until` 自带 try/catch 与 `Get-TextBlockName` 非抛错读取）；单实例第二实例恢复（`secondNoArgRestoresFirstInstanceSameWindow`）与 `--startup` 恢复（`startupTrayOpenRestoresSameHiddenWindow`）的即时 check 只读 Win32 窗口可见性/`HasExited`/`Find-MainHwndForPid` 或常驻 `Port` 值，无需额外放宽或改动。
- 单实例（`PROXYENV2_VERIFY_TRAY=1` 作用域）、第二无参实例唤起主窗口并 `ExitCode -eq 0` 且 <10s 退出、`--startup` 隐藏到托盘保持隐藏且窗口不可见（含 3.5s 持续采样防延迟误激活）、重复 `--startup` 不隐藏已有窗口并退出 0、无托盘 opt-in 传统隔离多窗口/正常关闭/`--startup` 仍显示窗口、显式退出与隐藏态退出 `ExitCode -eq 0` 并释放窗口与托盘图标等全部原逻辑与断言保留。`Stop-ExactTrackedProcesses` 仅将清理时的类名条件去掉（改为只认 `Test-TrayRegisteredOnHwnd` 的精确托盘属主 HWND）后发 `WM_COMMAND 1003` 退出，其余精确 PID + StartTime 防 PID 复用强杀保护原样保留。

### 3.8 失败诊断增强（纯只读 UIA dump）
- 新增 `Export-UiaFailureDump([int[]]$ProcessIds, [string]$Tag)`：
  - 对每个被跟踪进程 PID，收集其可见 UIA 顶层窗口句柄以及 `EnumWindows` 找到的**含隐藏窗口在内的所有顶层 HWND**；
  - 对每个窗口导出自身及前 **300** 个 UIA 后代元素的 `AutomationId`、`Name`、`ControlType`（`ProgrammaticName`）、`IsOffscreen`（另附 `IsEnabled` 与 `BoundingRectangle` 便于定位），换行符压平，UTF-8 无 BOM 写入 `<OutputDir>\uia-dump-<tag>-<yyyyMMdd-HHmmss-fff>.txt`；
  - 整个函数内部全面 `try/catch` 容错，**绝不点击、Invoke、SetFocus、移动窗口或读取输入值**，不会掩盖原始异常。
- 触发位置：三个脚本主 `try/catch` 失败分支（Isolated 与 ConnectionTest 新增 `catch { ...dump...; throw }`，在 `finally` 杀进程/清理注册表**之前**执行，原裸 `throw` 保留原异常传播与退出码；Tray 在原有 `catch` 记录 `$summary.error`/`errorDiagnostics` 之后追加 dump）。dump 路径写入 `summary["uiaDump"]` 并随 `summary.json` / `conn-test-summary.json` / `tray-summary.json` 落盘，便于 Wave C 一次定位问题。

## 4. 静态自检结果（Wave C 第一轮修复后复核；未运行脚本主体）

### 4.1 PowerShell AST 语法与结构检查
- 解析器版本（`Parser::ParseFile((Resolve-Path $p).Path, [ref]$tokens, [ref]$errors)`）：
  - **PowerShell 7.7.1**（Core，pwsh）：3 个新脚本 `$errors.Count` 全部为 **0**（当前文件行数：Isolated **1436**、ConnectionTest **1404**、Tray **2226**；三个文件均保留 **UTF-8 BOM**）。
  - **Windows PowerShell 5.1.26100.9444**（Desktop，powershell）：3 个新脚本 `ParseFile` 的 `$errors.Count` 同样全部为 **0**。运行主体仍必须用 `pwsh` 7+（见第 1 节原因）。
- 重复函数定义检查：3 个新脚本 `dupFuncs` 均为空；原版全部函数名在新版 `missingFuncs` 均为空（0 丢失）。
- `Ensure-ElementExpanded` 参数预求值专项 AST 审计：全 3 个脚本中 `Ensure-ElementExpanded` 调用点共 2 处（Isolated 1 处、ConnectionTest 1 处），所有参数均为 `$root` 变量与字符串字面量，`CommandAst` 范围文本匹配 `Find-ById` 次数为 **0**；参数签名 AST 核对为 `$root, [string]$containerId, [string]$probeId, [int]$timeoutMs = 8000`。
- `ASSERTION_MAP.md` 二次独立交叉校验：独立脚本内存解析 Markdown 第 2 节表格与原版/新版 AST，逐行核对『原文件 + 原行号』确实对应原 AST 断言节点、『新行号』确实对应同类型（`throw`/`check`）的新 AST 节点，并强制校验原→新节点严格双射（`seenOrig`/`seenNew` 无重复、原节点全集无遗漏）——结果 **180 / 180 全部对应真实节点（139 条文本逐字一致 + 2 条指定 check 键名不变调整）**。
- 内嵌 C# `Add-Type` 代码：提取 4 段 C# 在独立临时 `pwsh` 进程 `Add-Type` **仅编译不调用**（本轮未改 C# 代码块，复验仍全部编译通过）；`KEYBDINPUT`/`INPUT` x64 结构体 `Marshal.SizeOf` 为 **24 / 32** 字节。
- 全程**未启动 ProxyEnv、未执行任何 UIA 操作、未运行 3 个脚本主体、未弹任何窗口**；未修改 `crates/` 或原 `tests/*.ps1`/`tests/*.cs`，未做 git 写操作。

### 4.2 业务断言保留统计（AST 静态双射核对）

统计口径：非重抛 `throw` 语句 + `$summary.checks[...]` 赋值 + `Assert-*`/`Fail` 命令调用（含 `throw` 的 `if` 块按其内部 `throw` 计 1 次）。完整 180 行逐条对照见 **`ASSERTION_MAP.md`**。

| 脚本 | 原 throw 点 | 原 `$summary.checks` 赋值 | 原断言点合计 | 映射覆盖 | 未映射/删除 | check AST 全文逐字一致 | check 键名不变等价调整 | 原 throw 文本逐字一致 | 新 `$summary.checks` 赋值（distinct 键） |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `Verify-UiIsolated.ps1` | 8 | 31 | 39 | 39（100%） | 0 | 30/31 | 1 | 8/8（100%） | 32（32） |
| `Verify-UiConnectionTest.ps1` | 10 | 26 | 36 | 36（100%） | 0 | 26/26 | 0 | 10/10（100%） | 27（26） |
| `Verify-UiTray.ps1` | 21 | 84 | 105 | 105（100%） | 0 | 83/84 | 1 | 21/21（100%） | 84（84） |
| **合计** | **39** | **141** | **180** | **180（100%）** | **0** | **139/141** | **2（见下方口径说明）** | **39/39（100%）** | **143（142）** |

如实区分两种统计口径（避免混淆）：
- **业务条件口径（140 个业务条件不变 + 1 个 C# 公式等价修正，0 删除）**：
  - 140 个原 check 的最终判定条件不变：139 个连同 RHS 文本逐字未变；第 140 个 `trayHiddenToggleSyncedPowerOnAndStatusAfterRestore` 按本轮第 3 项要求改为轮询后赋结果布尔变量 `$trayHiddenSyncedOk`，最终判定表达式仍是原条件 `Power On 且 Status 含"已从托盘启用代理并保存"`。
  - 1 个 `minimumWindowHeight640DipEnforced` **键名不变、仅公式按 C# `Math.Min(workArea.Height, ceil(640*scale))` 工作区钳制等价修正**（修正原脚本漏算工作区上限的错误，且改为精确 ±2px + `>300` 区间，判定比原式更严而非放宽）。
- **AST 赋值节点 `Extent.Text` 逐字比对口径**：141 个原 check 的**键名（LHS）100% 保留**（0 改名、0 删除），其中 **139 个**整条赋值 `Extent.Text` 逐字未变，**2 个**键名不变而 RHS 节点文本按本轮第 2、3 项的明确指令变化（1 个公式修正 + 1 个轮询布尔变量赋值）；原 **39/39（100%）** 个非重抛 `throw` 语句文本逐字保留。全部严格相等/模糊匹配修饰符（`-eq`/`-ceq`/`-match`/`Contains`）保持原样，无任何放宽。
- 其它保留项：原 31 个直接含 `throw` 的 `if` 子句条件 30 个逐字未变（仅 ConnectionTest 原 L281 按 PID 窗口定位改为 `$hwnd -eq [IntPtr]::Zero`）；主 `try` 体原中文字符串/环境变量/URL 字面量无删减；原 `observations` 为纯增量记录（Isolated 新增 `observations` 字典键，Tray 用既有 `observations`）。
- 相比原版仅额外新增 2 处 `realHkcuRunUnchanged` 真实 Run 前后一致性安全检查（Isolated/ConnectionTest 各 1），以及辅助函数内部超时/输入失败守卫 throw、PS 7 环境守卫 throw 与 `catch` 裸 `throw` 重抛（明细见 `ASSERTION_MAP.md` 第 3.1 节）。


## 附：Round 4 密码框键盘投递与滚动辅助说明（业务断言未改动）

- 本机环境发现：第三方桌面监控软件（`argus-admin`，窗口标题“桌面监控”）将系统 `ForegroundLockTimeout` 设为 `0x7FFFFFFF`（极大值），后台测试脚本调用 `SetForegroundWindow` 甚至 `mouse_event` 点击测试窗口均无法切换 `GetForegroundWindow()`，导致物理 `SendInput` 键盘事件始终送往其它前台窗口（同时测试期曾出现的防火墙通知 `PickerHost` 弹窗也已清理；`tester_mock` 非回环监听测试也已改为不发包的非监听 IP 避免再触发防火墙弹窗）。
- 产品侧无头测试（`ui::tests::password_keyboard_input_updates_state_and_controller`）与定向桌面探针均已证实：只要密码 `Input` 获得 GPUI 焦点并收到 `WM_CHAR`，`InputState` → `controller.set_password` → 引擎 URL 百分号编码与落盘链路 100% 正常。
- 因此 `Set-PasswordValue` 在 `ValuePattern` 不可用时，改为：按 `ContentScroll` 实际视口矩形滚动到可视区 → UIA `SetFocus()` 聚焦 GPUI 密码 `Input` → 向目标窗口 HWND 投递 `WM_KEYDOWN`（`VK_END` + `VK_BACK` 清空旧值，无需 Ctrl 全局修饰键状态）→ 按 UTF-16 码元逐个投递 `WM_CHAR`（走 GPUI 原生 `handle_char_msg` → `InputHandler::replace_text_in_range` 真实文本输入链）。`Ensure-ElementInView` 也改为以 `ContentScroll` 矩形判定安全可视区（不再使用窗口底减 24 而停在 Footer 后面）。
- 以上只改辅助实现，3 脚本全部 141 条 check 赋值 AST 文本与 39 个业务 `throw` 文本保持逐字不变（`ASSERTION_MAP.md` 180 行映射行号已重新用 AST 精确核验）。