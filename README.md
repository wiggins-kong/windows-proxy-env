# Windows Proxy Env

一个 Windows 便携代理环境变量开关工具。通过修改当前用户环境变量（`HKCU\Environment` 下的 `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` / `NO_PROXY`）一键启用 / 停用代理，让**新开的终端、程序立即生效**，无需管理员权限。

- **当前版本（2.0）**：原生 WinUI 3 桌面应用（C# / .NET 10 / Windows App SDK 2.7.2），应用版本 `2.0.0`（源码 `src/ProxyEnv.App/ProxyEnv.App.csproj` `<Version>2.0.0</Version>`，清单 `app.manifest` 为 `2.0.0.0`）
- **公开标签（Tag）**：精确 **`v2.0`**（不是 `v2.0.0`）
- **产物**：自包含（Self-Contained）、未打包（Unpackaged）的 Windows x64 **便携目录 ZIP**：`ProxyEnv-2.0.0-win-x64.zip` + 同名的 `.zip.sha256` 校验文件（不含安装器，也不是单文件 exe）
- **核心原则**：**正常与登录自启（`--startup`）均启动只读**；「点击应用才写环境」指**主窗口表单草稿**（托盘「启用/停用」与手动「立即恢复」也是显式写操作）；独立数据目录，**不迁移旧版配置**；托盘常驻与可选开机自启（自启默认关闭）
- **历史保留**：旧版 1.x（Tauri 2 + Rust，单文件 `ProxyEnv.exe`）的源码 `src-tauri/`、历史标签（`v1.0.0` / `v1.0.1` / `v1.1.0`）、已发布的 GitHub Releases 和历史更新日志全部保留，不受 2.0 影响。

## 系统要求

- x64 应用，csproj 声明的最低目标平台为 `TargetPlatformMinVersion = 10.0.19041.0`（Windows 10 build 19041）；**本次 2.0.0 实际只在 Windows 11 x64 上完成发布验收**，未在 Windows 10（含 build 19041）设备上做现场实测。
- **自包含**：ZIP 内已带 .NET 运行时、Windows App SDK 运行时、编译后的 XAML（`.xbf` / `.pri`）与 `Assets\` 图标资源，**无需安装 .NET、.NET Runtime 或 Windows App SDK**。
- **免管理员**：清单为 `asInvoker`；只写当前用户的 `HKCU\Environment` 和（显式开启时）当前用户的 Run 自启项，不改系统代理（WinINET / Internet Settings）。

## 下载、SHA256 校验与 ZIP 运行方式

1. 打开 [Windows Proxy Env v2.0（标签 `v2.0`）Release 页面](https://github.com/wiggins-kong/windows-proxy-env/releases/tag/v2.0)，下载两个附件（ZIP 文件名是 `2.0.0`，标签是 `v2.0`）：
   - `ProxyEnv-2.0.0-win-x64.zip`
   - `ProxyEnv-2.0.0-win-x64.zip.sha256`
2. 校验 ZIP 的 SHA256（两个命令的哈希应一致）：

   ```powershell
   Get-FileHash .\ProxyEnv-2.0.0-win-x64.zip -Algorithm SHA256
   Get-Content .\ProxyEnv-2.0.0-win-x64.zip.sha256
   ```

   若装有 Git，也可在 ZIP 与 `.sha256` 所在目录运行 GNU 校验（`.sha256` 文件为标准 `<hash>  <文件名>`、LF 换行格式）：

   ```bash
   sha256sum -c ProxyEnv-2.0.0-win-x64.zip.sha256
   ```

3. **完整解压整个 ZIP 到一个固定目录**（建议路径短一些，例如 `D:\Tools\ProxyEnv-2.0\`，避免开机自启整行命令超过 260 字符上限）。
   - ZIP 内顶层目录为 `ProxyEnv\`，解压后入口是 **`ProxyEnv\ProxyEnv.App.exe`**。
   - **必须保留整个解压文件夹一起使用**：里面 500 多个文件包含自包含运行时、`App.xbf`、`MainWindow.xbf`、`ProxyEnv.App.pri`、`Assets\ProxyEnv.ico`、`Assets\ProxyEnv.png`、`Assets\ProxyEnv.TrayOn.ico`、`Assets\ProxyEnv.TrayOff.ico` 等。不要只单独拷出 `ProxyEnv.App.exe` 到别处运行，也不要用 `dotnet ProxyEnv.App.dll` 启动（开机自启与单实例恢复都要求直接运行真实 exe）。
4. 双击 `ProxyEnv.App.exe` 运行。
   - 未做代码签名，首次运行 SmartScreen 提示时确认哈希无误后选择「仍要运行」。
   - 程序不会写入开始菜单或桌面快捷方式；配置保存在 `%LOCALAPPDATA%\ProxyEnv2\`（见下文「数据存放与旧版关系」）。删除便携文件夹前先关闭「开机自启」，并在托盘菜单点「退出」结束进程。

## 功能特性（2.0.0）

- **双通道代理**：HTTP(S) 与 SOCKS 独立开关、可同时启用。HTTP(S) 写 `HTTP_PROXY` / `HTTPS_PROXY`；SOCKS 写 `ALL_PROXY`（`socks5://` 本地解析或 `socks5h://` 代理解析）；`NO_PROXY` 两通道共用。
- **SOCKS 复用 HTTP(S)**：HTTP(S) 开启时 SOCKS 默认复用其地址与认证；HTTP(S) 关闭后自动展开为独立地址与端口。
- **草稿与实时预览分离**：总开关、通道、地址端口、协议、复用、`NO_PROXY`、认证、外观全部先改**草稿**；右侧上方显示「草稿将写入（已脱敏）」，下方显示「Windows 当前变量（只读）」脱敏现值与类型（区分未设置、空值、`REG_SZ` / `REG_EXPAND_SZ`、本应用接管 / 外部变更）。
- **主窗口草稿点击「应用」才写环境，正常与登录启动只读**：
  - 「点击应用才写环境」修饰**主窗口表单草稿**：表单改动只有点击「应用」（应用更改 / 应用启用 / 应用停用 / 保存停用配置）才保存 `config.json`、差异写入或恢复环境，并在有实际变更时最多广播一次 `WM_SETTINGCHANGE`；「放弃更改」只把草稿恢复为磁盘已保存配置、不写环境。
  - **托盘与恢复也是显式写操作**：托盘菜单「启用代理 / 停用代理」按已保存配置启停并走引擎 `Apply` 写/恢复环境（受下方托盘门禁约束）；异常中断后的**手动「立即恢复」**由用户显式点击才恢复写入。两者同样受快照、冲突与并发保护，不属于启动行为。
  - **启动仍只读**：正常双击启动、托盘常驻下的二次唤起、登录自启（`--startup`）均只读——不自动应用、不自动恢复，不写环境或 `config.json`/`state.json`、不改自启；关窗隐藏到托盘、开关设置、点只读「刷新」、测试连接也不写环境。
- **安全快照、差异写入与可恢复机制**：
  - 首次接管前把 4 个变量的原状态（缺失 / 空串 / 原始未展开值与类型）快照到 `state.json`；运行中只写值或类型有差异的项。
  - 主动停用只恢复**仍由本应用控制**的变量到原快照，被外部改过或换为非字符串类型的变量保留现状并解除接管；通道配置保留，`Enabled=false` 落盘。
  - 写前持久恢复日志（`pending` / `attemptedItems`）、逐项写前复核与同步竞态防护、同步异常只回滚本进程实写项；崩溃或回滚失败后保留恢复记录供「立即恢复」幂等重试（只针对已登记实写的项）。
  - `config.json` / `state.json` 损坏时醒目提示且不自动覆盖；确认应用或重建状态后先把原文件原子改名为 `.corrupt-时间.bak` 备份再写（失败移回原位）。
- **外部冲突与并发保护**：被接管的变量被外部修改时默认拒绝静默覆盖（0 写入），弹出「保留外部值 / 覆盖外部修改 / 取消」确认框，并以一次性内存 `ConflictToken` 绑定冲突快照防确认期间二次变化；跨实例写入使用命名 `Mutex` 与 `revision` 乐观版本号防止旧基准覆盖新提交。首次启用/更新遇到非字符串类型（如 `REG_DWORD`）整批拒绝不动环境。
- **凭据与隐私保护**：认证用户名/密码自动按 UTF-8 百分号编码拼入 URL；`config.json` 中的凭据与 `state.json` 中的快照值均以当前用户 DPAPI（`CRYPTPROTECT_UI_FORBIDDEN`）加密落盘，代码不写日志文件，界面、预览、`ToString()` 与错误提示脱敏（不打印原始异常文本或值）。
- **真实「测试连接」（仅显式点击触发）**：替换旧版计时器模拟逻辑。只对**当前草稿中已启用**的通道（不读已保存配置或系统现值）发起测试，HTTP(S) 与 SOCKS 分行独立显示通过延迟或脱敏失败类别（连接失败 / 认证失败 / 超时 / TLS 异常 / 协议异常 / 目标异常）。
  - 生产固定目标 `https://www.gstatic.com/generate_204`（预期 HTTP 204），总超时 8 秒；运行中按钮变「取消测试」，再次点击、编辑草稿、放弃更改、点应用、重开测试或关窗都会取消。
  - 不跟随重定向、不走 `NO_PROXY` 绕过、不回退直连、不跳过平台 TLS 证书校验；SOCKS 客户端为最小 SOCKS5 CONNECT（按 `Auth` 严格协商且校验方法字节）；SOCKS5 本地解析域名、SOCKS5h 代理解析。测试不写环境、不保存配置、不发广播。
  - 注意：测试会把目标域名/连接地址交给代理（界面常驻说明已明示）。
- **双通道图标（EXE / 标题栏 / 托盘统一）**：换用双通道折线图标（两条折线分别代表 HTTP(S) 与 SOCKS，180° 排布、透明底无底板与中心圆点，≤24px 加宽间隙让小尺寸两线清晰分离）。**EXE 内嵌图标**（`Assets\ProxyEnv.ico`，经 `ApplicationIcon` 嵌入）与**标题栏图标**（`Assets\ProxyEnv.png`）以及**彩色/灰色托盘图标**（`Assets\ProxyEnv.TrayOn.ico` 启用青蓝彩色、`Assets\ProxyEnv.TrayOff.ico` 停用灰色）同源一致，随自包含 ZIP 一起打包。
- **系统托盘常驻（生产模式默认开启）**：
  - 彩色/灰色双通道托盘图标与 tooltip（`ProxyEnv · 代理已启用` / `ProxyEnv · 代理已停用`）按**已保存配置**的启用状态切换（未保存过配置时显示停用态，不拿默认草稿或外部变量冒充已启用）；Explorer 重启后自动补回托盘图标。
  - **左键单击托盘图标**：恢复并聚焦主窗口（同一窗口句柄）。
  - **右键菜单固定 3 项**：
    1. 「打开设置」：恢复并聚焦主窗口；
    2. 「启用代理 / 停用代理」：读取最新已保存配置，翻转 `Enabled` 后走与主窗口相同的引擎 `Apply`（写入已保存代理或恢复停用，保留快照/冲突/确认语义）；**有未保存草稿修改（draft ≠ saved）、忙碌、对话框打开、状态损坏或待恢复、隔离参数错误时菜单置灰禁用**，若被触发也绝不悄悄写入而是打开主窗口提示；**从未保存过配置时不写环境**，而是打开主窗口引导先「应用更改」；遇到外部冲突/并发弹主窗口的确认对话框；
    3. 「退出」：取消进行中的测试、释放托盘图标并退出进程；**不修改环境变量，也不修改开机自启注册表**（已写入的代理变量不会因为你退出程序而被自动清除）。
  - **关窗到托盘**：点窗口 X 关闭时，若托盘图标当前可用，则拦截关闭、**保留未保存草稿**、取消进行中的连接测试并关闭弹窗后把窗口隐藏到托盘（`AppWindow.Hide`，不是最小化到任务栏）；若托盘图标不可用（如 Shell 未就绪/异常），则正常关闭退出。
- **开机自启（默认关闭，显式开启才写注册表）**：
  - 入口：标题栏「设置」→「开机自启」开关（`AutomationId=AutoStart`，外观下拉框下方）。
  - 生产写入位置：`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`，值名 **`ProxyEnv2`**（`REG_SZ`），数据固定为 `"<当前 exe 完整路径>" --startup`（路径带引号、以 `Environment.ProcessPath` 取值）。**不读写、不删除旧版 1.x 的 `Run\ProxyEnv` 值。**
  - **登录自启行为（只读 + 静默驻留托盘）**：开启自启后，Windows 登录以 `--startup` 启动程序：若托盘可用则主窗口**不显示、直接驻留系统托盘**（托盘注册失败或运行时托盘丢失时自动回退显示主窗口，绝不让窗口隐藏后找不回来）；**始终启动只读——不自动应用或开启代理、不写环境变量、`config.json`、`state.json` 或 Run 键**，自启状态只纯读 `ReadEnabled()`。2.0 不再有单独的「静默启动」复选框，登录静默到托盘由自启的 `--startup` 承担。
  - **260 字符长度上限**：Windows 限制 Run 整行命令最长 260 字符；开启自启时会先检查 `"<exe 路径>" --startup` 总长，超过 260 字符则**不写入**并在设置中显示脱敏中文错误、把开关回滚到原状态（请把程序移到较短路径再开启）。关闭自启不受此长度限制，已存在的超长条目也能正常关闭清理。
  - **移动 / 重命名解压目录**：自启路径不会自动跟随目录移动。移动后开关可能因注册表中旧 `ProxyEnv2` 值仍存在而显示为开启（指向旧路径）；请在新目录运行后到「设置」里**先关闭再开启一次**开机自启，原地刷新为新 exe 路径（不会产生第二个值）。
  - **残留清理**：关闭自启只删除 `ProxyEnv2` 这一个值，不删除 Run 子键本身、不动同键其他值。如果未先关自启就直接删除或移走了整个便携目录，Windows 不会自动清理 Run 里残留的 `ProxyEnv2`（该旧路径启动会失败，但也不会启动代理）：之后在新位置重新解压/运行程序，在设置里**关闭一次自启**（或先开再关）即可删除该残留值，也可手动在注册表删除 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 下的 `ProxyEnv2` 值。
- **托盘/自启场景的单实例保护**：生产模式（及开启托盘特性的隔离验证模式）通过当前会话内命名 `AutoReset` 事件做单实例守卫——已在运行时再次手动双击 exe 会通知已有窗口恢复显示并退出新进程，不开重复窗口；已在运行时再次收到重复 `--startup` 则直接静默退出且不改变已有窗口显隐。内核 IPC 创建失败时不阻塞正常开窗口。
- **外观**：跟随系统 / 浅色 / 深色三态（草稿项，点「应用」后随配置保存）；中文界面；窗口默认约 960×660 DIP、最小高度 640 DIP，宽度小于 760 DIP 时自动折叠为单栏响应式布局。

## 数据存放与旧版（1.x）关系：从旧版不迁移

| 数据 | 2.0 位置 | 旧版 1.x 位置（2.0 的行为） |
| --- | --- | --- |
| 应用配置 | `%LOCALAPPDATA%\ProxyEnv2\config.json`（凭据 DPAPI 加密） | `%APPDATA%\ProxyEnv\config.json`（**不读取、不迁移、不覆盖**） |
| 原值快照 / 恢复日志 | `%LOCALAPPDATA%\ProxyEnv2\state.json`（值均 DPAPI 加密） | 无（1.x 无此机制） |
| 代理环境变量 | `HKCU\Environment` 下 `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` / `NO_PROXY`（点击应用才写） | 同一组 4 个变量（见下方共存提醒） |
| 开机自启动项 | `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\ProxyEnv2`（默认关闭） | `...\Run\ProxyEnv`（**完全不触碰**，保持原状） |

- **首次启动不迁移**：`%LOCALAPPDATA%\ProxyEnv2\` 下无配置时，2.0 使用内置默认草稿 `ProxyConfig.Initial`（`Enabled=true` 草稿、HTTP `127.0.0.1:7890`、SOCKS `socks5h` 复用、`NO_PROXY` 为 `localhost,127.0.0.1`），**只填草稿、绝不写入系统环境**，也不把旧版 `config.json` 或 `HKCU\Environment` 现值导入表单。需要走什么代理请确认表单后手动点「应用更改」。
- **接管已有环境变量的快照语义**：如果你之前在系统里已有代理变量（例如 1.x 写过 `HKCU\Environment`），2.0 第一次「应用」启用时会先把你当前这 4 个变量的真实原值/类型快照到 `state.json`，再写入草稿值；之后 2.0 主动停用会恢复回这份原快照（前提是值仍由 2.0 控制、未被外部改动）。
- **不要同时跑 1.x 和 2.0**：两版管理同一组 `HKCU\Environment` 变量，同时运行或同时自启会互相覆盖或误判外部冲突。改用 2.0 前建议先在 1.x 停用代理并关闭 1.x 的开机自启（`Run\ProxyEnv` 2.0 不会代删）。
- 修改或释放环境变量后，**已经打开**的终端/程序不会自动更新，请新开终端窗口（PowerShell、cmd、git、curl 等）验证。

## 使用说明（快速上手）

1. 解压 ZIP 后双击 `ProxyEnv\ProxyEnv.App.exe`（可先保持托盘常驻，不影响操作）。
2. 在左侧填好 HTTP(S) 地址/端口、SOCKS 设置与认证（如需要），在右侧「草稿将写入」确认预览值，点右下角 **「应用更改」**——这一步才写入 `HKCU\Environment` 并保存配置。
3. **新开**一个终端，验证代理变量或直连应用联网；需要验证链路时点左下角 **「测试连接」**（仅点击触发，不改配置）。
4. 不用代理时：关闭总开关或通道后点「应用更改」（等同停用并恢复原快照），或直接点托盘菜单「停用代理」（用已保存配置翻转 `Enabled`）；想让程序彻底退出用托盘菜单 **「退出」**；只想收起窗口就点 X 隐藏到托盘（草稿保留）。
5. 需要开机自启：点标题栏「设置」打开开机自启；记得它在登录后只是静默驻留托盘、保持当前已保存的环境状态而不重新套用草稿。

## 本地开发构建与发布打包

### 环境要求

- Windows 10/11 x64，**.NET 10 SDK**（本机已用 `10.0.405` 验证，目标框架 `net10.0-windows10.0.26100.0`）。
- 构建 2.0 不需要 Rust、Node 或 Python。Rust / Cargo / Node 仅用于历史 1.x Tauri 版本（`src-tauri/`、`ui/`）。

### 开发构建（供隔离验证脚本使用）

在仓库根目录 PowerShell 执行：

```powershell
dotnet build .\src\ProxyEnv.App\ProxyEnv.App.csproj -c Release -o .\dist\winui2
```

可执行文件：`.\dist\winui2\ProxyEnv.App.exe`。

> **为什么用 `dotnet build -o` 而不是 `dotnet publish`**：实测本项目 `dotnet publish` 的输出会缺少 `App.xbf`、`MainWindow.xbf` 和 `ProxyEnv.App.pri`（WinUI 编译后 XAML/PRI 资源），而 `dotnet build -o` 产出的自包含目录与全部隔离验证脚本使用的 `dist/winui2` 布局完全一致。请勿在编译报错后复用旧输出目录。

### 发布便携 ZIP 打包（`scripts/package-winui.ps1`）

无需传版本号——脚本直接读取源码 `src/ProxyEnv.App/ProxyEnv.App.csproj` 中的 `<Version>2.0.0</Version>`（若未声明或不是 `X.Y.Z` 会报错退出）。非交互命令：

```powershell
# 默认输出到 dist\winui2-release（已被 .gitignore 忽略）
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\package-winui.ps1

# 或指定独立输出目录（例如全新 scratch 目录，避免和已有产物重名）
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\package-winui.ps1 -OutputRoot "$env:LOCALAPPDATA\Temp\proxyenv-pack-01"
```

脚本行为与保证：

- **独立干净 MSBuild 暂存**：每次运行新建一个 GUID `staging-<guid>` 目录，在其中使用 `--artifacts-path` 与 `-o` 调用 `dotnet build -c Release -p:Version=<csproj Version>`。**不碰** `src/ProxyEnv.App/bin`、`src/ProxyEnv.App/obj`，也不碰开发验证用的 `dist/winui2`。
- **产物完整性硬校验**：必须包含 `ProxyEnv.App.exe`、`App.xbf`、`MainWindow.xbf`、`ProxyEnv.App.pri`、`ProxyEnv.App.deps.json`、`ProxyEnv.App.runtimeconfig.json`、`Microsoft.WindowsAppRuntime.dll`、`Microsoft.WinUI.dll` 以及 **4 个 Logo 资源**（`Assets\ProxyEnv.ico`、`Assets\ProxyEnv.TrayOn.ico`、`Assets\ProxyEnv.TrayOff.ico`、`Assets\ProxyEnv.png`），缺任意一个立即报错；含重解析点或 `.pdb` 之外的缺失也不会被静默放过（`.pdb` 不进入发布包）。
- **ZIP + SHA256**：ZIP 内顶层目录为 `ProxyEnv\`；条目按 Ordinal 排序、固定时间戳、`Optimal` 压缩，**同一 PowerShell/.NET 运行时对同一批输入文件打包出的 ZIP 字节与 SHA256 完全一致**（跨不同运行时如 .NET Framework 4.8 与 .NET 10 的 Deflate 压缩实现不同，压缩字节会不同，因此复现哈希时请用同一个 shell 运行时）。`.sha256` 文件为 ASCII、无 BOM、LF 换行的 `<hash>  <zip名>\n`。
- **不覆盖已有文件，成功/失败自清目录**：默认输出目录中若已存在同名 ZIP 或 `.sha256` 会直接报错退出（退出码非 0），原文件保持不变；如需重打包请换一个 `-OutputRoot` 或先自行移走旧产物。无论构建、校验、打包成功还是抛错，脚本都在 `finally` 中清理且只清理它本次创建的 `staging-<guid>` 目录。
- 脚本只编译与打包文件，**不会启动应用，也不会写真实代理环境变量或开机自启**。

## 发布流程与 CI 职责（单一责任渠道）

**唯一发布渠道：本地打包 + 本地人工/隔离验收通过后，由维护者手工执行原子标签推送与 `gh release create`。** GitHub Actions **不构建、不发布 WinUI 2.x**。

- **历史 1.x Tauri 标签发布方式原样保留在 Actions**（`.github/workflows/release.yml`）：
  - `push` 触发器标签过滤只匹配 **`v1.*`**（如 `v1.0.0`、`v1.1.0`、`v1.1.1`），不匹配 `v2.0`。
  - `workflow_dispatch` 手动触发也必须提供已存在的 `v1.x.y` 标签（job 级 `startsWith(inputs.tag, 'v1.')` 与 bash 严格正则 `^v1\.[0-9]+\.[0-9]+$` 双重校验），checkout 固定到该标签。
  - 构建与发布步骤与历史完全一致：Rust stable MSVC + cargo cache，`touch src-tauri/src/main.rs` 后 `cargo build --release --manifest-path src-tauri/Cargo.toml`，用 `softprops/action-gh-release@v2` 上传旧版单文件 `src-tauri/target/release/ProxyEnv.exe`，标题 `Windows Proxy Env <tag>`，正文取该标签下的 `changelog.md`。
- **为什么推送 `v2.0` 不会冲突或重复建 Release**：
  - `v2.0` 不命中 `v1.*`，手动 dispatch 也会被 `v1.x.y` 校验拒绝——**推送 `v2.0` 不会启动任何旧 Tauri 构建，也不会产生第二个发布者**。
  - `v2.0` 只由维护者在本地验收放行后手工创建一次 Release；`gh release create` 不带 `--clobber`，若该标签已有 Release 会失败退出而不是覆盖，GitHub 本身也保证同一标签至多一个已发布 Release。

### 本地验收放行后的非交互发布命令（现在不要执行）

```powershell
# 0. 前置：源码 <Version>2.0.0</Version> 及 2.0 代码已提交，本地打包 ZIP 通过人工与隔离验收。
#    本地打包命令：powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\package-winui.ps1
#    确认远端尚无 v2.0 Release（此命令应报错 Not Found；若成功打印出 Release 说明已存在，立即停止！）：
gh release view v2.0 --repo wiggins-kong/windows-proxy-env

# 1. 在当前已验收提交上创建带注释标签 v2.0（公开标签精确为 v2.0）
git tag -a v2.0 -m "Windows Proxy Env v2.0"

# 2. 原子推送 main 与 v2.0 标签，确保二者指向同一验收提交（推送 v2.0 不触发任何 Actions）
git push --atomic origin HEAD:refs/heads/main refs/tags/v2.0

# 3. 创建唯一 Release 并上传 ZIP 和 SHA256 校验文件（--verify-tag 确保标签已存在、由上面步骤精确指定）
gh release create v2.0 `
  .\dist\winui2-release\ProxyEnv-2.0.0-win-x64.zip `
  .\dist\winui2-release\ProxyEnv-2.0.0-win-x64.zip.sha256 `
  --repo wiggins-kong/windows-proxy-env `
  --verify-tag --latest `
  --title "Windows Proxy Env v2.0" `
  --notes-file release-notes/v2.0.md
```

- 发布说明使用独立的 [`release-notes/v2.0.md`](release-notes/v2.0.md)，Release 页面只展示 2.0 说明；完整历史更新记录继续维护在 [`changelog.md`](changelog.md)。
- 如需核对标签确实指向验收提交：`git rev-parse v2.0^{commit}` 与 `git ls-remote --tags origin refs/tags/v2.0 refs/tags/v2.0^{}`。

## 历史 1.x（Tauri）版本

- 旧版为 Tauri 2（Rust）+ 原生 Web 前端，单文件 `ProxyEnv.exe`（约 4.5 MB），配置在 `%APPDATA%\ProxyEnv\config.json`，自启值名为 `Run\ProxyEnv`，数据目录与自启值均与 2.0 相互独立。
- 旧版源码与构建脚本仍在 `src-tauri/`、`ui/`、`scripts/build.sh`；发布资产请从 GitHub Releases 中的 `v1.1.0` 等历史 Release 获取（旧 Release 与标签不受 2.0 影响）。
- 1.x 历史版本说明见 [`development.md`](development.md)（仅记录到 1.1.0，属于历史文档）与 `changelog.md` 中 `[1.1.0]` 及更早条目；2.0 详细架构与安全设计见 [`src/ProxyEnv.App/README.md`](src/ProxyEnv.App/README.md)。

## 项目文档

- [changelog.md](changelog.md)：完整版本更新记录（含 2.0.0 与 1.x 历史）
- [release-notes/v2.0.md](release-notes/v2.0.md)：v2.0 GitHub Release 发布说明
- [src/ProxyEnv.App/README.md](src/ProxyEnv.App/README.md)：2.0 WinUI 版架构、安全与恢复语义、隔离验证开关、构建与全部隔离测试命令
- [development.md](development.md)：1.x 历史开发进度与方案记录
- [方案.md](方案.md)：初始产品与技术方案（历史）

## 许可证

MIT（项目仓库见 GitHub）
