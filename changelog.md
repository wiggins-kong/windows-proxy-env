# 更新日志

## [2.0.0] - 2026-12-31（Rust + GPUI Kit 单文件重写替换版）

> 公开标签保持 **`v2.0`**，应用与文件版本保持 **`2.0.0`**。本版直接替换并替代此前 WinUI 3 的 v2.0 发行：应用整体以 **Rust + GPUI Kit** 重写为 **Windows x64 单文件裸可执行程序 `ProxyEnv.exe`**（内嵌图标资源与 `asInvoker` / `PerMonitorV2` manifest，不依赖 .NET / Windows App SDK / WebView2，不再分发 ZIP 或 `Assets\` 目录），仅附带标准 `ProxyEnv.exe.sha256` 校验文件。配置目录 `%LOCALAPPDATA%\ProxyEnv2`、`config.json` / `state.json` JSON 与 DPAPI 格式、命名互斥体/单实例哈希规则及 `Run\ProxyEnv2` 自启项与 v2.0 完全兼容（直接沿用现有配置）；全部保留 2.0 草稿/应用、快照恢复、冲突与并发保护、连接测试、托盘、单实例与自启语义，并加固了配置备份碰撞恢复与 `i64::MAX` 修订号溢出边界安全。原 WinUI 3 版本的 2.0.0 历史记录归档在下方小节中作为存档。以下 1.x 记录保持原样。

### 替换版实现与验证摘要（Rust + GPUI Kit）

- 新增 Cargo workspace：`crates/proxyenv-core`（配置、DPAPI/注册表/文件安全/自启、引擎、连接测试）与 `crates/proxyenv-app`（控制器、GPUI Kit 界面、Win32 窗口子类/托盘/单实例原生层），打包脚本 `scripts/package-rust.ps1`（产 `dist\ProxyEnv.exe` + `dist\ProxyEnv.exe.sha256`）。
- 保留 `src/`（旧 WinUI C# 源码）作为只读参考与跨语言对拍基准；`tests/gpui/` 为 GPUI AccessKit 适配后的桌面 UIA 验收脚本（`pwsh` 7+，业务断言逐条映射见 `tests/gpui/ASSERTION_MAP.md`）。
- 本地验收通过：`proxyenv-core` 全套测试（含 C#↔Rust 跨语言 DPAPI/注册表/JSON/命名互斥体互操作与回环连接测试）与 `proxyenv-app` 全套无头测试全部通过；3 个桌面 UIA 脚本共 145/145 业务断言通过；单文件干净目录运行与 C# 原版 v2.0 配置读取/停用恢复快照实测通过。

### 原 WinUI 3 版 2.0.0 记录（已被上方 Rust 重写版替换，仅作历史存档）

> 原标签 `v2.0` 首发版为 WinUI 3（C# / .NET 10 / Windows App SDK 2.7.2），原分发形态为自包含便携 ZIP。

### 新增

- 技术栈重写为原生 WinUI 3（C# / .NET 10 `net10.0-windows10.0.26100.0` / Windows App SDK 2.7.2，`WindowsPackageType=None` 未打包、`SelfContained=true`、`WindowsAppSDKSelfContained=true`），清单 `asInvoker` 免管理员；分发 `ProxyEnv-2.0.0-win-x64.zip`（顶层目录 `ProxyEnv\`，入口 `ProxyEnv.App.exe`）及 SHA256 校验文件，不再依赖 WebView2 运行时或单文件打包。
- **主窗口草稿点击「应用」才写环境，正常与登录启动只读**：「点击应用才写环境」修饰**主窗口表单草稿**——总开关与全部表单字段只改草稿，点「应用」才保存配置并差异写入 `HKCU\Environment`（最多广播一次 `WM_SETTINGCHANGE`），「放弃更改」只恢复磁盘已保存配置、不写环境。显式写操作还包括托盘「启用/停用」（按已保存配置翻转启停走引擎 `Apply`）和手动「立即恢复」；正常双击启动与自启 `--startup` 启动均只读（不自动应用、不自动恢复、不写环境/`config.json`/`state.json`/Run）。右侧「Windows 当前变量（只读）」脱敏实时展示系统现值与类型。
- **安全快照、恢复与失败保护**：首次接管前按原值与类型（含缺失、空串、`REG_SZ`/`REG_EXPAND_SZ` 原始未展开字符串）快照；主动停用只恢复仍由本应用控制的变量并保留外部改动；写前原子持久化 `pending`（区分 `planned` 与实际登记的 `attemptedItems`）、逐项写前复核防同步竞态、异常只回滚实写项、回滚未完成时由用户手动「立即恢复」（绝不启动自动恢复）；`config.json`/`state.json` 损坏不自动覆盖，确认后先改名备份为 `.corrupt-时间.bak` 再写且失败回滚。
- **外部冲突与并发保护**：接管变量被外部改动时默认拒绝静默覆盖（0 写入），弹窗提供「保留外部值 / 覆盖外部修改 / 取消」，冲突确认绑定内存 `ConflictToken`（集合或数值变化即拒绝）；非字符串类型在启用/更新时整批拒绝，主动停用将其视为外部变更保留并解除接管；命名内核 `Mutex` + `state.json` `revision` 乐观并发控制（`expectedRevision` 只随显式动作更新）。
- **凭据保护与脱敏**：用户名/密码经 UTF-8 RFC 3986 百分号编码；`config.json` 凭据与 `state.json` 快照/已写值均以当前用户 DPAPI（`CRYPTPROTECT_UI_FORBIDDEN`）加密为 Base64 落盘，无 UI 密码弹窗、不写日志文件；预览、现值、原始恢复说明、错误文本与 `ToString()` 全部脱敏。
- **真实「测试连接」（替换 Phase 1.5 模拟计时器）**：仅显式点击时读取当前草稿测试已启用通道，不读已保存配置或系统现值、不写环境/配置、不广播、不回退直连；生产固定目标 `https://www.gstatic.com/generate_204`（预期 HTTP 204）、8 秒超时、可取消（按钮再次点击、编辑草稿、放弃更改、应用、新测试、关窗均取消并代次防回写）；HTTP(S) 用 `SocketsHttpHandler`+`WebProxy`，SOCKS 用内置最小 SOCKS5 CONNECT 客户端（`socks5` 本地解析、`socks5h` 代理解析，严格校验认证方法字节与 RFC 1929 版本字节）；禁止重定向跟随、不走 `NO_PROXY`、不跳过平台 TLS 证书校验；SOCKS 隧道内 HTTP 响应做状态行/结束空行语法校验；区分连接/认证/超时/TLS/协议/目标六类失败。
- **双通道图标**：换用统一的双通道折线图标（两条折线分别代表 HTTP(S) 与 SOCKS，180° 排布、透明底无圆角底板与中心圆点，≤24px 加宽间隙保持小尺寸分离），覆盖 **EXE 内嵌图标**（`Assets\ProxyEnv.ico`，经 `ApplicationIcon` 嵌入）与**标题栏图标**（`Assets\ProxyEnv.png`），以及**彩色/灰色托盘图标**（`Assets\ProxyEnv.TrayOn.ico` 启用青蓝彩色、`Assets\ProxyEnv.TrayOff.ico` 停用两档灰）。
- **系统托盘（生产默认开启）**：彩色（启用）/ 灰度（停用）双通道托盘图标按已保存配置 `Enabled` 切换，tooltip 显示状态（未保存配置时显示停用态），Explorer 重启自动恢复；左键恢复并聚焦主窗口；右键菜单固定「打开设置」「启用代理 / 停用代理」「退出」三项；窗口 X 关闭在托盘可用时隐藏到托盘并保留草稿、取消测试、关闭弹窗，托盘不可用时正常关闭退出；菜单「退出」释放托盘并退出进程，不改环境也不改自启注册表。
- **托盘启停安全边界**：托盘「启用代理 / 停用代理」用最新已保存配置翻转 `Enabled` 走同一引擎 `Apply`；草稿 dirty、忙碌、对话框打开、状态损坏/待恢复或隔离参数错误时 `canToggle=false` 置灰并拒绝写入；从未保存配置时不写环境，打开主窗口引导先应用；冲突/并发走主窗口现有确认对话框。
- **开机自启（默认关闭，显式开关控制）**：设置对话框外观下方新增「开机自启」`ToggleSwitch`（`AutomationId=AutoStart`）；生产写入 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 下 `REG_SZ` 值 `ProxyEnv2`（新值名，不碰旧版 `ProxyEnv`），命令固定为 `"<Environment.ProcessPath>" --startup`；开关状态只读 `ReadEnabled()`，仅用户显式切换才 `SetEnabled(true/false)`；开启校验整行总长不超过 Windows 260 字符上限，超限不写入、显示脱敏中文错误并回滚开关（关闭不受长度限制且只删 `ProxyEnv2` 值、保留 Run 子键与其他值）。
- **`--startup` 静默驻留托盘与启动只读**：带 `--startup`（兼容别名 `--silent`）启动时若托盘可用则隐藏主窗口驻留托盘（不显示窗口），托盘注册失败或隐藏中丢失托盘时自动回退显示主窗口；`--startup` 启动同样不 Apply、不写环境/`config.json`/`state.json`/Run，不自动应用或修改代理；自启无单独「静默启动」复选框。
- **托盘模式单实例保护**：生产（及托盘隔离验证模式）用当前会话命名 `AutoReset` 事件做单实例守卫：已有实例时再次手动启动通知主实例恢复显示并退出新进程；已有实例时重复 `--startup` 直接静默退出；内核事件创建失败不阻塞开窗口。
- **隔离验证开关扩展**：严格成对隔离（`PROXYENV2_DATA_DIR` + `PROXYENV2_ENV_KEY`）下自启自动隔离到 `Software\ProxyEnv2.IsolatedTests\<实例id>\Run`（同值名 `ProxyEnv2`），绝不写真实 Run；无效隔离参数 fail-closed 锁定所有写入并禁用自启开关；隔离模式默认不启用托盘（保留旧隔离多窗口/关窗即退语义），显式设 `PROXYENV2_VERIFY_TRAY=1` 才启用托盘及对应单实例、关窗到托盘、`--startup` 隐藏行为。
- 新增隔离测试与验收资产：`tests/ProxyEnv.Startup.Check.cs`（自启注册层隔离测试，前后快照校验真实 Run 不变）、`tests/TrayIcon.Check.cs`（托盘 Win32 底层测试）、`tests/Verify-UiTray.ps1`（`pwsh` 交互桌面下的托盘/自启/`--startup`/退出隔离端到端验证，真实 `HKCU\Environment` 与真实 Run 前后哈希比对不变），以及托盘/应用图标资产 `src/ProxyEnv.App/Assets/`（`ProxyEnv.ico`、`ProxyEnv.png`、`ProxyEnv.TrayOn.ico`、`ProxyEnv.TrayOff.ico`）和生成脚本 `scripts/make_winui_icons.py`。
- 新增发布打包脚本 `scripts/package-winui.ps1`：从 csproj 读取 `<Version>`，在每次新建的 GUID `staging-*` 目录中用 `--artifacts-path` + `dotnet build -c Release` 独立构建（不占 `src/ProxyEnv.App/bin|obj` 或 `dist/winui2`），硬校验关键运行文件与 4 个 `Assets\` 图标资源齐全，排除 `.pdb` 后以 Ordinal 排序、固定时间戳生成顶层 `ProxyEnv\` 的可重现 ZIP 与 `.sha256`（ASCII、无 BOM、LF），已存在目标文件拒绝覆盖，成功或失败都清理自己的 staging 目录。

### 变更

- **数据目录迁移路径改为独立目录，且明确不迁移旧版**：默认数据目录改为 `%LOCALAPPDATA%\ProxyEnv2\`（`config.json` + `state.json`），**不读取、不迁移、不覆盖**旧版 `%APPDATA%\ProxyEnv\config.json` 与旧配置；首次启动使用 `ProxyConfig.Initial` 默认草稿（默认草稿总开关为开但**不自动写入系统**），不从 `HKCU\Environment` 现值回填表单。
- 外观仅保留跟随系统 / 浅色 / 深色（草稿项随应用保存）；窗口默认约 960×660 DIP，最小高度 640 DIP（最小宽度 380 DIP），宽度 < 760 DIP 自动切换为单栏响应式布局（不再强制所有宽度两栏并排）。
- 1.x 的「配置已更改」横幅升级为完整草稿/应用/放弃模型与动作化状态提示；主按钮统一为「应用更改」（按状态执行启用/更新/停用/保存停用配置）与「放弃更改」。

### 发布与 CI

- 平台设定与实测范围：csproj `TargetPlatformMinVersion = 10.0.19041.0`（Windows 10 build 19041）仅为声明的最低目标设定；本次 2.0.0 发布验收只在 **Windows 11 x64** 上完成，Windows 10（含 build 19041）未做现场实测。
- **确定单一发布渠道为「本地验收放行后手工发布」**：本地用 `scripts/package-winui.ps1` 打包并完成本地人工/隔离验收后，由维护者按序执行 `git tag -a v2.0` → `git push --atomic origin HEAD:refs/heads/main refs/tags/v2.0` → `gh release create v2.0 <ZIP> <SHA256文件> --repo wiggins-kong/windows-proxy-env --verify-tag --latest --title "Windows Proxy Env v2.0" --notes-file release-notes/v2.0.md`（不带 `--clobber`，发布前确认 `v2.0` Release 尚不存在）。
- `.github/workflows/release.yml` 标签推送触发器收窄为 **`v1.*`**，`workflow_dispatch` 增加必填 `tag` 输入并通过 job 条件与正则 `^v1\.[0-9]+\.[0-9]+$` 限定为历史 1.x 标签：推送 `v2.0` 不再启动旧 Tauri 构建或 Release 创建，杜绝 `v2.0` 错挂 Tauri 产物或双渠道重复 Release；历史 1.x 标签的 Tauri 构建与 `softprops/action-gh-release@v2` 发布方式保持不变。
- 新增独立 Release 说明文件 `release-notes/v2.0.md`（v2.0 Release 正文不再使用包含全部历史版本的整份 `changelog.md`）。

## [1.1.0] - 2026-09-12

### 新增

- HTTP(S) 与 SOCKS 双通道：两个通道可独立启用，也可同时启用。
- 左右分栏界面：左侧通道配置，右侧「将写入的变量 / 应用配置 / 当前用户环境变量」。
- SOCKS 复用 HTTP(S) 的地址与认证；HTTP(S) 关闭后自动展开为独立地址。
- 连通性测试分通道显示结果；托盘「测试连通性」一次覆盖所有已启用通道。
- 静默启动：随 Windows 启动后隐藏主窗口，仅驻留系统托盘。
- 两个通道都关掉后点「应用更改」等同停用代理，并把「通道已关闭」写回配置，重启后界面与实际一致。

### 改进

- 更换应用与托盘图标：概念 C「轨道路由」——靛蓝对角渐变底 + 双交叉轨道 + 中央玻璃核心，标题栏、任务栏、托盘与 Windows/Android/iOS 图标统一由同一几何生成。
- 标题栏改用独立 SVG logo（`ui/assets/proxyenv-logo.svg`，与图标脚本几何一致）。
- 托盘 tooltip 分列 HTTP(S) 与 SOCKS 两个通道的地址。

### 变更

- 配置模型改为双通道，旧版单通道 `config.json` 首次读取时自动迁移。
- SOCKS 类型收敛为 SOCKS5 / SOCKS5h，移除 SOCKS4 / SOCKS4a。
- 主题固定跟随系统，移除手动三态切换。
- 设置中移除字体选择，界面字体固定为微软雅黑，仅保留字号调节。
- 「应用配置」三个按钮统一 40px 高（收敛掉原先 38/40/42 三条互相打架的规则），按钮行宽度固定，不再随状态文案变化。
- 「测试通道」按钮图标改为闪电。
- 托盘图标去掉绿点/灰点角标，改为彩色（启用）/ 灰度（停用）区分。
- 窗口默认尺寸调整为 1040×780，最小 1000×640，并去掉窄屏单栏折叠，始终保留左右两栏。
- 图标（卡片标题、说明、设置按钮）改为 `currentColor` 描边渲染，修复深色模式下显示为黑色不可见的问题。
- 说明行图标与首行文字光学对齐。

### 修复

- 写入前先清理旧代理变量，避免切换通道后残留上一套配置。
- 修复「应用配置」按钮宽窄随状态文案跳变（`.action-copy` 隐式网格列按 max-content 撑开）。
- 修复演示页 `demo/two-column.html` 里 `state.testPanel` 拼写错误导致通道开关点击后无响应。
- 修复任务栏图标模糊：Tauri 把 `.ico` 的 `entries()[0]` 当作窗口图标（任务栏/悬停预览/Alt-Tab 都用它），而 PIL 保存 ICO 时按尺寸升序排列、第一项必然是 16px；改为手动按序写 ICO（第一项放 128px 简化版），窗口图标从 16px 变为 128px。16–48px 各层与托盘同时改用简化画法（加粗交叉轨道 + 实心核心），大尺寸仍用细节版。

## [1.0.1] - 2026-09-10

### 新增

- 启用代理后修改配置时显示“配置已更改”横幅，可一键应用当前表单值。
- 托盘图标随代理状态切换，启用为彩色绿点，停用为灰度灰点。
- 托盘 tooltip 显示当前状态与代理地址，右键菜单按状态自动置灰。
- 增加 `changelog.md` 和 `development.md`，拆分版本记录与开发说明。

### 改进

- 托盘图标整体放大 20%，提升小尺寸下的辨识度。
- GitHub Actions 发布时自动读取 `changelog.md` 作为 release note。
- 构建前强制刷新前端嵌入资源，避免 `ui/` 更新后发布旧界面。
- 图标生成脚本改为基于项目相对路径，可在任意工作目录运行。
- 构建脚本移除机器专用 Python 路径，改为通用解释器探测。
- 清理开发工具工作区及旧绝对路径，统一项目目录和文档结构。

### 修复

- 修复 `build.sh` 在系统缺少 `brotli` 模块时中断、未复制 `dist` 的问题。
- 修复启用状态下配置变化不直观、容易误以为已生效的问题。

## [1.0.0] - 2026-08-30

### 新增

- 首次发布便携单文件 Windows 代理环境变量开关。
- 支持 HTTP、HTTPS、SOCKS4、SOCKS4a、SOCKS5、SOCKS5h。
- 支持代理认证、`NO_PROXY`、高级变量模式和连通性测试。
- 支持一键启用、停用、清除及新终端即时生效。
- 支持托盘常驻、开机自启、单实例保护和状态展示。
- 支持跟随系统、浅色、深色主题，以及字体和字号设置。
- 增加 Windows GitHub Actions 发布工作流。
