# ProxyEnv 2.0 原生 WinUI 版

Windows x64 未打包、自包含（Self-Contained）便携应用，C# + .NET 10 + WinUI 3（Windows App SDK 2.7.2）。应用版本 **`2.0.0`**（`ProxyEnv.App.csproj` 中 `<Version>2.0.0</Version>`，`app.manifest` 中 `assemblyIdentity version="2.0.0.0"`），公开 Git 标签精确为 **`v2.0`**（不是 `v2.0.0`），发布产物为 `ProxyEnv-2.0.0-win-x64.zip` 及 `.sha256`。保持 Phase 1「A 设计」界面与 **660 DIP 默认窗口高度 / 640 DIP 最小窗口高度**规则（宽度 `< 760 DIP` 时自动折叠为单栏响应式布局）。

本版连接**真实**用户环境读写与配置持久化，核心边界是：**正常与登录自启（`--startup`）均启动只读**；「点击应用才写环境」修饰**主窗口表单草稿**（托盘「启用/停用」与手动「立即恢复」也是显式写操作）。

## 功能范围与边界

- **管理范围**：
  - 环境变量：当前用户 `HKCU\Environment` 下 4 个值 `HTTP_PROXY`、`HTTPS_PROXY`、`ALL_PROXY`、`NO_PROXY`。不修改系统代理（WinINET/Internet Settings）、不需要管理员权限（清单显式 `asInvoker`）。
  - 开机自启：默认关闭；只有用户在「设置」中显式切换自启开关时才写/删当前用户 Run 键中独立的 `ProxyEnv2` 值（生产为 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\ProxyEnv2`）。**启动过程（含自启 `--startup`）对 Run 只做纯只读 `ReadEnabled()`，绝不写 `HKCU\Run`**，也不触碰旧版 1.x 的 `Run\ProxyEnv` 值。
- **启停与写入时机**：总开关（`Power`）、HTTP/SOCKS 通道、地址、端口、协议、复用、`NO_PROXY`、认证用户名/密码、外观都只修改**草稿**。在主窗口只有点击 **应用（应用启用 / 应用更改 / 应用停用 / 保存停用配置）** 才写环境与保存配置；**放弃更改**把草稿恢复为磁盘已保存配置。托盘菜单「启用代理 / 停用代理」按**已保存配置**翻转 `Enabled` 并走同一引擎 `Apply`（受草稿 dirty / 状态损坏等门禁约束，见「系统托盘与开机自启」专节）。
- **独立路径，不迁移旧版**：默认数据目录为 `%LOCALAPPDATA%\ProxyEnv2\`（`config.json` 配置、`state.json` 快照与恢复日志）。**不读取、不迁移、不覆盖**旧版 `%APPDATA%\ProxyEnv\config.json` 或 `com.proxyenv.portable`。
- **首次启动默认配置**：首次启动使用 `ProxyConfig.Initial` 默认草稿，不读取外部环境值填充表单；右侧下方「Windows 当前变量（只读）」实时脱敏展示 `HKCU\Environment` 现值（区分未设置、空值、`REG_SZ`、`REG_EXPAND_SZ`、本应用接管 / 外部变更）。
- **测试连接（真实联网，仅显式点击触发）**：左下角按钮为真实 **「测试连接」**（已替换 Phase 1.5 的模拟计时器按钮与「模拟测试失败」开关）。详见下方「测试连接」专节。
- **系统托盘与单实例**：生产模式（`ConfigurationError == null` 且非隔离）默认启用托盘与关窗到托盘，并启用基于会话内命名事件的单实例守卫；合法隔离模式下默认**关闭**托盘以保持旧隔离测试的「同键多窗口、关窗即退出」行为，仅当显式设置进程级环境变量 `PROXYENV2_VERIFY_TRAY=1` 时才在隔离模式下启用托盘及配套单实例/自启 `--startup` 隐藏逻辑。

## 系统托盘与开机自启

### 开关条件（代码契约）

- `MainWindow.IsTrayFeatureEnabled(options)` 为真当且仅当：`options.ConfigurationError == null` 且（`!options.IsIsolated` 或进程环境变量 `PROXYENV2_VERIFY_TRAY` 精确等于 `"1"`）。
- 自启开关在界面上的位置：`Preferences`（标题栏「设置」）`ContentDialog` 内「外观」下方，`ToggleSwitch x:Name="AutoStart"`（`AutomationProperties.Name="开机自启"`，显示「开启/关闭」；错误文本 `AutoStartError`，说明文本 `AutoStartNote`）。
- `ConfigurationError != null`（隔离参数无效）时 `AutoStart.IsEnabled = false`，开关禁用，无法触发自启写入。

### 托盘行为（`TrayIcon.cs` + `MainWindow`）

- **图标与提示**：图标文件从 `AppContext.BaseDirectory` 下读取 `Assets\ProxyEnv.TrayOn.ico`（彩色启用）与 `Assets\ProxyEnv.TrayOff.ico`（灰度停用），读不到时回退系统默认图标。tooltip 为 `ProxyEnv · 代理已启用` / `ProxyEnv · 代理已停用`；状态与菜单文字按**已保存配置** `v.HasSavedConfig && v.SavedConfig.Enabled` 显示（未保存过配置时显示停用态，不拿默认草稿的 `Enabled=true` 或外部环境变量冒充）。Explorer 重启收到 `TaskbarCreated` 时自动重新注册图标；图标以本窗口 `HWND` + `IconUid=1` 标识，`Dispose` 只移除本实例图标，不误删其他实例图标。
- **左键单击 / `NIN_SELECT`**：恢复并聚焦主窗口（`ShowAndActivateWindow()`，复用同一 `HWND`，必要时从最小化恢复）。
- **右键原生菜单（固定 3 项）**：
  1. 「打开设置」（`CommandOpen=1001`）：恢复并聚焦主窗口（不额外弹出设置对话框）。
  2. 「启用代理」/「停用代理」（`CommandToggle=1002`，文案随上述已保存启用状态取反）：
     - `canToggle` 条件：`!busy && !DialogOpen && !windowClosed && !exiting && runtimeConfigError == null && !v.StateCorrupted && !v.NeedsRecovery && (!v.HasSavedConfig || Draft() == v.SavedConfig)`——**未保存草稿与已保存配置不同（dirty）、忙碌、对话框打开、状态损坏或待恢复、隔离参数错误时菜单项置灰（`MF_GRAYED`）**。
     - 点击时即使绕过置灰也有代码层二次守卫：状态损坏/待恢复或参数错误时不写，打开主窗口提示先处理；`!HasSavedConfig`（从未保存过配置）时**不写环境**，打开主窗口提示先「应用更改」；草稿与已保存配置不一致时不写、不丢弃草稿，打开主窗口提示先应用或放弃。
     - 通过守卫后调用 `engine.ReloadSaved()` 并以 `fresh.SavedConfig with { Enabled = !fresh.SavedConfig.Enabled }` 走与主窗口相同的 `RunApplyFlowAsync(..., isTrayToggle: true)`（同一 `Apply` 引擎、冲突确认对话框、并发重载提示与回滚/恢复语义）；成功后把表单草稿同步为新保存配置。失败（如非字符串类型整批拒绝）返回失败提示且不改动环境或配置。
  3. 「退出」（`CommandExit=1003`）：置 `exiting=true`、取消连接测试、关闭弹窗、释放 `tray` 图标，`Close()` + `Application.Current.Exit()` 退出进程。**不改环境变量，也不改自启注册表**（已写入的代理变量保持原样）。
- **关窗到托盘（`AppWindow.Closing`）**：非退出流程且 `trayFeatureEnabled` 为真、托盘图标已在 Shell 注册（`tray?.IsAvailable == true`）时，设 `args.Cancel = true`，取消进行中的连接测试、按用户取消语义关闭打开的模态对话框、`AppWindow.Hide()` 隐藏到托盘——**保留草稿不动、进程不退出、HWND 不变**。若托盘不可用则正常关闭退出。

### 开机自启（`StartupRegistration.cs`）

- **注册表位置与值**：生产为 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 下的 `ProxyEnv2`（`REG_SZ`，`Run` 子键或值名大小写遵循 Windows 语义）。值数据严格为 `"<完整 exe 路径>" --startup`（引号包裹路径 + 空格 + `--startup`；exe 路径由 UI 传 `Environment.ProcessPath`）。
- **生产校验**：生产模式要求传入的 exe 路径非空、全限定绝对路径、无控制字符/通配符/ADS 冒号、以 `.exe` 结尾、不是 `dotnet.exe`/`testhost.exe`/`powershell.exe` 等宿主进程名，且与当前进程 `Environment.ProcessPath` 相同（防止写错路径或测试宿主）；不满足则锁定自启写入并报错，不写注册表。
- **只读与显式写入语义**：
  - 构造函数零注册表 I/O；`ReadEnabled()` 只读：Run 子键不存在或 `ProxyEnv2` 值不存在/非字符串返回 `false`；只要存在字符串 `ProxyEnv2`（哪怕存的是旧目录路径）就返回 `true`；绝不创建键或重写值。
  - `SetEnabled(true)` 总是重写 `ProxyEnv2` 为当前 exe 的 `"<exe>" --startup`（原地覆盖同一值名，不产生第二个值）。
  - `SetEnabled(false)` 只删除 `ProxyEnv2` 值，不删除 Run 子键，不动同键其他值（也不碰旧版值名 `ProxyEnv`）。
  - UI 切换失败（超长、路径非法或注册表异常）时捕获脱敏中文异常文案，把 `AutoStart.IsOn` 回滚为实际读到的状态（或原状态），显示在 `AutoStartError` 并同步 `Status`。
- **260 字符上限**：Windows Run 整行命令最长 260 字符；`SetEnabled(true)` 检查引号包裹路径加 `" --startup"` 总长，超过 260 字符直接抛脱敏中文错误且不写入注册表。`SetEnabled(false)` 不检查长度，已有超长条目仍可正常关闭清理。
- **移动目录与残留**：
  - 自启注册的是固定绝对路径，不会随目录移动自动更新。用户把 ZIP 移动/重命名到新目录后，`ProxyEnv2` 值仍存在所以开关会显示为「开启」（指向旧路径）；需在设置里**先关闭再开启一次**以刷新为新 exe 路径。
  - 若未先关自启就直接删除或移动了整个便携目录，Windows 不会自动清理 Run 里残留的 `ProxyEnv2`。重新解压/在任意位置运行程序后，关闭一次自启即可删除该残留值（也可手动删除注册表中的 `ProxyEnv2` 值）。

### `--startup` 与单实例（`App.xaml.cs`）

- 命令行参数解析（`OnLaunched`）：跳过可执行文件参数后，任一参数等于 `--startup` 或 `--silent`（不区分大小写）即视为自启静默启动请求。
- **自启启动行为**：当 `startupLaunch` 为真且托盘特性启用时，先创建主窗口（执行正常的**只读**初始化与 `ReadEnabled()`）并尝试 `HideToTrayOnStartupIfAvailable()`——仅当托盘图标成功注册到 Shell 才隐藏主窗口（`AppWindow.Hide`）并返回隐藏成功，此时不调用 `window.Activate()`；若托盘不可用（或隐藏后丢失托盘图标，`OnTrayAvailabilityChanged(false)` 自动恢复显示窗口），则正常显示主窗口。**两种情况下都不 Apply、不写环境/配置/state、不写自启注册表，只纯读 `ReadEnabled()`**。
- **单实例守卫（仅托盘特性启用时生效）**：使用当前会话（`Local\`）命名 `AutoResetEvent`，事件名后缀为范围字符串 SHA256 前 32 个 hex 字符（生产范围为 `"production"`，隔离范围为数据目录 + `EnvSubKey`，互不冲突）：
  - 以事件 `createdNew` 判主：若本进程是主实例则监听事件，收到信号后通过 `DispatcherQueue.TryEnqueue` 调用 `ShowAndActivateWindow()`。
  - 若已有主实例存在：非 `--startup` 的手动二次启动尝试 `SignalExisting()` 通知已有窗口恢复显示后 `Environment.Exit(0)` 退出（若信号发送失败则不退出，回退打开自己的窗口以免无法打开）；`--startup` 重复启动不做信号、直接 `Environment.Exit(0)`，不改变已有实例显隐。事件句柄随主窗口真正 `Closed`（而非隐藏到托盘）才释放，进程崩溃由内核回收。

## 安全与恢复语义

- **URL 安全编码**：认证用户名/密码经 `Uri.EscapeDataString`（UTF-8、RFC 3986 百分号编码）拼入 `scheme://[user[:pass]@]host:port`。启用认证时要求用户名非空（密码可空）。
- **DPAPI 保护（当前用户作用域，无 UI 弹窗）**：`config.json` 不保存明文用户名/密码（统一加密为 `authProtected`）；`state.json` 中原值快照 `snapshot`、已写值 `lastWritten` 和恢复批次值 `preBatch`/`planned` 的值均以 DPAPI（`CRYPTPROTECT_UI_FORBIDDEN`）加密为 Base64 后落盘。失败路径只记录异常类型名与变量名，异常原文（可能夹带值）不进入界面或错误消息；代码不生成任何日志文件。
- **脱敏**：草稿预览、Windows 当前变量现值、原始值恢复说明均脱敏（URL userinfo 统一显示 `••••`；原始恢复值只显示类型与「空字符串/未设置」描述，不回显原始串）。`ProxyConfig.ToString()` / `EnvValue.ToString()` 不含秘密。
- **重要提示（界面常驻可见说明）**：认证 URL 写入用户环境变量后仍以明文存在 `HKCU\Environment` 中，**同用户下的其他进程可以读取**；DPAPI 的 CurrentUser 密文同样可被同用户进程解密。DPAPI 保护的是静态文件不暴露明文，不能防御同用户恶意进程。已打开终端不会自动更新，需新开终端生效。
- **快照、所有权与差异写入**：
  - 首次启用（未接管 -> 接管）在写注册表前把 4 个变量的原状态（缺失 / 空字符串 / 原始未展开字符串 + `REG_SZ` 或 `REG_EXPAND_SZ` 类型）快照并持久化到 `state.json`。
  - 读原值使用 `RegistryValueOptions.DoNotExpandEnvironmentNames`，恢复时按原值和原类型恢复；原值缺失则删除、原值为空字符串则恢复为空字符串（不当作缺失）。值名按 Windows 语义不区分大小写（保留已存在值名的大小写），值比较区分大小写（Ordinal）。
  - 运行中只写差异（值或类型不同的变量才写，无差异不写、不广播、不改文件）。
  - 主动停用（总开关关闭后点「应用」或「应用停用」）：只恢复**仍由本应用控制**（当前值与 `lastWritten` 完全一致）的变量到原快照；**外部修改过或外部删除的变量保持现状**，并从接管集合移除，之后也不再误恢复。通道配置与凭据保留，`Enabled=false` 持久化。
- **冲突与并发**：
  - 接管中的变量被外部改动后，默认更新拒绝静默覆盖（返回冲突，0 写入）；界面弹窗让用户显式选择「保留外部值」（跳过并放弃接管）/「覆盖外部修改」/「取消」。外部值即使保留后，后续普通点击应用也不会悄悄覆盖它。
  - **冲突确认令牌绑定（`ConflictToken`）**：`Conflict` 结果附带内存令牌（仅含变量名与该项当前外部值的精确 `EnvValue`，不落盘、不进日志、不打印值）。调用方以 `Overwrite` / `KeepExternal` 再次执行 `Apply` 时**必须携带该令牌**（无令牌的全局模式一律拒绝并返回当前冲突）；引擎在互斥锁内重新读取当前环境并比对**冲突变量集合完全相同且每一项当前外部值/类型/存在状态与令牌完全一致**。若等待确认期间新增了别的冲突变量、或同一变量数值再次变化、或集合缩小，立即返回新的 `Conflict` 与新令牌（0 环境写、0 配置写），界面自动重新弹窗要求基于最新冲突确认。令牌匹配后与 Phase B 逐项写前 `preBatch` 复核之间也在同一次互斥锁内连续执行。
  - 非字符串类型（如 `REG_DWORD`、`REG_MULTI_SZ`）处理分场景：**首次启用/启用更新**遇到任一变量为非字符串类型时整批拒绝（不碰任何值、不做快照），保留原值安全；**主动停用**不拒绝整批——被第三方换成非字符串的外部值视为外部变更予以**保留并解除接管**（不读取其字符串、不写入、不删除、不入库新快照），其余仍由本应用控制的变量正常恢复原值。
  - 跨实例互斥使用命名内核 `Mutex`（基于数据目录 + 子键哈希，超时返回「另一个实例正在修改，请重试」，处理 AbandonedMutex）；`state.json` 维护 `revision` 乐观版本号作为**写入基准 `expectedRevision`**。
  - **写入基准只随显式动作更新**：`Refresh()`（每次编辑、预览刷新、点应用前刷新、右栏「刷新」只读按钮）只读视图，**绝不更新写入基准**；只有初始加载、显式重新加载/「放弃更改」（`ReloadSaved()`）、显式恢复/重建状态以及本实例自己完成 `Apply`/`Recover` 才更新写入基准，且与读出的 `SavedConfig` 在同一次互斥锁内成对读取。因此 B 先编辑、A 提交后，B 无论刷新多少次视图再点应用都会被 `ConcurrentModified` 拒绝（弹窗提示重新加载，0 环境写入）；B 点「重新加载」后才采用新基准。
  - **纯外部冲突也可从按钮触发**：当草稿未 dirty（`dirty == false`）且预览无待写差异行、但存在本应用接管变量被外部改动的可处理冲突时（`ActionableConflicts` 非空），「应用」按钮保持启用；点击走默认 `ConflictMode.Fail` 弹出「保留外部值 / 覆盖外部修改 / 取消」对话框，绝不静默覆盖。
- **失败、回滚与重启恢复**：
  - 写入前先把恢复快照和 `pending`（含 `preBatch`、`planned`、前次配置、`BackupName`）原子落盘（临时文件 + flush + 同卷原子 `File.Move` 替换；保证 `WriteAtomic` 抛错时原文件不变）。**纯配置保存（含已确认损坏 config 备份）也走同一套写前日志流程**，不存在绕过 `.corrupt` 备份直接覆盖的分支。阶段 A 失败则**零环境写入**。
  - **写前逐项复核（关闭采样到写入的同步竞态）**：Phase B 循环写每一项前立即重读该值并与该项 `preBatch` 比较；只要不相等（即使外部恰好把它改成了我们计划写入的目标值）就判定外部并发改动，**立即终止本批次**、不写该项、不保存新配置，并回滚本批次已写入的项、保留该项外部值。
  - **同步异常只回滚实际写过的项**：同步回滚仅遍历本进程本批次实际写成功的 `writtenNames`（绝不回滚未尝试项，因此即使第三方在未尝试项上写了恰好等于计划目标的值也不会被误恢复原值）。已写项的回滚再做一次 compare-and-restore：仅当前值仍等于我们写入目标（且不等于 `preBatch`）才恢复 `preBatch`，外部后续改动保留。
  - **持久恢复记录区分「仅计划」与「已登记尝试」（`pending.attemptedItems`）**：Phase A 落盘的 `pending` 初始 `attemptedItems` 为空；Phase B 对每一项**复核通过之后、实际 `ApplyEnvValue` 写之前**，先把该项加入 `pending.attemptedItems` 并原子持久化 `state.json`（若该次日志持久化失败则立即中止且按 `WriteAtomic` 契约磁盘仍是上一版不含该项的记录），然后才写环境。全部成功时清除整个 `pending`。
  - **「立即恢复」只按持久 `attemptedItems` 处理**：`RecoverPending()` 的候选集合是 `pending.attemptedItems` 而不是全量 `planned`（并在 `LoadJournal` 严格校验每项都属于四个受管变量且存在于 `planned`/`preBatch`，否则按损坏日志拒绝恢复）。因此即使同步回滚失败或清理日志失败留下恢复记录，**本进程从未尝试的项永远不会被恢复或删除**——哪怕第三方恰在该项上写入了与 `planned` 相同的目标值（它不在 `attemptedItems` 中，恢复直接跳过）。启动绝不自动恢复，必须由用户点「立即恢复」。
  - **残余单项登记后/实写前窗口（如实说明）**：不可消除的极小歧义仅缩小到**单个已被持久登记进 `attemptedItems`、但 `ApplyEnvValue` 尚未真正生效**的项（例如登记落盘成功与写注册表之间崩溃，或写入调用本身失败但第三方恰在该微小时刻把该项写成了与目标完全相同 `planned` 的值）。对该项恢复仍做 compare-and-restore（值不等同 `planned` 的一律视为外部改动保留），未登记项则完全无此风险。
  - 若回滚本身失败或进程中途退出：`state.json` 保留完整 `pending` 恢复信息；启动只读并顶部警告，「立即恢复」幂等可重试；普通应用被阻止直到恢复完成。失败后的「重试应用」按钮可直接重试。正式写环境后**最多批量通知一次** `WM_SETTINGCHANGE`（零环境变更/幂等收尾不广播）。
  - 不承诺跨 4 个注册表值的操作系统级原子事务或跨进程严格 CAS，承诺的是持久化恢复记录、同步竞态防护、只回滚实写项与可验证的手动恢复。
- **损坏处理**：`config.json` 或 `state.json`（含 DPAPI 校验失败/篡改）损坏时启动给出醒目提示且不自动覆盖。损坏 `config.json` 在未经确认时不应用（不写配置也不写日志）；确认应用后先把原文件改名备份为 `.corrupt-时间.bak` 再写新配置，失败时把 `.bak` 移回原位恢复字节一致（含 Move 已成功后抛错场景），回滚移回也失败则保留 `.bak` 与 `pending`，可在重启后点「立即恢复」还原原字节。
  - **`BackupName` 防路径穿越**：恢复记录中的 `pending.backupName` 必须是符合本程序生成模式的纯文件名 `config.json.corrupt-<14位数字>-<6位小写hex>.bak`（不含 `/`、`\`、`:`，非目录路径），且完整路径校验位于数据目录内；任何篡改/损坏的非法 `backupName` 直接导致 `state.json` 按损坏处理（拒绝加载和恢复），绝不移动或删除目录外无关文件。
  - 损坏 `state.json` 期间禁止应用启停，必须经用户显式确认「备份损坏状态文件…」将其重命名保留后才解除阻止，全过程不修改环境变量。

## 数据位置与隔离验证开关

| 数据 | 默认位置 |
| --- | --- |
| 新版配置 | `%LOCALAPPDATA%\ProxyEnv2\config.json`（凭据 DPAPI） |
| 快照与恢复日志 | `%LOCALAPPDATA%\ProxyEnv2\state.json`（值均 DPAPI） |
| 环境变量 | `HKCU\Environment` 下 4 个变量（仅显式应用或托盘已保存配置启停才写） |
| 开机自启（生产） | `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 的 `ProxyEnv2`（`REG_SZ`；默认关闭，仅显式切换才写/删） |
| 开机自启（合法隔离模式） | `HKCU\Software\ProxyEnv2.IsolatedTests\<实例id>\Run` 的 `ProxyEnv2`（同值名；`<实例id>` 为隔离 `EnvSubKey` 在 `Software\ProxyEnv2.IsolatedTests\` 下的第一段目录名，`Run` 与该实例 `Environment` 子键平级） |

供自动化/人工安全验证使用的**进程级**环境变量（正常双击运行时两者都不设置）——**严格 fail-closed**：

- **仅当两者都未设置（或全空白）才是生产模式**：`HKCU\Environment` + `%LOCALAPPDATA%\ProxyEnv2\`。
- **隔离模式必须成对且同时合法**：
  1. `PROXYENV2_DATA_DIR` 与 `PROXYENV2_ENV_KEY` **必须同时设置**（只设任一个即判为配置错误，绝不用真实 `Environment` 或正式数据目录兜底）。
  2. `PROXYENV2_ENV_KEY` 必须位于专用命名空间 `Software\ProxyEnv2.IsolatedTests\` 下的具体子键（如 `Software\ProxyEnv2.IsolatedTests\MyRun\Environment`），**拒绝** `Environment`、其他命名空间、`..`/`.`/空段。
  3. `PROXYENV2_DATA_DIR` 必须是可信临时根下专用隔离目录 `<Path.GetTempPath()>\ProxyEnv2.IsolatedTests\` 的**单级直接子目录**（如 `...\ProxyEnv2.IsolatedTests\MyRun1`；禁止直接放在临时根或任意别处目录、禁止多层嵌套在 `isoRoot` 之外），并满足：
     - **路径段严格无别名**：拒绝正斜杠 `/`、`~`（8.3 短名）、`:`（盘符外冒号/ADS 流）、`..`、`.`、空段（连续双反斜杠）、以 `.` 或空格结尾的段；对已存在目录再用 Win32 `GetLongPathNameW` 展开核对，且规范化后的父目录必须等于专用隔离根。
     - **全链非链接**：从盘符根到目标叶目录逐层检查所有已存在祖先组件（含专用隔离根本身与叶目录），只要任一是 `ReparsePoint`（符号链接、junction 等）即拒绝——因此「中间 junction + 不存在的叶目录」「隔离根本身是 junction」等全部拒绝。
     - **目录内无链接/多硬链接**：若目标目录已存在，其中任何文件/子项是 reparse 链接或文件硬链接数 `> 1` 也拒绝（防既有测试目录里的 `config.json`/`state.json` 链接到外部文件）。
     - **运行期文件层兜底**：`PhysicalFileStore` 在 `ReadAllText`/`WriteAtomic`/`Move`/`Delete` 及 `WriteAtomic` 的目录创建前后均通过 `FileSafety` 重新校验目标文件非 reparse、非多重硬链接（句柄 `NumberOfLinks` 检查）且目录与上级非 reparse，链接在验证后被替换也无法被跟随读写。
- 合法隔离模式：窗口标题和徽标显示「隔离验证」，使用**空广播器**（不发真实 `WM_SETTINGCHANGE`），绝不触碰真实 `HKCU\Environment`；自启读写也只落在与隔离 `EnvSubKey` 同实例根下派生的隔离 `Run` 子键（`StartupRegistration.ResolveIsolatedRunSubKey` 校验拒绝 `Environment` 自身、嵌套包含关系、`.`/`..`/尾部空格或点段、控制字符、`/`/`:`），绝不写真实 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`。
- 隔离模式下的托盘开关：默认 `PROXYENV2_VERIFY_TRAY` 未设或为其他值时 `IsTrayFeatureEnabled` 为 `false`（无托盘图标、单实例不启用、关窗即退出，`--startup` 也不隐藏窗口，保持旧隔离测试行为）；设为 `1` 且隔离参数合法时才启用托盘及对应自启隐藏/关窗到托盘/单实例逻辑，自启仍只写上述隔离 Run 子键。
- **误设 fail-closed 锁定**：配置无效时 `ConfigurationError` 非空，引擎组合根使用 `LockedEnvironmentStore` / `LockedFileStore`（读取返回空且不触盘/注册表、写入/移动/删除一律抛错）。窗口徽标显示 **「参数错误 · 已锁定」**、标题显示「参数已锁定」，顶部红色 InfoBar 显示具体可读原因，「应用」「放弃更改」「测试连接」「立即恢复」「备份损坏状态」全部禁用，不创建任何目录或文件、不碰真实环境变量。

## 测试连接（真实联网）

- **只读草稿，不改任何持久状态**：点击瞬间对当前表单调用 `Draft()` 生成不可变快照（不读 `saved` 已保存配置、不读 `HKCU\Environment` 系统现值）。只测试**草稿中已启用**的通道（总开关草稿开启且对应 HTTP/SOCKS 通道开关开启）；HTTP/HTTPS 与 SOCKS 在底部有**各自独立的结果行**显示「通过 · X ms」或脱敏失败说明（未启用通道的结果行折叠不显示）。
- **绝不触发副作用与回退**：测试不调用 `Apply`/`Save`、不写注册表或 `config.json`/`state.json`、不发 `WM_SETTINGCHANGE` 广播，代理连接失败**绝不回退直连**。仅用户显式点击按钮时才发起网络连接；正常或隔离启动、`Refresh` 预览、保存、应用均不联网。
- **异步、超时与取消**：
  - 总超时默认 **8 秒**（沿用旧版 `src-tauri/src/test.rs` 惯例），两通道并发测试互不阻塞 UI 线程。
  - 运行中按钮变为 **「取消测试」**（再次点击即取消）；**编辑任一草稿字段、放弃更改、点击应用、启动新测试或关闭窗口**都会取消当前测试（`CancellationTokenSource` + 代次 `testGeneration` 校验），被取消或被取代的任务不会回写覆盖新结果；界面区分 **超时** 与 **已取消**。
- **固定目标与成功判定**：
  - 生产固定目标复用旧版惯例 **`https://www.gstatic.com/generate_204`**，预期 **HTTP 204**。
  - 明确禁止重定向跟随（`AllowAutoRedirect=false`、禁止跟随二次跳转，3xx 报「目标返回重定向（未跟随）」防止逃出固定端点）；其它非预期状态码报目标响应异常（例如目标 403 与代理 407 区分）。
  - **不经绕过列表**：HTTP 代理用显式 `WebProxy`（`BypassList` 空、`BypassOnLocal=false`），SOCKS 直接用代理地址建连，完全不受 `NO_PROXY` 或系统代理绕过规则影响。
  - **凭据安全**：`draft.Auth` 为 false 时 HTTP `WebProxy.Credentials=null`（不发送 Windows 默认凭据、不 preemptively 发源站 `Authorization`、不带 Cookie）；为 true 时按原有 `Username`/`Password` 语义传入 `NetworkCredential`（HTTP）或 RFC 1929 UTF-8 字节（SOCKS）。界面和结果只输出固定中文类别说明与状态码/延迟，绝不显示或记录原始异常文本、认证头或密码。
  - **SOCKS 认证方法严格协商**：只向代理提供草稿所选的一种方法（`Auth=true` 仅提供 `0x02` 用户名密码，`Auth=false` 仅提供 `0x00` 无认证），并**严格校验代理返回所选的方法字节必须等于本端提供的方法字节**——即使表单保留已保存的非空用户名/密码，`Auth=false` 收到 `0x02` 也立即以认证失败拒绝并关闭连接，**绝不发送用户名/密码字节**；`Auth=true` 收到 `0x00` 同样拒绝（不静默降级为无认证连接）。RFC 1929 认证回复还校验版本字节必须为 `0x01`（否则判协议异常），只有版本 `0x01` 且状态 `0x00` 才进入隧道。
- **协议与 TLS**：
  - **HTTP/HTTPS 通道**：`SocketsHttpHandler` + `WebProxy`，HTTPS 目标经 HTTP `CONNECT` 隧道（Basic 407 挑战/重试由平台处理；407 映射为「认证失败」）。
  - **SOCKS 通道**：内置最小标准 SOCKS5 客户端（仅 CONNECT，不做 BIND/UDP ASSOCIATE）。`socks5` 为**本地解析**（客户端解析域名后发送 IP ATYP 1/4 给代理）；`socks5h` 为**代理解析**（发送域名 ATYP 3 给代理解析，IP 字面量直接发 IP ATYP）。隧道建立后在其上跑 `SslStream` 与固定目标完成 TLS 握手并发送 HTTP/1.1 GET。
  - **SOCKS 隧道内 HTTP 响应最小语法检查**：TLS 严格不变，目标响应必须完整收齐 `\r\n\r\n` 标头结束空行（连接中途断开/截断缺少结束空行判 `ProtocolFailed`），且首行状态行满足 `HTTP/1.<数字> SP <三位状态码 100–599>[ SP 说明]` 且不含控制字符；只有语法合法后才核对状态码是否等于预期 204（格式合法但状态非预期判 `TargetFailed`，避免只收到含 `204` 的伪造/截断 token 误报通过）。HTTP 通道由 `HttpClient` 平台解析器做同等严格报文解析。
  - **平台 TLS 证书校验不跳过**：生产路径 `SslClientAuthenticationOptions` 不设置任何自定义回调、不设置自定义根证书策略（`CertificateChainPolicy=null`），完全由 Windows 平台证书链校验（不受信自签证书必报 `TLS 异常`）。
- **失败分类**：`ConnectFailed`（连接失败）、`AuthFailed`（认证失败）、`Timeout`（超时）、`TlsFailed`（TLS 证书/握手异常）、`ProtocolFailed`（SOCKS/HTTP 协议格式或版本异常）、`TargetFailed`（目标非预期状态码或目标响应中断/非预期断开）。
- **对外说明**：当通过代理向固定公开目标测试时，代理方能看见目标域名/连接地址（生产界面底部与设置对话框已明确告知固定 URL、仅用户点击时发起、不走绕过清单）。

### 隔离模式防止误发公网请求

- **生产模式**完全忽略 `PROXYENV2_LOOPBACK_TEST_FILE`，始终使用固定公网目标与平台证书校验（核心测试已验证）。
- **隔离模式默认禁用「测试连接」**（显示「防止误发公网请求」提示），避免隔离验证意外向公网发请求。
- 受约束的本机回环测试入口：设置进程级 `PROXYENV2_LOOPBACK_TEST_FILE` 指向位于 `<TEMP>\ProxyEnv2.IsolatedTests\` 内的 JSON（含 `targetUrl`、`caCertPath`、`expectedStatus`、`timeoutMs`）。解析器强制要求：
  - 配置文件与测试根证书文件都在 `<TEMP>\ProxyEnv2.IsolatedTests\` 内且非符号链接/硬链接文件；
  - `targetUrl` 必须是 **HTTPS 且 `Uri.IsLoopback`**（本机回环地址）；
  - **草稿代理地址也强制本机回环**：在回环夹具模式（`IsLoopbackFixture=true`）下，每个被测通道的代理主机必须是**本机回环 IP 字面量**（`IPAddress.IsLoopback`，含 IPv4 `127.0.0.0/8` 与 `::1`）或**精确的 `localhost`**（代码显式映射为常量 `127.0.0.1` 建连，**不走 DNS/hosts 解析**，避免 hosts/DNS 被指向别处；`foo.localhost` / `localhost.xxx` 等其他名称一律拒绝）。任何非回环 IP（公网、局域网 IP）或非精确名称按**通道独立返回友好错误**（「隔离回环测试仅允许本机回环代理地址…已阻止连接」），**在建立任何套接字/HTTP 客户端之前拦截、对该代理零网络连接**，其它回环代理通道照常继续测试。生产非夹具模式不受此代理回环限制。
  - 客户端用 `X509ChainPolicy` 的 **`CustomRootTrust`**（内存中只加载公开测试根证书）做真实 X509 证书链校验，**不跳过链校验、不使用放行回调、不修改用户或系统证书存储**；测试链策略同时设置 **`DisableCertificateDownloads = true`** 和 **`RevocationMode = NoCheck`**（禁止 AIA 证书/交叉证书下载与吊销网络查询，链校验完全离线）。且 `ProxyTester` 内部策略门禁拒绝把测试根 CA 与非回环公网目标组合。

## 开发构建与发布打包

前置环境：Windows x64 + **.NET 10 SDK**（已用 `10.0.405` 验证）。构建 2.0 不需要 Rust/Node/Python；无需管理员权限。图标资源已集中在 `src/ProxyEnv.App/Assets/`（`ProxyEnv.ico`、`ProxyEnv.png`、`ProxyEnv.TrayOn.ico`、`ProxyEnv.TrayOff.ico`），csproj 通过 `<ApplicationIcon>Assets\ProxyEnv.ico</ApplicationIcon>` 和 4 个 `<Content Include="Assets\..." CopyToOutputDirectory="PreserveNewest" />` 自动拷贝到输出目录的 `Assets\` 子目录（代码从 `AppContext.BaseDirectory\Assets\` 读取，不再使用旧的根目录 `Logo.png`）。

### 开发构建（隔离验证用输出目录 `dist/winui2`）

在仓库根目录 PowerShell 执行（无需关闭任何已有试用窗口，输出到 `dist/winui2`）：

```powershell
dotnet build .\src\ProxyEnv.App\ProxyEnv.App.csproj -c Release -o .\dist\winui2
```

可执行文件：`.\dist\winui2\ProxyEnv.App.exe`（自包含目录，拷贝使用须保留整个文件夹；已验证含 `App.xbf` / `MainWindow.xbf` / `ProxyEnv.App.pri`）。

> **不要用 `dotnet publish` 代替上面命令**：实测对本项目执行 `dotnet publish` 产出的目录会缺少 `App.xbf`、`MainWindow.xbf`、`ProxyEnv.App.pri`（XBF/PRI 编译资源只在 build 输出布局中齐全）。也不要在未完成编译的错误构建后直接复用输出目录。开发构建若担心并发占用默认 `obj`/`bin`，可加 `--artifacts-path <独立临时目录>` 隔离中间产物（`package-winui.ps1` 即采用此方式）。

### 发布便携 ZIP 打包（`scripts/package-winui.ps1`）

非交互命令（Windows 自带 `powershell` 5.1 与 `pwsh` 7 均可执行）：

```powershell
# 默认输出到 dist\winui2-release（gitignored）
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\package-winui.ps1

# 指定全新输出目录（例如独立 scratch 目录自查，不覆盖已有文件）
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\package-winui.ps1 -OutputRoot "$env:LOCALAPPDATA\Temp\proxyenv-pack-selfcheck"
```

脚本约定（仅一个可选参数 `-OutputRoot`）：

- **版本来源**：直接读取 csproj `<Version>`（必须为 `X.Y.Z`，当前 `2.0.0`），并以 `-p:Version=<该版本>` 传入构建；公开 Git 标签固定约定为 `v<主版本>.<次版本>`（`2.0.0` → **`v2.0`**，不是 `v2.0.0`），由发布流程人工保证。ZIP 命名为 `ProxyEnv-<Version>-win-x64.zip`，SHA256 文件为同名 `.zip.sha256`。
- **独立干净 MSBuild 暂存**：每次运行新建唯一 `OutputRoot\staging-<32位hex>` 目录，在其中调用 `dotnet build <csproj> -c Release --artifacts-path <staging>\artifacts -o <staging>\build -p:Version=$version -nr:false`——不修改 `src/ProxyEnv.App/bin`、`obj`，也不争用或覆盖 `dist/winui2`。
- **关键运行文件硬校验（缺失即报错退出）**：`ProxyEnv.App.exe`、`App.xbf`、`MainWindow.xbf`、`ProxyEnv.App.pri`、`ProxyEnv.App.deps.json`、`ProxyEnv.App.runtimeconfig.json`、`Microsoft.WindowsAppRuntime.dll`、`Microsoft.WinUI.dll`，以及 4 个 Logo 资源 `Assets\ProxyEnv.ico`、`Assets\ProxyEnv.TrayOn.ico`、`Assets\ProxyEnv.TrayOff.ico`、`Assets\ProxyEnv.png`；文件含符号链接/junction 重解析点也拒绝打包。
- **可重现 ZIP 与 SHA256**：把非 `.pdb` 文件复制到 staging 下的 `pkg\ProxyEnv\`，以 Ordinal 排序相对路径、`/` 分隔符、固定时间戳、`Optimal` 压缩创建 ZIP（ZIP 内顶层文件夹为 `ProxyEnv\`，即解压后入口为 `ProxyEnv\ProxyEnv.App.exe`），因此**同一 PowerShell/.NET 运行时对同一批输入文件重复打包得到完全相同的 ZIP 字节与 SHA256**（跨不同 .NET 运行时的 Deflate 压缩实现差异会导致压缩字节不同，请固定同一个 shell 运行时复现哈希）。`.sha256` 内容为 ASCII、无 BOM、LF 换行的 `<小写hash>  <zip文件名>\n`，可直接用于 `sha256sum -c` 或对照 `Get-FileHash`。
- **不覆盖与自清**：若目标 ZIP 或 `.sha256` 已存在，立即报错退出（退出码非 0）且不覆盖旧文件、不留下 staging；`finally` 中严格按「父目录等于 `OutputRoot` 且目录名匹配 `staging-<32位hex>`」校验后递归删除**本次自己创建的**暂存目录，成功与失败路径都不残留暂存文件。
- 脚本只做编译与打包，**不启动程序、不写注册表或环境变量、不做任何 Git 或网络发布操作**。

### 发布渠道与职责划分（单一责任渠道）

- **WinUI 2.x（`v2.0`）唯一发布渠道**：本地打包 → **本地人工与隔离验收通过并由主会话/维护者放行** → 维护者手工执行 `git push --atomic` + `gh release create`（见下）。GitHub Actions **不参与** 2.x 构建或 Release 创建。
- **`.github/workflows/release.yml` 职责**：
  - 仅保留历史 **1.x Tauri** 标签发布：`push` 的 `tags` 过滤只写 `v1.*`（不命中 `v2.0`、`v2.0.0` 或分支名）；`workflow_dispatch` 要求必填 `tag` 输入，job 条件 `startsWith(inputs.tag, 'v1.')` 加 bash 严格正则 `^v1\.[0-9]+\.[0-9]+$` 双重限制，且 `actions/checkout@v4` 的 `ref` 固定为该标签。
  - 构建与发布步骤保留历史原样：Rust stable MSVC、`touch src-tauri/src/main.rs`、`cargo build --release --manifest-path src-tauri/Cargo.toml`、`softprops/action-gh-release@v2` 上传旧单文件 `src-tauri/target/release/ProxyEnv.exe`（`name: Windows Proxy Env <tag>`、`body_path: changelog.md`）。
  - 因此推送 `v2.0` 标签**不会启动旧 Tauri 构建、不会向 v2.0 上传 Tauri 的 `ProxyEnv.exe`、也不会由 Actions 抢先或重复创建 Release**。
- **防重复 Release**：发布前先只读确认远端不存在 `v2.0` Release（`gh release view` 应返回 Not Found）；创建命令使用 `gh release create`（**不带 `--clobber`**，也不调用 `release edit`/`upload --clobber`），已存在同名 Release 时 `gh` 会失败退出。发布说明用独立的 `release-notes/v2.0.md`（避免把 `changelog.md` 全部历史塞进 Release 正文；完整历史仍在 `changelog.md` 保留）。

本地验收放行后的非交互命令（**未验收前不要执行**）：

```powershell
# 0. 确认源码 <Version>2.0.0</Version> 及 2.0 代码已提交、ZIP 已打包且本地验收通过；
#    确认 v2.0 Release 不存在（期望返回 Not Found / exit 1；若成功输出 Release 则说明已发布，必须停止）：
gh release view v2.0 --repo wiggins-kong/windows-proxy-env

# 1. 在验收通过的提交上创建带注释标签（公开标签精确为 v2.0）
git tag -a v2.0 -m "Windows Proxy Env v2.0"

# 2. 原子推送 main 与 v2.0 标签，保证标签与 main 指向同一已验收提交（v2.0 不触发 Actions）
git push --atomic origin HEAD:refs/heads/main refs/tags/v2.0

# 3. 创建唯一 Release 并上传自包含 ZIP 与 SHA256 文件（--verify-tag 强制要求远端标签已存在）
gh release create v2.0 `
  .\dist\winui2-release\ProxyEnv-2.0.0-win-x64.zip `
  .\dist\winui2-release\ProxyEnv-2.0.0-win-x64.zip.sha256 `
  --repo wiggins-kong/windows-proxy-env `
  --verify-tag --latest `
  --title "Windows Proxy Env v2.0" `
  --notes-file release-notes/v2.0.md
```

## 复验命令（全部隔离）

```powershell
# 1) Phase 1 配置/预览纯逻辑回归
dotnet run --file .\tests\ProxyEnv.Check.cs

# 2) Phase 2 核心与适配器隔离测试（内存隔离存储 + 隔离 HKCU 子键 + 临时目录 + 真实 DPAPI）
dotnet run --file .\tests\ProxyEnv.Phase2.Check.cs

# 3) Phase 1.5/2 真实窗口端到端隔离回归（环境、配置、冲突、并发、640 DIP 最小高度）
pwsh -NoProfile -ExecutionPolicy Bypass -File .\tests\Verify-UiIsolated.ps1

# 4) 连接测试核心隔离套件（全部 127.0.0.1 loopback 代理与 HTTPS 目标，合成凭据，不发公网）
dotnet run --file .\tests\ProxyEnv.Tester.Check.cs

# 5) 连接测试真实 WinUI 窗口隔离验证（进程级 loopback 夹具 + UIA 驱动草稿测试 + 截图）
#    证明读取草稿而非保存/系统值、分通道结果、SOCKS5/SOCKS5h、认证成败、取消与零配置/环境副作用。
pwsh -NoProfile -ExecutionPolicy Bypass -File .\tests\Verify-UiConnectionTest.ps1

# 6) 开机自启注册层隔离测试（只写 HKCU\Software\ProxyEnv2.IsolatedTests 下实例专属键与派生 Run 子键；
#    前后快照比对真实 HKCU\...\Run 值/类型完全不变，验证命令格式、<=260 长度上限、SetEnabled(false) 只删 ProxyEnv2、无效参数锁定等）
dotnet run --file .\tests\ProxyEnv.Startup.Check.cs

# 7) 托盘底层 Win32 组件测试（TrayIcon.cs：图标注册/状态切换/tooltip/原生菜单项/子类化回调/释放清理）
dotnet run --file .\tests\TrayIcon.Check.cs

# 8) 托盘 + 自启 + --startup + 关窗到托盘 + 单实例 真实桌面隔离端到端验证
#    前提：pwsh（PowerShell 7+，不支持 Windows PowerShell 5.1）、交互式桌面串行时段，且当前无其它 ProxyEnv / ProxyEnv.App 进程在跑。
#    完整非交互命令形式：
pwsh -NoProfile -ExecutionPolicy Bypass -File .\tests\Verify-UiTray.ps1 -ExePath "<候选或构建的 ProxyEnv.App.exe>" -OutputDir "<证据目录>"
#    参数默认值（不传参数时等价于不带 -ExePath/-OutputDir 运行）：
#      -ExePath          默认 dist\winui2\ProxyEnv.App.exe（相对仓库根目录解析）
#      -OutputDir        默认 dist\winui2-proof（相对仓库根目录解析）
#      -AutoStartToggleId 默认 "AutoStart"
#      -StartupTimeoutSec 默认 45
#    脚本仅对自己的子进程设置成对隔离 PROXYENV2_DATA_DIR / PROXYENV2_ENV_KEY 与 PROXYENV2_VERIFY_TRAY=1；
#    真实 HKCU\Environment、真实 Run 键及真实 Run\ProxyEnv2 在运行前后做哈希比对确保未变。
```

`Verify-UiTray.ps1` 触发方式与清理边界（脚本实测契约）：

- **零物理鼠标坐标**：全程不移动/点击真实鼠标。通过 `PostMessage` 向主窗口 HWND 发送 `TrayIcon` 回调消息（`RegisterWindowMessage("ProxyEnv.TrayIcon.Callback")`，右键菜单用 `WM_CONTEXTMENU`（`0x007B`，锚定图标矩形）或 `WM_RBUTTONUP`（`0x0205`），左键用 `WM_LBUTTONUP`（`0x0202`）），触发程序真实弹出的 `#32768` 原生菜单。
- **菜单与命令校验**：用 Win32 `MN_GETHMENU` 取得菜单句柄，配合 `GetMenuItemID` / `GetMenuStringW` / `GetMenuState(MF_GRAYED)` 校验真实菜单项（`1001` 打开设置、`1002` 启用代理|停用代理、`1003` 退出）及置灰态；对选中命令先用定向 `PostMessage` `ESC` 关闭菜单，再 `PostMessage` `WM_COMMAND`（`1001`/`1002`/`1003`）到主窗口 HWND（走 `TrayIcon` 子类同一 `ExecuteCommand` 与 `canToggle` 门禁）。
- **托盘身份判定**：托盘图标存在/释放用 `Shell_NotifyIconGetRect(hWnd, uID=1, guidItem=Guid.Empty)`（按 HWND + uID 身份精确判定）；UIA `NotifyItemIcon` 仅辅助证明桌面图标存在（不精确匹配 tooltip 文本）。
- **前置互斥与清理边界**：
  - 开跑前先检查进程列表：若已有 `ProxyEnv` 或 `ProxyEnv.App` 进程在跑则拒绝启动（**绝不杀已有进程**）。
  - 只结束本脚本启动且 **PID + StartTime 精确匹配**的进程；只删除注册表 `Software\ProxyEnv2.IsolatedTests\TrayUi.<guid>` 与 `TrayLegacy.<guid>` 两棵专属 GUID 子树，以及 `%TEMP%\ProxyEnv2.IsolatedTests\` 下其对应的 `TrayData-<guid>` / `TrayLegacyData-<guid>` 叶目录。
  - **绝不删除**共享父键 `Software\ProxyEnv2.IsolatedTests` 或共享临时根目录（即使为空也不删），也绝不要求桌面不存在其它 ProxyEnv 图标。

`Verify-UiTray.ps1` 覆盖要点（`tray-summary.json` 的 `checks` 共 **84 项**；实测对主会话候选包 `dist/v2-candidate-02/extracted/ProxyEnv/ProxyEnv.App.exe` 连续运行 2 次均 PASS、每次 84/84 `true` 且退出码 0，第二次使用自定义 `-OutputDir` 亦通过）：

1. **正常启动只读与托盘注册**：主窗口可见、真实桌面托盘图标注册到本 HWND 且桌面 UIA 可见；隔离环境变量保持预置哨兵值、未生成 `config.json`/`state.json`、隔离 Run 键不被启动流程创建；多次隐藏/恢复保持同一 `HWND`。
2. **开机自启开关隔离增删与异常自启值**：通过设置界面自启开关切换，仅在派生的隔离 Run 子键增删 `ProxyEnv2`（`REG_SZ`，精确 `"<exe>" --startup` 且总长 `<= 260`）；只删 `ProxyEnv2` 值、保留同键其它值与 Run 子键；超长过期自启值只读不改写且仍可正常关闭清理；全程真实 Run 键不变。
3. **关窗到托盘与恢复**：关闭主窗口只隐藏（`IsWindowVisible=false`、进程常驻、托盘图标仍在、环境不变、草稿保留），通过托盘原生菜单「打开设置」或左键回调恢复同一 `HWND`。
4. **托盘启停、单实例与零写保护**：菜单标签随已保存状态切换，启用应用已保存配置、停用恢复原快照且保留通道配置；未保存草稿 dirty、设置对话框打开时置灰忽略（零写）；无已保存配置时只恢复窗口提示不写环境；单实例二次无参启动唤起已有窗口并退出新进程、二次 `--startup` 退出新进程且不改变首实例显隐；外部删除或外部损坏 `config.json` 时托盘切换零写并保留原文件字节；隐藏状态启停失败时恢复同一窗口并显示未生效原因；`REG_DWORD` 非字符串导致启用失败时零环境/类型改动、零配置/快照字节改动、零日志写入；未保存配置不静默写环境。
5. **`--startup` 隐藏且不应用**：已保存配置 `Enabled=true` 时带 `--startup` 启动，进程常驻托盘而主窗口持续隐藏；隔离环境保持预置哨兵值、`config.json`/`state.json` 哈希不变；经托盘打开恢复同一窗口后仍只读。
6. **显式退出释放与旧隔离兼容**：托盘「退出」（含隐藏态退出）在超时内以退出码 0 退出、销毁窗口、释放托盘图标，不改环境、自启或配置；未设 `PROXYENV2_VERIFY_TRAY` 的旧隔离模式同一隔离键/目录可同时开两个可见窗口、无托盘图标、`--startup` 也不隐藏窗口、`CloseMainWindow` 正常退出进程。结尾还校验测试自建隔离注册表子树与数据目录已清理、所有被测进程退出且无托盘图标残留，以及真实 `HKCU\Environment`（含键 WriteTime）、真实 Run（含 WriteTime 与 `ProxyEnv2`）完全未变。

各脚本将证据写入 gitignored 的 `dist/winui2-proof/`（`Verify-UiTray.ps1` 可用 `-OutputDir` 指定别处）：

- Phase 2 环境/配置 UI 证据：`01-startup-readonly.png`、`02-applied-auth-and-current.png`、`03-restart-restored.png`、`04-external-change-masked-warning.png`、`summary.json`。
- 连接测试 UI 证据：`conn-01-draft-closed-port-fails.png`（草稿改为关闭端口未应用，保存配置与环境仍是可用端口，测试失败）、`conn-02-both-pass-with-auth.png`（HTTP/SOCKS 双通道带认证分别通过）、`conn-03-http-pass-socks-fail.png`（HTTP 通过而 SOCKS 失败的分通道独立结果）、`conn-test-summary.json`（另在脚本中验证回环夹具下非回环草稿代理被拦截而回环通道继续，以及 660/640 与既有窗口回归）。
- 托盘/自启隔离验证证据：`tray-summary.json`（`checks` 字典 84 项须全部 `true`，任一项非 true 或主流程异常均以非零码退出；`observations` 只记录脱敏/测试内数据）与 3 张 PrintWindow 截图：`tray-01-startup-readonly.png`、`tray-02-native-menu.png`、`tray-03-failure-restored-no-write.png`。

所有 UI 验证脚本只用 `PrintWindow`（或对自有窗口按 PID 校验后）截屏，不移动任何已有窗口，若有任何检查失败均以非零码退出。连接测试夹具仅绑定 `127.0.0.1` 动态端口，只代理转发到夹具自身的目标监听端口；CA 与服务器证书只在内存/临时用户 CNG 句柄使用并随 `Dispose` 释放，验收结束清理临时文件。真实窗口端到端验证（#3、#5、#8 等）需在交互式桌面串行时段由主会话统一排队调度执行（其中 #8 开跑前要求无其它 ProxyEnv 进程）。

### 手动安全试用（隔离键 + 临时目录）

```powershell
$nsKey = "Software\ProxyEnv2.IsolatedTests\Manual." + [guid]::NewGuid().ToString("N")
$key = "$nsKey\Environment"
$isoRoot = Join-Path ([System.IO.Path]::GetTempPath()) "ProxyEnv2.IsolatedTests"
$dir = Join-Path $isoRoot ("ManualRun-" + [guid]::NewGuid().ToString("N"))
$psi = [System.Diagnostics.ProcessStartInfo]::new((Resolve-Path ".\dist\winui2\ProxyEnv.App.exe").Path)
$psi.UseShellExecute = $false
$psi.Environment["PROXYENV2_ENV_KEY"] = $key
$psi.Environment["PROXYENV2_DATA_DIR"] = $dir
# 可选：若要试用托盘 / 关窗到托盘 / 自启到托盘行为，取消下一行注释（不写真实 Run，自启只写派生隔离 Run 子键）：
# $psi.Environment["PROXYENV2_VERIFY_TRAY"] = "1"
$p = [System.Diagnostics.Process]::Start($psi)
# 试用结束后（只删本次专属键与专属子目录，不动共享命名空间或隔离根下其他测试）：
# 注意：开启 PROXYENV2_VERIFY_TRAY=1 时 $p.CloseMainWindow() 只会把窗口隐藏到托盘、不会退出进程！
# 请在托盘菜单点「退出」，或对确认仍属本次启动的 $p 调 $p.Kill() 并 $p.WaitForExit() 确认退出后再清理。
# $p.Refresh()
# if (-not $p.HasExited) { $p.Kill(); $p.WaitForExit() }
# 派生的隔离 Run 子键位于 $nsKey\Run，$nsKey 整棵子树删除可同时清理 Environment 与 Run（只限本实例专属键）：
# [Microsoft.Win32.Registry]::CurrentUser.DeleteSubKeyTree($nsKey, $false)
# Remove-Item $dir -Recurse -Force -ErrorAction SilentlyContinue
```

## 已知限制

- 生产固定测试目标为 `https://www.gstatic.com/generate_204`（不可自定义），SOCKS 客户端仅实现测试所需的 CONNECT 与可选用户名密码认证（不含 BIND / UDP ASSOCIATE）；测试会把目标域名交给代理，且不走 `NO_PROXY` 绕行。
- 托盘「退出」与关窗到托盘只影响程序自身运行状态，**不会替你清除已经写入的代理环境变量**；要恢复环境变量请在窗口或托盘先「停用代理」（恢复到本应用接管前快照）再退出。
- 开机自启不会自动跟随便携目录移动：移动/重命名目录后需要在设置里先关闭再开启一次刷新路径；Windows Run 整行 260 字符上限要求解压到较短路径；直接删除整个便携目录不会自动清理 Run 中残留的 `ProxyEnv2` 值（残留项不会启动代理，重新运行程序后关闭一次自启或手动删除即可清理）。自启也不读取或关闭旧版 1.x 的 `Run\ProxyEnv`。
- 认证 URL 写入用户环境后仍是明文供同用户进程读取（界面已提示）；DPAPI 仅防静态明文落盘，不能防御同用户下恶意进程解密或读取。
- 地址框沿用 Phase 1 校验（域名 / IPv4），不支持在地址框直接输入 IPv6 字面量（`NO_PROXY` 支持含 `::` 的条目）。
- 首次启用/更新遇到 `REG_DWORD` 等非字符串类型仍整批拒绝（需外部先调类型或改用「应用停用」保留该外部值、恢复其余自有变量）。
- 注册表写非跨进程原子 CAS：同步批次逐项复核、只回滚实写项，持久恢复只针对写前已登记的 `attemptedItems`（未尝试项永不恢复）；残余歧义仅限「已登记进 `attemptedItems` 但实写未生效」的单项微窗口内第三方恰好写入与目标完全相同值的情形（仍受 compare-and-restore 约束，启动不自动恢复）。
- 回滚为尽力而为的 compare-and-restore，不做多键原子事务承诺；回滚未完成时保留恢复日志并要求手动「立即恢复」。
- 发布包未做代码签名，首次运行可能触发 SmartScreen 提示；不同 PowerShell/.NET 运行时的 Deflate 压缩实现不同，跨运行时重新打包 ZIP 的 SHA256 不保证字节级一致（同一运行时、相同输入文件则可重现）。
- 认证 URL 写入用户环境后仍是明文供同用户进程读取（界面已提示）；DPAPI 仅防静态明文落盘。
- 地址框沿用 Phase 1 校验（域名 / IPv4），不支持在地址框直接输入 IPv6 字面量（`NO_PROXY` 支持含 `::` 的条目）。
- 首次启用/更新遇到 `REG_DWORD` 等非字符串类型仍整批拒绝（需外部先调类型或改用「应用停用」保留该外部值、恢复其余自有变量）。
- 注册表写非跨进程原子 CAS：同步批次逐项复核、只回滚实写项，持久恢复只针对写前已登记的 `attemptedItems`（未尝试项永不恢复）；残余歧义仅限「已登记进 `attemptedItems` 但实写未生效」的单项微窗口内第三方恰好写入与目标完全相同值的情形（仍受 compare-and-restore 约束，启动不自动恢复）。
- 回滚为尽力而为的 compare-and-restore，不做多键原子事务承诺；回滚未完成时保留恢复日志并要求手动「立即恢复」。
