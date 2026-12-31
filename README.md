# Windows Proxy Env

一个 Windows 便携代理环境变量开关工具。通过修改当前用户环境变量（`HKCU\Environment` 下的 `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` / `NO_PROXY`）一键启用 / 停用代理，让**新开的终端、程序立即生效**，无需管理员权限。

- **当前版本（2.0）**：原生 **Rust + GPUI Kit**（GPUI 0.3 / gpui-component 1.2，GPU 原生渲染）单文件桌面应用，应用版本 `2.0.0`（Cargo workspace `version = "2.0.0"`，EXE 内嵌 `FILEVERSION 2.0.0`）。本版本直接替换原 WinUI 3 的 v2.0 实现。
- **公开标签（Tag）**：精确 **`v2.0`**（不是 `v2.0.0`）
- **产物**：**单个裸可执行文件 `ProxyEnv.exe`** + 同目录校验文件 `ProxyEnv.exe.sha256`（不打 ZIP、不带 DLL、不需要外置 `Assets\` 图标目录；EXE 图标、彩色/灰色托盘图标与 `asInvoker` manifest 全部内嵌）。
- **核心原则**：**正常与登录自启（`--startup`）均启动只读**；「点击应用才写环境」指**主窗口表单草稿**（托盘「启用/停用」与手动「立即恢复」也是显式写操作）；独立数据目录 `%LOCALAPPDATA%\ProxyEnv2`，与原 WinUI v2.0 的 `config.json` / `state.json` / DPAPI 凭据完全兼容，**不迁移旧版 1.x 配置**。
- **源码目录说明**：`crates/` 为当前正式 Rust 应用源码；`src/`（旧 WinUI C# 源码）与 `src-tauri/`（1.x Tauri）保留在仓库中仅作为只读参考与跨语言兼容测试基准（`tests/engine_csharp_compat` 等测试会引用 `src/ProxyEnv.App/Core/*.cs` 做 C#↔Rust 对拍，因此请勿删除 `src/`）；历史标签 `v1.0.0`–`v2.0` 的 git 历史完整保留。

## 系统要求

- Windows 10/11 **x64**（本次实测验收在 Windows 11 x64 本机完成，未在独立 Windows 10 实机上现场跑过）。
- **零运行时依赖**：原生 MSVC 编译的单个 `ProxyEnv.exe`，无需安装 .NET、Windows App SDK 或 WebView2；不会向运行目录释放运行时文件。
- **免管理员**：manifest 为 `asInvoker`（GPUI 自带 manifest，含 `PerMonitorV2` DPI 感知）；只写当前用户的 `HKCU\Environment` 和（显式开启时）当前用户的 `Run\ProxyEnv2` 自启项，不改系统代理（WinINET / Internet Settings）。

### 本地实测参考指标（Windows x64 单文件 `dist\ProxyEnv.exe`）

- **文件体积与完整性**：`12.11 MB`（`12,701,696` 字节，约 `12.11 MiB`；`opt-level="s"` / `lto=fat` / `codegen-units=1` / `panic=abort` / `strip=true`），裸单文件、SHA-256 单独 `.sha256` 文件；内嵌 `FileVersion=2.0.0` / `ProductVersion=2.0.0`。未使用 UPX 或自解压套壳；10 MB 以内是优化目标，实测为 `12.11 MB` 如实记录。
- **冷启动与常驻内存（本机 150% DPI 隔离模式实测）**：从进程启动到窗口句柄出现为 `483 / 480 / 306 ms`；窗口显示驻留时工作集内存约 `94.6 MB`（私有内存约 `81.5 MB`），`--startup` 隐藏到托盘驻留时工作集约 `85.4 MB`（私有内存约 `74.5 MB`，隐藏态 `MainWindowHandle=0`）。
- **单文件与启动只读验证**：把 `ProxyEnv.exe` 单独放进全新空目录运行 3 次，目录中始终只有这 1 个 EXE（不释放 DLL 或 Assets），启动只读不创建数据目录、不写环境变量；关窗或托盘退出均为退出码 `0`。
- **全量验收结果（针对交付的同一个 `dist\ProxyEnv.exe`，SHA-256 `A519F18813365A4B011FFD5CC20222F475E839E53C2AB8BBC2A992F85019117E`）**：`proxyenv-core`（92+ 引擎/平台/连接测试含跨语言对拍与 C# 互操作）与 `proxyenv-app`（71 项无头测试）全部通过；独立 `Sol(high)` 验收会话在该交付文件上串行执行 3 个桌面 UIA 脚本全部退出码 `0`、业务断言合计 **145/145** 通过（Isolated 35、ConnectionTest 26、Tray 84，截图与 summary 证据在本地 `dist/rust-proof/final-s/`），每轮真实 `HKCU\Environment` 与 `Run` 前后哈希完全一致；另用 C# 原版引擎生成的真实 DPAPI `config.json`/`state.json` 实测由该 `ProxyEnv.exe` 读取并在停用后精确恢复原快照（含 `REG_EXPAND_SZ` 未展开原文、缺失值删除、空字符串恢复）。

## 下载、SHA256 校验与运行

1. 打开 [Windows Proxy Env v2.0（标签 `v2.0`）Release 页面](https://github.com/wiggins-kong/windows-proxy-env/releases/tag/v2.0)，下载两个附件：
   - `ProxyEnv.exe`
   - `ProxyEnv.exe.sha256`
2. 校验 SHA256：
   ```powershell
   Get-FileHash .\ProxyEnv.exe -Algorithm SHA256
   Get-Content .\ProxyEnv.exe.sha256
   ```
   或在同一目录用 Git 自带 GNU 工具校验（`.sha256` 为标准 `<HASH>  ProxyEnv.exe` + LF）：
   ```bash
   sha256sum -c ProxyEnv.exe.sha256
   ```
3. 把 `ProxyEnv.exe` 放到一个**固定的短路径目录**（建议如 `D:\Tools\ProxyEnv\ProxyEnv.exe`）后双击运行。
   - 单文件即可独立运行，可以直接复制移动；但如果要开启开机自启，请先放到最终位置（自启记录完整 exe 路径）。
   - 未做代码签名，首次运行 SmartScreen 提示时确认哈希无误后选择「仍要运行」。
   - 程序不写开始菜单/桌面快捷方式；配置保存在 `%LOCALAPPDATA%\ProxyEnv2\`。删除或替换文件前先关闭「开机自启」，并在托盘菜单点「退出」结束进程。

## 功能特性与安全语义

- **双通道代理**：HTTP(S) 与 SOCKS 独立开关、可同时启用。HTTP(S) 写 `HTTP_PROXY` / `HTTPS_PROXY`；SOCKS 写 `ALL_PROXY`（`socks5://` 本地解析或 `socks5h://` 代理解析）；`NO_PROXY` 两通道共用。
- **SOCKS 复用 HTTP(S)**：HTTP(S) 开启时 SOCKS 默认复用其地址与认证；HTTP(S) 关闭后自动展开为独立地址与端口。
- **草稿与实时预览分离**：总开关、通道、地址端口、协议、复用、`NO_PROXY`、认证、外观全部先改**草稿**；右侧显示草稿将写入（已脱敏）与「Windows 当前变量（只读）」现值、类型（`REG_SZ` / `REG_EXPAND_SZ` / 非字符串类型）、本应用接管 / 外部变更标记。
- **主窗口点击「应用」才写环境，启动只读**：
  - 表单改动只有点击「应用更改 / 应用启用 / 应用停用 / 保存停用配置 / 重试应用」才保存 `config.json`、差异写入或恢复环境，并在有实际环境写入成功时最多广播一次 `WM_SETTINGCHANGE`；「放弃更改」只恢复磁盘已保存配置、不写环境。
  - **托盘「启用/停用」与手动「立即恢复」也是显式写操作**；正常启动、二次唤起、`--startup` 自启均只读——不自动应用、不自动恢复，不写环境或配置文件、不改自启。
  - 关窗 X 隐藏到托盘（托盘可用时）、开关设置、只读「刷新」、测试连接都不写环境。
- **安全快照、差异写入与可恢复事务**：
  - 首次接管前快照 4 个变量的原状态与原始未展开值/类型到 `state.json`（DPAPI 加密）；只写值或类型有差异的项。
  - 主动停用只恢复仍由本应用控制的变量，被外部改过或换成非字符串类型的变量保留现状并解除接管；通道配置保留，`Enabled=false` 落盘。
  - 写前持久 `pending` 日志（`planned` / `attemptedItems`）、逐项写前复核、同步异常只回滚本进程实写项；崩溃或回滚失败后由用户手动点「立即恢复」（绝不启动时偷偷改写环境）。
  - `config.json` / `state.json` 损坏时醒目提示并锁定环境写入；确认后先原子改名备份为 `.corrupt-时间.bak` 再写（备份碰撞防误删保护、事务中断可恢复）。
- **外部冲突与并发保护**：被接管变量被外部修改时默认拒绝静默覆盖（0 写入），弹「保留外部值 / 覆盖外部修改 / 取消」确认框，并用 `ConflictToken` 绑定精确冲突值防确认期间二次变化（再变则重新弹窗并提示「已变化」）；跨实例写入使用 Win32 命名 `Mutex`（与 .NET `ToUpperInvariant` 哈希逐字节一致）+ `state.json` `revision` 乐观版本控制。首次启用/更新遇到非字符串类型（如 `REG_DWORD`）整批拒绝不动环境。
- **凭据与隐私保护**：认证用户名/密码按 RFC 3986 UTF-8 百分号编码拼入 URL；凭据与快照值均以当前用户 DPAPI（`CRYPTPROTECT_UI_FORBIDDEN`）加密为 Base64 落盘，代码不写日志文件，界面预览、`Display`/`Debug` 与错误提示全部脱敏。
- **真实「测试连接」（仅显式点击触发）**：
  - 只测点击时草稿中已启用的通道，HTTP(S) 与 SOCKS 分行显示延迟或脱敏失败类别（连接失败 / 认证失败 / 超时 / TLS 异常 / 协议异常 / 目标异常）。
  - 生产固定目标 `https://www.gstatic.com/generate_204`（预期 HTTP 204），总超时 8 秒；运行中按钮变「取消测试」，再次点击、编辑草稿、放弃更改、点应用、关窗隐藏都会取消。
  - 不跟随重定向、不走 `NO_PROXY`、不回退直连、使用 Windows 系统根证书严格校验 TLS 链与主机名 SAN；SOCKS 为最小 SOCKS5 CONNECT（严格认证方法字节协商与 RFC 1929 版本校验，`Auth=true` 绝不静默退化为免认证）。测试不写环境、不保存配置、不发广播。
- **系统托盘常驻（生产模式默认开启）**：
  - 彩色/灰色双通道托盘图标与 tooltip（`ProxyEnv · 代理已启用` / `ProxyEnv · 代理已停用`）按**已保存配置**的启用状态切换（未保存过配置显示停用态，不拿默认草稿冒充）；图标全部从 EXE 内嵌资源（ID 2 / 3）加载；Explorer 重启后自动补回。
  - **左键单击托盘图标**或右键「打开设置」：恢复并聚焦主窗口（同一窗口句柄，不自动打开偏好面板）。
  - **右键菜单固定 3 项**（原生 Win32 菜单）：「打开设置」、「启用代理 / 停用代理」、「退出」。托盘启停先 `ReloadSaved` 再严格核对 `draft == fresh.saved` 与状态门禁，菜单置灰（`MF_GRAYED`）只是第一层、内部还有第二层 fresh 门禁，拒绝时恢复窗口提示且**零环境写入、不重置草稿**。「退出」释放托盘图标并退出进程，不清环境变量、不改自启。
  - **关窗到托盘**：托盘可用时点窗口 X 拦截关闭（`WM_CLOSE` 子类拦截并 `SW_HIDE`），保留未保存草稿、取消测试并关闭弹窗后隐藏窗口；托盘不可用或非托盘隔离模式则正常退出（退出码 0）。
- **开机自启（默认关闭，显式开启才写注册表）**：
  - 入口：窗口右上角「设置」→「开机自启」开关（`AutomationId=AutoStart`）。
  - 生产写入：`HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 下值名 **`ProxyEnv2`**（`REG_SZ`），数据为 `"<当前 exe 完整路径>" --startup`。**绝不读写或删除旧版 1.x 的 `Run\ProxyEnv`**。
  - **登录自启行为**：登录带 `--startup` 启动，托盘可用时窗口不显示、直接静默驻留托盘且**启动只读**；托盘注册失败或隐藏中丢失托盘时自动回退显示主窗口（绝不让窗口隐藏后找不回来）。
  - **260 字符上限**：按 UTF-16 码元数检查 `"<exe>" --startup` 总长，> 260 拒绝写入、显示中文错误并回滚开关；关闭自启不受 260 限制且只删 `ProxyEnv2` 值（保留 Run 子键与其他值）。移动 exe 后旧路径仍读出 `true`，请在新位置先关再开刷新路径。
- **单实例保护**：生产（及 `PROXYENV2_VERIFY_TRAY=1` 的托盘隔离验证模式）使用当前会话命名 `AutoReset` 事件：手动重复双击通知已有窗口恢复显示后自身以退出码 0 退出（在创建窗口前判定，零闪窗）；重复 `--startup`/`--silent` 直接静默退出且不改变已有窗口显隐。
- **外观与响应式布局**：跟随系统 / 浅色 / 深色（草稿项，预览立即生效、点「应用」保存）；中文卡片界面；默认 960×660 DIP、最小 380×640 DIP（最小高度受屏幕工作区高度约束），宽 `< 760` DIP 单栏、宽 `< 680` DIP 底部操作区上下堆叠。

## 数据存放与旧版关系

| 数据 | 2.0（Rust 与旧 WinUI 共用格式） | 旧版 1.x（2.0 的行为） |
| --- | --- | --- |
| 应用配置 | `%LOCALAPPDATA%\ProxyEnv2\config.json`（凭据 DPAPI） | `%APPDATA%\ProxyEnv\config.json`（**不读取、不迁移、不覆盖**） |
| 原值快照 / 恢复日志 | `%LOCALAPPDATA%\ProxyEnv2\state.json`（DPAPI） | 无 |
| 代理环境变量 | `HKCU\Environment` 下 4 个变量 | 同一组 4 个变量（不要同时运行两版） |
| 开机自启动项 | `...\CurrentVersion\Run\ProxyEnv2` | `...\CurrentVersion\Run\ProxyEnv`（**完全不触碰**） |

- 认证 URL 一旦写入环境变量，同用户下的其他进程仍可读取明文；DPAPI 只保护磁盘上的配置文件，不能防御同用户恶意进程。已打开的终端不会自动刷新环境变量，请新开终端验证。

## 本地开发、构建与打包（Rust + GPUI Kit）

### 环境要求（仅构建时需要，运行 EXE 不需要）

- Windows 10/11 x64，**Rust stable MSVC**（`stable-x86_64-pc-windows-msvc`，本机用 `1.100.0` 验证）+ **VS 2022 C++ 构建工具**（MSVC `cl.exe`/`link.exe`）+ Windows 10/11 SDK（`rc.exe`）+ **CMake 3.31+**（GPUI 部分原生依赖构建用；如装在用户目录便携版 `%LOCALAPPDATA%\Programs\CMake\bin` 也可用）。
- 跨语言对拍测试（`cargo test` 中的 C#↔Rust 互操作与回环夹具）额外需要 **.NET 10 SDK**（`dotnet run --file`）；仅编译 `ProxyEnv.exe` 不需要 .NET。

### 开发构建与测试

```powershell
# 非交互 PowerShell 下确保 cargo/cmake 在 PATH
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:LOCALAPPDATA\Programs\CMake\bin;$env:PATH"

cargo check -p proxyenv-app --all-targets
cargo build -p proxyenv-app --bin ProxyEnv          # target\debug\ProxyEnv.exe
cargo test -p proxyenv-core                         # 平台/引擎/连接测试 + C# 跨语言互操作（需 dotnet）
cargo test -p proxyenv-app                          # 原生钩子/托盘/单实例/控制器/无头 UI 测试
```

### 单文件 Release 打包（`scripts/package-rust.ps1`）

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\package-rust.ps1
# 或跳过重复构建、输出到指定目录：
pwsh -NoProfile -File .\scripts\package-rust.ps1 -SkipBuild -OutputDir "$env:TEMP\proxyenv-pack"
```

脚本输出 `$OutputDir\ProxyEnv.exe`（默认 `dist\ProxyEnv.exe`）与 `ProxyEnv.exe.sha256`（标准 `<HASH>  ProxyEnv.exe` + LF），检查内嵌文件版本与 `Cargo.toml` 一致。只编译和写文件，**绝不启动应用或修改注册表/环境变量**。

Release 构建配置（根 `Cargo.toml`）：`lto = "fat"`、`codegen-units = 1`、`opt-level = "s"`、`panic = "abort"`、`strip = true`；资源通过 `embed-resource` 编译 `crates/proxyenv-app/resources/proxyenv.rc`（图标 ID 1/2/3 + VERSIONINFO），manifest 由 GPUI 自带（`asInvoker` / `PerMonitorV2`）提供。

### 桌面 UIA 端到端验证脚本（`tests/gpui/`）

`tests/gpui/` 下是针对 GPUI AccessKit 适配后的 3 个验证脚本（业务断言与原 WinUI 脚本 1:1 对应，见 `tests/gpui/ASSERTION_MAP.md`）：

- `Verify-UiIsolated.ps1`（草稿/应用/冲突/并发/损坏备份/锁死参数隔离 UI 测试）
- `Verify-UiConnectionTest.ps1`（本机回环代理夹具驱动双通道测试连接 UI 测试）
- `Verify-UiTray.ps1`（托盘图标/菜单/关窗隐藏/自启 Run 隔离/`--startup`/单实例测试）

运行要求：**必须使用 PowerShell 7+（`pwsh`）**（脚本用到 `SHA256::HashData` / `Convert::ToHexString`），在交互式桌面会话中**串行一次运行一个**，通过 `-ExePath` 指定待测 EXE（默认 `target\release\ProxyEnv.exe`），`-OutputDir` 指定截图与 summary.json 输出目录。脚本使用 `PROXYENV2_DATA_DIR` / `PROXYENV2_ENV_KEY`（隔离路径位于 `%TEMP%\ProxyEnv2.IsolatedTests\` 与 `HKCU\Software\ProxyEnv2.IsolatedTests\`）与 `PROXYENV2_LOOPBACK_TEST_FILE` 隔离运行，并在前后比对真实 `HKCU\Environment` 与 Run 键哈希确保不变。

## 工程结构

| 路径 | 职责 |
| --- | --- |
| `Cargo.toml` | workspace（`proxyenv-core`、`proxyenv-app`）、版本 `2.0.0`、release LTO/strip 配置 |
| `crates/proxyenv-core/src/config.rs` / `platform.rs` / `startup.rs` | 配置模型与校验、DPAPI、注册表读写与大小写名保留、原子文件与链接防护、隔离参数解析、Run 自启 |
| `crates/proxyenv-core/src/engine.rs`（`engine/json.rs`） | 快照/接管状态机、冲突 token、事务日志与恢复、命名 Mutex 与 revision 并发控制、字节级兼容 JSON |
| `crates/proxyenv-core/src/tester.rs`（`tester/`） | HTTP CONNECT 与 SOCKS5 严格协商 + rustls 系统根 TLS 测试与超时取消 |
| `crates/proxyenv-app/src/controller.rs` | UI 无关控制器（移植 `MainWindow.xaml.cs` 全部状态与流程） |
| `crates/proxyenv-app/src/ui.rs` | GPUI Kit 中文卡片界面、对话框、主题、68 个 AutomationId、启动/单实例/托盘事件循环串联 |
| `crates/proxyenv-app/src/native.rs` / `tray.rs` / `single_instance.rs` | Win32 窗口子类（`WM_CLOSE`/`WM_GETMINMAXINFO`）、`Shell_NotifyIcon` 托盘菜单、命名事件单实例 |
| `tests/gpui/` | GPUI AccessKit 适配后的 3 个 `pwsh` UIA 验收脚本与断言映射表 |

## 历史 1.x（Tauri）与旧 WinUI 代码

- 旧版 1.x 为 Tauri 2 + WebView 单文件，配置在 `%APPDATA%\ProxyEnv`，自启值名 `Run\ProxyEnv`；源码保留在 `src-tauri/`、`ui/`，Actions 发布工作流（`.github/workflows/release.yml`）仍只响应 `v1.*` 历史标签（checkout 对应旧标签构建，不受当前 workspace 影响）。
- 原 WinUI 2.0 源码保留在 `src/ProxyEnv.App/` 作为只读参考与跨语言对拍基准（打包脚本 `scripts/package-winui.ps1` 属于旧分发方式，已不再用于当前发布）。

## 许可证

MIT（项目仓库见 GitHub）
