# ProxyEnv Rust + GPUI Kit 重构契约（所有代理必读）

本文件由主会话冻结。目标是交付 **单文件 Windows x64 绿色版 `ProxyEnv.exe`**（Rust + GPUI Kit），跳过独立验证版，直接重构正式应用并保留 v2.0 全部行为与数据兼容。

## 0. 绝对红线（违反即验收不通过）

1. **禁止再委派**：你是执行/验收代理，不得创建任何子会话、子代理或向其他会话派活。不得直接联系用户。
2. **禁止修改 Git 历史/远端**：不得执行 `git commit`、`git push`、`git checkout`、`git reset`、`git stash`、`git clean`、`git tag`。旧源码保留在 `src/`（WinUI C#）、`src-tauri/`（1.x Tauri）供阅读参考，**只读，绝不修改或删除**。
3. **禁止修改共享清单与入口**：不得修改任何 `Cargo.toml`、`Cargo.lock`、`build.rs`、`crates/*/src/lib.rs`、`crates/proxyenv-app/src/main.rs`、`.rc`/`.manifest`、`crates/CONTRACT.md`。若发现缺依赖/feature 或签名确实无法对接，**不要自行改**，在报告中写明交给主会话处理。
4. **保护用户真实环境**：
   - 单元/集成测试**严禁**写真实 `HKCU\Environment`（`HTTP_PROXY/HTTPS_PROXY/ALL_PROXY/NO_PROXY`）、真实 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 下的 `ProxyEnv2`/`ProxyEnv`，也严禁写真实 `%LOCALAPPDATA%\ProxyEnv2`！
   - 需要真实注册表/文件读写的测试必须使用隔离环境：
     - `PROXYENV2_DATA_DIR` = `<系统 TEMP>\ProxyEnv2.IsolatedTests\<唯一目录名>`（必须是 `ProxyEnv2.IsolatedTests` 直接下一级子目录，无 junction/symlink），例如 `C:\Users\wiggins\AppData\Local\Temp\ProxyEnv2.IsolatedTests\t1-<pid>-<rand>`。
     - `PROXYENV2_ENV_KEY` = `Software\ProxyEnv2.IsolatedTests\<同一标识>\Environment`（精确规则见 `PlatformAdapters.cs:362-450`）。
     - 测试结束（含 panic，用 RAII Drop guard）删除自建的注册表子树（只删 `Software\ProxyEnv2.IsolatedTests\<自己的标识>` 子树）与临时数据目录。
5. **桌面独占规则（UIA 测试与可见窗口检查）**：
   - 在 Wave A / Wave B 阶段，**禁止启动可见 GUI 窗口、禁止运行任何 UIA 桌面脚本**（防抢焦点、防干扰其他并行任务与用户）。只允许 `cargo check` / `cargo test`（无头、内存、不可见窗口消息测试）。
   - 需要真实桌面/可见窗口验收的阶段由主会话统一安排**串行桌面窗口**；窗口内不得有第二个桌面测试并行。每次桌面测试前后对真实 `HKCU\Environment` 和真实 `Run`（`ProxyEnv2`/`ProxyEnv`）做快照对比，确保完全一致。

## 1. 本机工具链与构建环境（已实测）

- Rust：`1.100.0` `stable-x86_64-pc-windows-msvc`（cargo 在 `%USERPROFILE%\.cargo\bin`，默认不在非交互 PowerShell 的 PATH 中）。
- 便携 CMake：`%LOCALAPPDATA%\Programs\CMake\bin\cmake.exe`（3.31.12，主会话已安装到用户目录，无需管理员）。
- MSVC：VS 2022 Community，`C:\Program Files\Microsoft Visual Studio\2022\Community\VC\Tools\MSVC\14.44.35207\bin\Hostx64\x64`（`cl.exe`/`link.exe`）。
- `rc.exe`：`C:\Program Files (x86)\Windows Kits\10\bin\10.0.26100.0\x64\rc.exe`（`build.rs` 用 `embed-resource` 编译 `resources/proxyenv.rc` 嵌入 EXE 图标 1/2/3 与 VERSIONINFO；manifest 由 `gpui` 自带 `windows-manifest` 提供，已含 `asInvoker` 与 `PerMonitorV2`，**不要重复嵌 manifest**）。预热编译已完成（`target/core-dev` 与 `target/app-dev` 依赖全部编译链接通过，退出码 0）。
- **每次执行 cargo/cmake 的 shell 命令前都加 PATH 前缀**：
  ```powershell
  $env:PATH = "$env:USERPROFILE\.cargo\bin;$env:LOCALAPPDATA\Programs\CMake\bin;$env:PATH"
  ```
- **共享 target 缓存目录**（避免多人重复编译 400+ 个 GPUI 依赖、避免同时改 Cargo.lock）：
  - 改 `crates/proxyenv-core` 的任务（T1/T2/T3）：`$env:CARGO_TARGET_DIR = "D:\Repositories\wiggins-kong\windows-proxy-env\target\core-dev"`
  - 改 `crates/proxyenv-app` 的任务（T4/T5/T6）：`$env:CARGO_TARGET_DIR = "D:\Repositories\wiggins-kong\windows-proxy-env\target\app-dev"`
  - 如果另一个 agent 正在 `cargo` 构建，cargo 自带目录锁会自动等待；报错若是对方临时写了一半导致，稍等重试，**不要改对方文件**。
- 依赖预热编译已全部完成（退出码 0），共享 target 目录直接增量编译即可。
- **中文编码红线**：C# 源码与脚本均为 UTF-8。在 PowerShell 中查看含中文的文件必须加 `-Encoding utf8`（或直接用 Read 工具），否则默认 ANSI/GBK 会把中文读成乱码导致文案逐字不一致！运行 `dotnet` 前设置 `$OutputEncoding = [Text.Encoding]::UTF8; [Console]::OutputEncoding = [Text.Encoding]::UTF8` 与 `$env:DOTNET_CLI_TELEMETRY_OPTOUT = "1"`。本机 `dotnet` 为 10.0.405，基于文件的 C# 程序用 `dotnet run --file <绝对路径>`（脚本头 `#:include` 相对路径相对于该 `.cs` 文件所在目录解析，若把 `.cs` 放到 Temp 目录请改成绝对路径 `#:include D:\Repositories\...`）。
- **并行注册表清理红线**：多个任务会并发在 `HKCU\Software\ProxyEnv2.IsolatedTests\` 下建各自的子键。你的测试清理时**只删自己创建的唯一 `<instanceId>` 子树**（`DeleteSubKeyTree(ownInstanceKey, false)`），**绝不递归删除父键 `Software\ProxyEnv2.IsolatedTests`**，也不要删别的实例目录。需要注册表读写的测试若写隔离 Environment 值，用 `PROXYENV2_ENV_KEY = Software\ProxyEnv2.IsolatedTests\<唯一ID>\Environment`；仅纯内存 mock `EnvironmentStore` 的测试不碰注册表。
- `Mutex` / Rust 锁中毒：测试里若某线程 panic，`std::sync::Mutex` 会 poisoned；所有 `self.inner.lock()` / `self.expected_revision.lock()` 用 `.unwrap_or_else(|e| e.into_inner())` 或 `map_err` 处理，避免级联 panic。Win32 命名 Mutex 等待：`WAIT_OBJECT_0` 与 `WAIT_ABANDONED` 都算获得锁（必须配对 `ReleaseMutex`），`WAIT_TIMEOUT` 返回 Busy，其他错误按未获得锁处理并 `CloseHandle` 释放句柄（`Drop` 时 `CloseHandle`）。

## 2. 文件所有权矩阵（只写自己拥有的文件，一字不差）

| 任务 | 允许写入的文件（及对应私有子目录） | 禁止写入 |
|---|---|---|
| T1 平台/配置/自启 | `crates/proxyenv-core/src/config.rs`、`platform.rs`、`startup.rs`（及 `src/config/`、`src/platform/`、`src/startup/` 子模块）；`crates/proxyenv-core/tests/platform_*.rs` | 其余一切 |
| T2 引擎 | `crates/proxyenv-core/src/engine.rs`（及 `src/engine/` 子模块）；`crates/proxyenv-core/tests/engine_*.rs`（交叉对拍临时 C# 工程放系统 Temp 目录） | 其余一切 |
| T3 连接测试 | `crates/proxyenv-core/src/tester.rs`（及 `src/tester/` 子模块）；`crates/proxyenv-core/tests/tester_*.rs` | 其余一切 |
| T4 原生层 | `crates/proxyenv-app/src/native.rs`、`tray.rs`、`single_instance.rs`（及同名子目录）；`crates/proxyenv-app/tests/native_*.rs` | 其余一切（不碰 `controller.rs`/`ui.rs`/`lib.rs`） |
| T5 控制器 | `crates/proxyenv-app/src/controller.rs`（及 `src/controller/` 子模块，**可自由增改 `Controller` 结构体的非 `pub` 字段**）；`crates/proxyenv-app/tests/controller_*.rs` | `ui.rs` 及核心 `proxyenv-core` 文件 |
| T6 GPUI 界面 | `crates/proxyenv-app/src/ui.rs`（及 `src/ui/` 子模块）；`crates/proxyenv-app/tests/ui_*.rs` | `controller.rs`、`tray.rs` 等已实现文件 |
| T7 UIA 脚本 | 仅 `tests/gpui/**`（新建脚本与说明） | 原 `tests/*.ps1`、`.cs`、`src/`、`crates/` |
| 主会话 | 所有 `Cargo.toml`、`Cargo.lock`、`lib.rs`、`main.rs`、`build.rs`、`resources/`、集成、打包脚本、README 等 | — |

注：骨架中各文件里 `pub(crate)` 字段只是占位（例如 `ProxyEngine`、`RegistryEnvironmentStore`、`StartupRegistration`、`TrayIcon` 的 `pub(crate)` 字段），**所属 Owner 可自由修改/新增 `pub(crate)` 或私有字段**；冻结的只是 `pub` 类型名、`pub` 字段名与 `pub` 方法签名，不得删改/重命名 `pub` 签名。`Controller` 的方法签名和 `UiSnapshot`/`DialogView`/`UiEffect` 字段完全冻结（T5 实现、T6 并行按此消费）。

## 3. 核心跨语言兼容常量与数据格式（必须字节/语义级兼容 v2.0）

权威源码（只读参考，移植时逐行对照）：
- `src/ProxyEnv.App/ProxyConfig.cs`（74 行）
- `src/ProxyEnv.App/Core/EnvPrimitives.cs`（74 行）
- `src/ProxyEnv.App/Core/PlatformAdapters.cs`（468 行）
- `src/ProxyEnv.App/Core/StartupRegistration.cs`（171 行）
- `src/ProxyEnv.App/Core/ProxyEngine.cs`（1192 行）
- `src/ProxyEnv.App/Core/ProxyTester.cs`（635 行）
- `src/ProxyEnv.App/App.xaml.cs`、`MainWindow.xaml.cs`、`MainWindow.xaml`、`TrayIcon.cs`

### 3.1 路径与目录
- 生产数据目录：`%LOCALAPPDATA%\ProxyEnv2`（`config.json`、`state.json`、`config.json.corrupt-时间.bak` 均在其中）。
- 旧版 1.x `%APPDATA%\ProxyEnv`、`com.proxyenv.portable`：**绝不读取、迁移、覆盖、删除**。
- 隔离规则（`AppRuntimeOptions.Resolve`）严格按 `PlatformAdapters.cs:362-450`：
  - 两个环境变量同时空/未设置 → 生产模式（`is_isolated=false`，`env_sub_key="Environment"`，`configuration_error=None`）。
  - 只设一个 → `configuration_error`（fail-closed，`is_isolated=true`，数据目录指向 `ProxyEnv2-InvalidIsolationConfig-DoNotUse`，env key 指向 `InvalidConfig\Environment`，UI 显示锁定窗口，所有磁盘/注册表读写走 `Locked*` 不落地）。
  - 合法隔离：`env_sub_key` 必须在 `Software\ProxyEnv2.IsolatedTests\` 下（拒绝 `/`、`:`、空段、`.`、`..`）；`data_dir` 必须是无 `~`、无 `/` 的绝对路径，无 `.`/`..`/结尾点或空格/ADS `:` 段，规范化且展开 8.3 短名后必须是 `<TEMP>\ProxyEnv2.IsolatedTests` 的**直接单级子目录**，不能命中受保护目录列表，路径链无 reparse point，目录内无链接/硬链接项。所有错误文案与 `PlatformAdapters.cs` 逐字一致。

### 3.2 DPAPI 与文件安全
- DPAPI：`crypt32!CryptProtectData` / `CryptUnprotectData`，`dwFlags = CRYPTPROTECT_UI_FORBIDDEN (0x1)`，`pOptionalEntropy = NULL`，明文为 **UTF-8** 字节，密文转标准 **Base64** 字符串。用 `LocalFree` 释放 `pbData`，临时缓冲清零。解密失败返回 `Err`（不 panic）。
- 注册表读取：在目标 `HKCU` 子键下**按大小写不敏感查找真实存在的值名**（`GetValueNames` 匹配 `OrdinalIgnoreCase`），再按真实值名读取。`REG_SZ` → `EnvValueKind::String`；`REG_EXPAND_SZ` → `ExpandString` 且值是**未展开的原始字符串**（`DoNotExpandEnvironmentNames` / `RegQueryValueExW` 原始数据）；其他类型返回 `exists=true, value="", kind=Other, other_kind=Some("REG_DWORD"|"REG_QWORD"|"REG_BINARY"|"REG_MULTI_SZ"|"REG_NONE")`。写入时若已存在大小写不同的同名值，沿用原值名；`kind=Other` 拒绝写入。
- 广播：`HWND_BROADCAST (0xFFFF)`、`WM_SETTINGCHANGE (0x001A)`、`lParam="Environment"`、`SendMessageTimeoutW` + `SMTO_ABORTIFHUNG (0x0002)` + 5000ms，尽力而为忽略错误；隔离模式或锁定模式不广播。有实际环境写入且成功时才最多广播一次（细节严格跟 `ProxyEngine.cs`）。
- `PhysicalFileStore` / `FileSafety`：
  - 读：`read_to_string` 检查 `EnsureRegularUnlinkedFileOrMissing` 后读 UTF-8（若开头有 UTF-8 BOM `U+FEFF` 须剥离，与 .NET `File.ReadAllText(path, Encoding.UTF8)` 一致）。
  - 原子写：目标不存在或普通非链接非多硬链接文件、父目录非 reparse（自身与父级目录检查），先写 `path + "." + 32位hex + ".tmp"`（UTF-8 **无 BOM**，`FileMode.CreateNew` 等价，flush 到磁盘后关闭），再原子替换（`MoveFileExW(MOVEFILE_REPLACE_EXISTING)` 或等价），失败清理 `.tmp` 且保持原目标不变。
  - `FileSafety`：拒绝 reparse point 文件、目录当文件、`NumberOfLinks > 1` 硬链接；`has_reparse_point_in_chain` 从盘符根逐级检查每个已存在的祖先；`expand_long_path` 用 `GetLongPathNameW`；`has_linked_or_special_entries` 检查目录下所有项。
  - `LockedFileStore`：`exists` 返回 `false`，其余一律返回 `PermissionDenied` 错误（骨架已实现，T1 保留即可）。

### 3.3 命名内核对象（跨 C# / Rust 互斥与唤起，务必一致）
- 引擎命名 Mutex（`ProxyEngine.cs:128-131`）：
  `hashInput = uppercase_invariant(full_data_dir_without_trailing_sep) + "|" + uppercase_invariant(env_sub_key)`；
  `MutexName = "Local\\ProxyEnv2_" + 大写hex(SHA256(UTF8(hashInput)))[..24]`。
  - 用 Win32 `CreateMutexW` + `WaitForSingleObject(timeout_ms)`（默认 5000ms，`WAIT_TIMEOUT` → Busy，`WAIT_ABANDONED` 视为获得锁），`ReleaseMutex` + 进程退出 `CloseHandle`。不要用 Rust `std::sync::Mutex` 替代跨进程命名 Mutex（进程内 `gate` 锁仍需保留）。
- 单实例事件（`App.xaml.cs:88-95`）：
  `scope` = 生产 `"production"`；隔离 `"isolated|" + uppercase(fullDataDir.TrimEnd('\\')) + "|" + uppercase(envSubKey)`；
  `EventName = "Local\\ProxyEnv2.UI.Activate." + 大写hex(SHA256(UTF8(scope)))[..32]`。
  - Win32 `CreateEventW(NULL, FALSE /*auto-reset*/, FALSE, name)`，`GetLastError() == ERROR_ALREADY_EXISTS` → 非主实例。非主实例：手动启动调 `SetEvent` 成功则退出 0（失败则回落自开窗口）；`--startup`/`--silent` 直接退出 0（不 SetEvent、不隐藏已有窗口）。主实例监听线程收到信号通过 channel 发 `NativeEvent::ActivateExisting`。
- **对拍测试向量（已由 .NET PowerShell 实算，T2/T4 写死断言）**：
  - `dataDir = "C:\\Temp\\ProxyEnvVec"`, `envSubKey = "Software\\ProxyEnv2.IsolatedTests\\Vec\\Environment"`：
    - MutexName = `Local\ProxyEnv2_57785A4F4660FFE44DFABFC5`
    - EventName = `Local\ProxyEnv2.UI.Activate.306544AC121991DE8DC42D75A9F5786C`
  - 生产 scope `"production"` → EventName = `Local\ProxyEnv2.UI.Activate.AB8E18EF4EBEBEDDC0B3152CE9C9006E`

### 3.4 `config.json`（`ConfigDto`）
- JSON camelCase（读取大小写不敏感，写出 camelCase、UTF-8 无 BOM）。字段：
  `version`(默认 2)、`enabled`、`http`、`httpHost`、`httpPort`、`socks`、`scheme`、`reuse`、`socksHost`、`socksPort`、`bypass`、`auth`、`theme`、`authProtected`（可空）。
- `authProtected` = `Base64(DPAPI(UTF8('{"u":"<用户名>","p":"<密码>"}')))`（`CredentialsDto` 字段名小写 `u`、`p`）；仅当用户名或密码非空时写入，否则为 `null`。读取时用 `authProtected` 解密还原 `username/password`，并严格校验所有字符串字段非 null（细节按 `ProxyEngine.cs` `LoadConfig` 逐行核对：损坏判定、默认值、`version` 等）。密码/用户名不打印到 Debug/日志/异常。

### 3.5 `state.json`（`JournalDto`）— 极易踩坑处
- 字段：`version`(必须 ==1)、`revision`(i64 ≥0)、`owned`(bool)、`snapshot`(map，可空)、`lastWritten`(map，必填)、`pending`(可空对象)。camelCase，读取大小写不敏感。
- **`StoredValueDto.kind` 是整数：REG_SZ = `1`，REG_EXPAND_SZ = `2`（不是 0/1！）**，其他整数一律判损坏（`FormatException` 等价）。`exists`、`kind`、`protectedValue`（camelCase）：
  - `exists=false` 时：`protectedValue` 必须为 `null`，且仅在 `allowMissing=true` 的场景允许（`lastWritten` 不允许 missing，`snapshot` 和 `pending` 允许）。
  - `exists=true` 时：`protectedValue` 必须为非空 Base64 DPAPI 密文（解密 UTF-8 原始字符串值），解密失败即损坏。
- Map key 只允许 4 个规范变量名（大小写不敏感匹配后规范化为 `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY`/`NO_PROXY`，不认识的 key 判损坏）。
- `owned == false` 时 `lastWritten` 必须为空；`owned == true` 时 `snapshot` 必须存在且**恰好包含全部 4 个变量**（`requireAllFour=true`）。
- `pending` 非空时：`preBatch` 与 `planned` 的键集合必须完全相同；`attemptedItems` 非 null 且每一项都在规范名内且属于 `preBatch`/`planned`；`hadPreviousConfig=true` 时 `previousConfig` 必须存在且可解析（含 `authProtected` 可解密）；`backupName` 非 null 时必须匹配正则 `\Aconfig\.json\.corrupt-[0-9]{14}-[0-9a-f]{6}\.bak\z`（小写 6 位 hex）且位于 `dataDir` 直接内部。
- `state.json` 不存在 → `LoadedJournal.Empty`（`revision=0, owned=false, lastWritten={}, snapshot=None, pending=None`）。读取/校验任何一步失败 → `state_corrupted=true`，拒绝一切环境写入，UI 显示备份重建提示。
- 引擎其余算法（`ComputePlan` 的 `target_display`、恢复文案、`lastWritten`/`Owned`/`Snapshot` 更新规则、`ConflictToken` 精确匹配、`AttemptedItems` 门禁、外部修改保留、`pending` 预写日志与回滚/恢复、`Apply` 各 Status 优先级顺序与中文 `message`）**逐行按 `ProxyEngine.cs` 移植**。可以新增 `src/engine/*.rs` 私有子模块拆分代码。中文消息必须与 C# 字符串完全一致（UIA 脚本会断言 `"已变化"`、`"外部修改"`、`"保留"`、`"备份"` 等关键词）。

### 3.6 `StartupRegistration`（`StartupRegistration.cs`）
- 生产 Run 子键：`Software\Microsoft\Windows\CurrentVersion\Run`；值名 `ProxyEnv2`（`REG_SZ`），数据 `"<规范化 exe 路径>" --startup`（含双引号）。绝不读写/删除 `ProxyEnv`（1.x）。
- 隔离 Run 子键（`StartupRegistration.cs:112-136`）：`<IsolatedKeyPrefix><第一段实例名>\Run`（位于 Environment 键之外/兄弟级，且不与 envSubKey 互相前缀重叠）；值名仍为 `ProxyEnv2`。
- `executable_path` 校验：完整绝对路径、首尾无空格、非 `\\?\`/`\\.\` 前缀、不以 `/` 或 `\` 结尾、不含非法字符或控制字符、文件名以 `.exe` 结尾且不在宿主进程黑名单（`dotnet.exe`、`powershell.exe`、`pwsh.exe`、`cmd.exe` 等，见 `StartupRegistration.cs:16-21`）；生产模式还必须等于当前进程真实 exe（不区分大小写）——否则构造后锁定（`set_enabled` 返回错误 `"开机自启程序路径无效，未修改开机自启。"`，`read_enabled` 返回 `false` 不抛错，按 C# 行为核对：C# `runSubKey` 非 null 但 `command` 无效时 `lockMessage` 非空导致 `read_enabled` 仍读 Run 还是 false？——按 `StartupRegistration.cs:63-86` 逐行核对，`ReadEnabled` 只看 `runSubKey == null`）。
- `set_enabled(true)` 先检查 `command` 的 **UTF-16 码元数**（Rust `command.encode_utf16().count()`，不是字节数！）> 260 则返回 `Err("开机自启命令超过 Windows 的 260 字符限制，未写入。请将程序移动到较短的路径后再开启。")`，不写注册表；`set_enabled(false)` 不受 260 限制（用于清理超长残留项），只删 `ProxyEnv2` 值、不删 Run 子键。锁定状态写入返回 C# 中 `lockMessage` 对应中文错误。`read_enabled` 只要值存在且类型为 `REG_SZ`（字符串）即返回 `true`（即使路径过期/超长也读作 `true`）。

### 3.7 `ProxyTester`（`ProxyTester.cs`）
- 固定生产目标 `https://www.gstatic.com/generate_204`，预期 204，总超时 8 秒。**生产永不信任自定义 CA、永不用 loopback 配置文件**；TLS 使用 Windows 系统根证书（`rustls-native-certs` 加载系统根 + `ring` provider；不跳过证书校验、不跳过域名 SAN 校验）。
- 仅隔离模式（`options.is_isolated`）读取 `PROXYENV2_LOOPBACK_TEST_FILE`：路径必须在 `<TEMP>\ProxyEnv2.IsolatedTests` 内，防硬链接/reparse，JSON camelCase `targetUrl`、`caCertPath`（相对路径相对 cfg 文件目录解析）、`expectedStatus`（0→204，100..599）、`timeoutMs`（<=0→8000，否则 clamp 200..30000）；`targetUrl` 必须是本机回环 HTTPS（`127.0.0.1`/`localhost`/`::1`），CA 证书文件必须在隔离根内（DER，亦兼容 PEM），CA 仅用于隔离回环目标 TLS 校验。未配置/非法时的中文错误字符串按 `ProxyTester.cs:82-128` 逐字返回。隔离模式下若回环策略要求草稿代理地址也必须是本机回环（见脚本注释与 `TestOneAsync` 中 `TargetValidForPolicy`/代理地址策略），严格按 `ProxyTester.cs` 1:1 移植（请完整阅读 `ProxyTester.cs` 170–635 行再动手）。
- HTTP 通道：连接 HTTP 代理（含 Basic `Proxy-Authorization` 认证头，按 UTF-8 字节 Base64 编码用户名密码），发 `CONNECT host:port HTTP/1.1` 建立隧道，严格处理 407/非 200/协议错误（不得对 `407` 无限重试，认证失败归类 `AuthFailed`），然后在 TCP 上跑 TLS（`ServerName` = 目标域名）并发送最小 HTTPS `GET /generate_204 HTTP/1.1` 请求（`Host` 头正确，不带 `Connection` 多余重定向，不预先发 origin `Authorization`，收到响应头解析状态码判断预期 204；3xx 不跟随归 `TargetFailed`）。
- SOCKS 通道：最小 SOCKS5 `CONNECT`：greeting 声明 `0x00` 与（当 `auth=true` 时）`0x02` 方法，**严格校验服务端选择的方法字节**（选 `0x00` 但草稿要求认证的处理、`0xFF` 无可用方法、认证子协商版本/状态字节校验——参考 `ProxyTester.cs:500` 附近注释，绝不能在认证开启时静默退化为无认证）。认证失败 → `AuthFailed`。ATYP：`socks5` 本地解析域名（解析为 IPv4/IPv6 后传 ATYP=1/4，目标域名仍用于 TLS SNI），`socks5h` 传域名 ATYP=3 由代理解析。CONNECT 回复校验 ATYP/BND 格式与 REP 码（REP 映射到 `ConnectFailed`/`ProtocolFailed` 按 C# 对应关系）。随后在 SOCKS 隧道上做 TLS 与 HTTPS GET。
- 总超时与取消：整个单通道测试共享一个 deadline（默认 8000ms / 夹具 `timeout_ms`），连接、读、写、TLS 握手每一步都不得超出剩余 deadline；轮询 `TestCancellation.is_cancelled()`（socket 设置较短的读/写超时切片或 nonblocking 轮询以便及时响应取消，退出前确保线程收尾）。总超时到 → `Timeout`；用户取消 → `Cancelled`；并返回 C# 完全相同的 `Summary` 与 `LatencyMs`（`ChannelTestResult` 格式化字符串也在 `ProxyTester.cs` 中，逐行照搬）。
- `run` 内可用 `std::thread::scope` 让 HTTP 与 SOCKS 通道并行执行并按 `[Http, Socks]` 顺序收集结果（对应 C# `Task.WhenAll`）。

## 4. 原生层契约（T4 → T6 调用）

公开签名已冻结在 `native.rs`、`tray.rs`、`single_instance.rs`：

- 内嵌资源 ID（`resources/proxyenv.rc` 已定义，EXE 内嵌、**禁止从外部文件路径读图标**）：
  - `1` = `ProxyEnv.ico`（主图标，同时是 EXE 图标；`LoadImageW(GetModuleHandleW(NULL), MAKEINTRESOURCEW(1), IMAGE_ICON, ...)` 或 `LoadIconW`）
  - `2` = `ProxyEnv.TrayOn.ico`（青蓝彩色，启用态）
  - `3` = `ProxyEnv.TrayOff.ico`（灰色，停用态）
- `native.rs`：
  - `attach_window_hooks(hwnd, min_width_dip, min_height_dip, sender)`：`SetWindowSubclass`（最后安装的子类最先被调用，因此在窗口创建后安装会先于 GPUI 自己的 wndproc 收到 `WM_CLOSE`！子类内部转发用 `DefSubclassProc`）。处理 `WM_GETMINMAXINFO`（`ptMinTrackSize` = min width 380 DIP、min height `min(workAreaHeightDip, ceil(640*scale))` 按窗口 DPI 缩放像素），处理 `WM_CLOSE`（仅当 `set_close_to_tray(hwnd, true)` 开启时：`ShowWindow(SW_HIDE)` + 发送 `NativeEvent::HiddenToTray` + 返回 `LRESULT(0)`；否则交给 `DefSubclassProc` 让 GPUI 正常关闭退出），`WM_NCDESTROY` 安全释放状态。状态存于 `dwRefData` 指向的 `Box` 结构（指针只通过 `Box::into_raw`/`from_raw` 管理一次，严防双重释放或悬垂）。
  - `set_window_icon_from_resources(hwnd)`：用资源 ID 1 设置窗口 `WM_SETICON`（`ICON_SMALL` 16×16 按 DPI、`ICON_BIG` 32×32 按 DPI，`LR_SHARED`）。
  - `show_and_activate(hwnd)`：若最小化则 `SW_RESTORE`，`ShowWindow(SW_SHOW)` + `SetForegroundWindow`（必要时 `AttachThreadInput` 或先 `BringWindowToTop`）+ 激活窗口。
- **资源链接已改 `compile_for_everything`**：`build.rs` 用 `embed_resource::compile_for_everything(...)`，因此 `ProxyEnv.exe` 与 `cargo test` 测试二进制都内嵌资源图标 `1/2/3` 与 VERSIONINFO，`LoadImageW(GetModuleHandleW(NULL), MAKEINTRESOURCEW(id), IMAGE_ICON, ...)` 在集成测试里也能直接取到图标。
- `tray.rs`：`TrayIcon` 自身也用一个 `SetWindowSubclass`（不同 `uSubclassID`）挂在同一 HWND 上（Win32 支持同一 HWND 多个子类串联）。回调地址参数 `dwRefData` 用独立分配的对象指针，子类 ID 用固定常量区分。具体菜单项、灰化、tooltip、`TaskbarCreated` 补图标、左键/键盘选择、`WM_COMMAND` 行为已在 `tray.rs` 注释中列明，与 `TrayIcon.cs` 一致。
  - **注意**：T4 的 `tray.rs` 中 `TrayIcon` 结构体公开字段只有 `hwnd` 是 `pub(crate)` 可自由扩展，公开方法 `new` / `set_state` / `is_available` 不变；需要监听托盘可用性变化就通过 `new` 传入的 `Sender<NativeEvent>` 发送 `NativeEvent::TrayAvailabilityChanged(bool)`。
- `single_instance.rs`：`SingleInstanceScope` 中 `pub(crate)` 字段（`is_primary` 是 `pub` 保留）可自由增加私有字段（如 listener JoinHandle、event handle 副本）；`Drop` 必须停掉监听线程并 `CloseHandle`，不能泄漏或阻塞 UI 退出。
- **应用启动与单实例串联（在 `ui.rs` 的 `pub fn run_app()` 中实现，Owner: T6；依赖 T4 的 `SingleInstanceScope` / `native::*` 与 T5 `Controller`）**：
  逐行对应 `src/ProxyEnv.App/App.xaml.cs` `OnLaunched`（19–68 行）：
  1. `runtime = AppRuntimeOptions::from_environment()`；`startup_launch` = `std::env::args().skip(1)` 中存在不区分大小写等于 `--startup` 或 `--silent` 的参数；`tray_enabled = Controller::tray_feature_enabled(&runtime)`。
  2. 若 `tray_enabled`：`scope = SingleInstanceScope::new(&runtime)`；若非 `scope.is_primary`：计算 `signaled = !startup_launch && scope.signal_existing()`，drop `scope`；若 `startup_launch || signaled` 则**直接退出进程 0**（不创建窗口、不发 `WM_CLOSE` 以外的任何状态写入；在 GPUI `application().run(...)` 闭包里用 `std::process::exit(0)` 或 `cx.quit()` 前确保不闪窗——最稳妥是在创建 GPUI application 之前先做 `SingleInstanceScope::new` 判定，非主实例直接 `std::process::exit(0)`，零窗口零闪烁）。
  3. 主实例：创建窗口（初始 `show` 属性：`startup_launch` 时先设 `false` 避免闪窗），拿到 `HWND` 后安装 `native::attach_window_hooks(hwnd, 380.0, 640.0, native_tx)`、`native::set_window_icon_from_resources(hwnd)`、`TrayIcon::new(hwnd, native_tx)`（若 `tray_enabled`；失败时降级无托盘并把窗口显示出来）、`scope.start_listening(native_tx)`。
  4. 启动时若 `startup_launch` 且 `tray.is_available()`：保持隐藏（`native::hide_window(hwnd)`，`WindowOptions.show = false`），并确保不会闪一下再隐藏；否则 `native::show_and_activate(hwnd)`。若 `!tray_enabled`（例如参数锁定错误）即使 `--startup` 也显示窗口让用户看到锁定提示（对应 C# `HideToTrayOnStartupIfAvailable` 内部检查 `trayFeatureEnabled && tray?.IsAvailable == true`，请读 `MainWindow.xaml.cs` 核对）。
  5. 统一事件循环：GPUI 定时器（如 `cx.spawn` 每 30–50ms 或 `window` 定时任务）轮询 `native_rx`（`NativeEvent`）与 `controller.poll()`，处理 `HiddenToTray` → `controller.on_window_hidden_to_tray()`；`TrayLeftClick` → 等同打开窗口（按 `MainWindow.xaml.cs` 核对是 `ShowAndActivate` 还是仅显示，读源码确认）；`TrayCommand(cmd)` → `controller.on_tray_command(cmd)` 后消费 `take_effects()`；`ActivateExisting` → `native::show_and_activate(hwnd)`；`TrayAvailabilityChanged(av)` → `controller.set_tray_available(av)`（若托盘不可用且当前隐藏则恢复显示）。每次更新后把 `UiSnapshot` 的 `tray_enabled`/`tray_can_toggle` 同步到 `tray.set_state(...)`，把 `window_title` 同步到 `window.set_window_title(...)`，`theme` 同步到 `Theme::change(...)`，`UiEffect` 逐一执行（`ExitApp` 先 `native::set_close_to_tray(hwnd, false)`、drop tray、再 `cx.quit()`）。

## 5. UI / UIA / Controller 契约（T5、T6、T7 必须对齐）

### 5.1 行为权威与字符串
- 所有非布局业务行为逐行移植 `src/ProxyEnv.App/MainWindow.xaml.cs`（1–1003 行）与 `MainWindow.xaml` 文案。
- 关键已核实逻辑（细节仍须读源码补齐，不可只看摘要）：
  - `Refresh()`（256–330 行）：`saved = view.SavedConfig`，`dirty = !view.HasSavedConfig || draft != saved`；`Apply.IsEnabled = runtimeConfigError == null && !busy && valid && !stateBlocked && !hasUnsupportedBlock && (dirty || writeCount > 0 || hasActionableConflict)`；`Apply.Content = lastFailed ? "重试应用" : !draft.Enabled ? (view.Owned ? "应用停用" : "保存停用配置") : !view.Owned ? "应用启用" : "应用更改"`；`Status` 文案按 324–326 行。
  - `Changed`（223–231）：非 loading 时 `CancelActiveTest(clearResults: true)`、`lastFailed = false`、`Refresh()`。主题下拉索引 0=`system`、1=`light`、2=`dark`（`ThemeName` 176 行），主题是草稿项（点应用才保存），界面预览立即切主题。
  - `LoadDraft`（178–200）：取消测试、回填所有表单字段、`Theme` 索引、`AuthPanel.IsExpanded = c.Auth`、`Refresh()`（注意 `ui.rs` 在 `draft_epoch` 变化时同步 Input 文本，并把 `auth_panel_expanded` 也同步）。
  - `Discard`（393–400）：`engine.ReloadSaved()` → `LoadDraft(saved)`，`Status` = `"已放弃草稿修改并重新加载已保存配置。"` 或 `"已恢复为默认草稿（尚未保存配置）。"`。
  - `Apply` 流程 `RunApplyFlowAsync`（445–514）：ConfigCorrupted 先弹确认（标题 `"配置文件损坏"`，主按钮 `"备份并应用"`，关闭 `"取消"`，正文按 452 行，取消时 `LastFailed=false` 且无 Status 覆盖）；`Conflict` 弹 `"接管变量存在外部修改"`（正文 473–475 行格式，主 `"保留外部值"` → `KeepExternal`，次 `"覆盖外部修改"` → `Overwrite`，取消 → Status `"已取消应用，环境变量未改动。"`；token 不匹配置错时 result.Status 仍为 `Conflict` 且带新 token，循环重新弹窗且 `result.Message` 含 `"已变化"` 与变量名 —— 注意若 `Token` 为空或空 items 时走 468 行退出）；`ConcurrentModified` 弹 `"其他实例已修改状态"`（主 `"重新加载"`，取消 Status `"已取消覆盖，环境未改动。"` Warning 且 `lastFailed=true` + banner）；最终成功/失败 Status 文案与 banner 规则按 498–512 行。对话框显示前 `ShowAndActivateWindowIfHidden`（隐藏窗口弹出确认前先恢复窗口）。
  - `RecoverPendingClick`（521–534）：直接执行（无二次确认框），Status `"恢复完成"` / `"恢复未完成"`，Banner 显示 `result.message`。
  - `ResetStateClick`（536–553）：先弹确认（标题 `"备份损坏的状态文件？"`，主 `"备份并重建"`，取消 `"取消"`，正文 539–540 行），确认后执行。
  - `AutoStartToggled`（760–795）：成功/失败回滚与 Status/Error 文案按源码，中文错误直接展示 `StartupRegistration::set_enabled` 返回的错误串。
  - `UpdateTestControls` 与 `TestButtonClick`（580–718）：按钮文案 `"测试连接"`/`"取消测试"`、`TestTargetNote`（596–598 行）、`TestResult` 初始/运行中/取消/完成文案（600–716 行，逐字！）、`HttpTestResult`/`SocksTestResult` 运行中提示 `"HTTP/HTTPS：正在通过草稿代理测试目标…"` / `"SOCKS：正在通过草稿代理测试目标…"` 与完成后 `ChannelLabel + "：" + Summary`。测试只测点击时草稿已启用通道，取消条件：再次点按钮、任何草稿编辑、放弃更改、点应用、关窗隐藏到托盘。用递增 `test_generation` 丢弃过期结果。
  - `Preferences`（XAML 262–286 + cs 720–795）：标题 `"设置"`，主按钮 `"完成"`（无取消按钮，Esc/完成关闭），内容：`Theme` 下拉（选项文本必须分别是 `"跟随系统"`、`"浅色"`、`"深色"`）、`AutoStart` 开关、`AutoStartError`、`AutoStartNote`、`DataPathNote`、`ConnectionTestNote`（文本见 cs 105–113 与 XAML 281–283，版本副标题用 `"2.0"`（与 C# `Bar.Subtitle` 一致；版本号保持 2.0 直接替换旧版，Cargo/资源版本为 `2.0.0`））。关闭设置后 `Refresh()` 并同步托盘。
  - `ToggleFromTray`（926–1002）：严格按 fresh `engine.ReloadSaved()` 门禁与 `draft != fresh.SavedConfig` 检查（`canToggle` 菜单置灰只是第一层，fresh 检查是第二层）；门禁拒绝时恢复窗口 + Status/Banner、**绝不重置草稿、零环境写入**；成功后 `LoadDraft(engine.ReloadSaved().SavedConfig)` 且窗口原本隐藏就保持隐藏；失败或冲突取消/弹窗后若 `outcome.LastFailed || !result.IsSuccess` 调 `ShowAndActivateWindowIfHidden`。菜单项在 `tray.rs` 由 `can_toggle` 控制灰化，且 `tray.rs` 在 `!can_toggle` 时忽略 1002（对应 `TrayIcon.cs:249`）。
  - `SyncTrayState`（894–914）：`tray_enabled = view.has_saved_config && view.saved_config.enabled`；`tray_can_toggle = view != null && !busy && dialog.is_none() && !window_closed && !exiting && runtime_config_error.is_none() && !view.state_corrupted && !view.needs_recovery && (!view.has_saved_config || draft == view.saved_config)`。托盘图标/tooltip 按 `tray_enabled` 而非外部变量或草稿默认值。

### 5.2 GPUI Kit 1.2.0 / gpui 0.3.0 本地源码已核实的 API（路径在 `%USERPROFILE%\.cargo\registry\src\index.crates.io-1949cf8c6b5b557f\`）
- 入口与初始化（`gpui-kit-1.2.0/src/lib.rs` 文档示例）：
  ```rust
  use gpui_kit::*; // 重导出 gpui 0.3.0
  application().with_assets(gpui_kit::assets::Assets).run(|cx| {
      init(cx);
      // open_window(WindowOptions, cx, |window, cx| ...) -> 返回 Entity<Root> 或窗口句柄，阅读 gpui-kit src 确认 open_window 签名
      open_window(WindowOptions::default(), cx, |_, cx| cx.new(|_| MyView::new(...))).detach_and_log_err(cx);
  });
  ```
  - `gpui_kit` 模块：`component`（= `gpui-component` 1.2.0）、`base`（= `gpui-base` 1.2.0）、`assets`、`platform`（= `gpui_platform` 0.3.0）。不要直接写 `use gpui::...`（`Cargo.toml` 只依赖 `gpui-kit`，直接用 `gpui_kit::...`）。
  - `application()` 来自 `gpui_kit::platform`；`cx.quit()` 退出应用（`gpui-0.3.0/src/app.rs:1456`）；`window.activate_window()` 激活窗口（`window.rs:7660`）；`window.set_window_title(&str)`（`window.rs:3737`）。
  - `WindowOptions`（`gpui-0.3.0/src/platform.rs:2829`）：
    - `window_bounds: Some(WindowBounds::Windowed(Bounds::new(Point::default(), size(px(960.), px(660.)))))`（`Bounds::new` 在 `geometry.rs:786`；居中可先默认或由原生层定位；检查 `gpui` `WindowBounds` 定义确认变体名）。
    - `window_min_size: Some(size(px(380.), px(640.)))`（平台层原生支持最小窗口尺寸，配合 `native.rs` 双保险）。
    - `show: bool`（`false` 时 Windows 平台不立即显示窗口：`gpui_platform_windows` `window.rs:590 if params.show` —— `--startup` 隐藏启动用它避免闪窗，若无托盘可用再显示窗口）。
    - `titlebar`：默认原生 Windows 标题栏即可（标题设置 `"ProxyEnv"` / 隔离 `"ProxyEnv · 隔离验证"` / 锁定 `"ProxyEnv · 参数已锁定"`，EXE 图标通过 `native::set_window_icon_from_resources` 显示到标题栏/任务栏；若用 GPUI 自绘标题栏则设置 `cx.set_app_identity` / 图标元素与拖动区，注意 UIA 按钮查找不能受影响）。
  - 获取 HWND：直接调用已实现的 `crate::native::hwnd_from_window(window)`（内部已用 `HasWindowHandle` + `RawWindowHandle::Win32` 写好）。
  - 关窗回调（备选/配合子类）：`Window::on_window_should_close(&self, cx: &App, f: impl Fn(&mut Window, &mut App) -> bool + 'static)`（`window.rs:7905`，**返回 `false` 表示不关闭窗口**）。
  - UIA AutomationId 与 Name（**已结合 T7 对 `gpui 0.3.0` + `accesskit_windows 0.34.0` 源码核实结论修正，以下规则为准**；T6 另必读 `tests/gpui/README.md` 了解脚本辅助函数精确行为）：
    - **自定义 `div` 入 UIA 树的硬条件**：GPUI 0.3.0（`element.rs:444-457`）只有在 **同时设置了 `.id(...)` 且 `.role(...)` 为非 `GenericContainer` 角色** 时才创建 AccessKit 节点！`.accessibility_id(...)` 只写 `author_id`（→ UIA `AutomationId`），不会单独产生节点；`GenericContainer` 会被 UIA consumer 过滤掉。
    - **纯文本节点（`.Current.Name` 必须精确等于文本）**：`accesskit` 里**没有 `Role::Text`**！用 **`Role::Label`**，且 `Role::Label` 的 `label_comes_from_value()` 为 true → UIA `Name` 来自 **`value`（`.aria_value(text)`）而不是 `aria_label`**！正确写法：`div().id("unique-el-id").role(Role::Label).accessibility_id("TestResult").aria_value(text.clone()).child(Label::new(text))`（外层 div 负责唯一 AutomationId 与 Name，内层 Label **不要再设同一 AutomationId**）。适用于 `TestLabel`、`TestResult`、`HttpTestResult`、`SocksTestResult`、`TestTargetNote`、`ModeBadge`、`Status`、`Changes`、`AutoStartError`、错误提示及对话框标题/正文等。
    - **每个 AutomationId 必须唯一且挂在有对应 UIA Pattern 的语义节点本体上**：严禁外层 `div.accessibility_id("Port")` 包内层 `Input.accessibility_id("Port")`（外层容器无 ValuePattern 会被 `FindFirst` 先命中）。优先直接用原生组件自带 `.accessibility_id(...)`；分组容器 AutomationId（`Editor`/`SocksFields`/`Footer`/`Preview` 等）用 `div().id(...).role(Role::Group).accessibility_id(...)`，不与子控件重名。
    - **隐藏/折叠元素必须“不渲染”（不要留在 UIA 树）**：`accesskit_windows 0.34` **未实现 `IsOffscreen`**（返回空 → UIA 视为 false），视觉隐藏但留在树里的节点会被脚本判为可见。以下条件不满足时**条件分支不生成该元素**（不要靠 `.hidden()`/零尺寸）：`HttpTestResult`（仅 `http_test_visible`）、`SocksTestResult`（仅 `socks_test_visible`）、`BannerGroup`/`Banner`（仅 `banner_open`）、`RecoverButton`（仅 `show_recover_button`）、`ResetStateButton`（仅 `show_reset_state_button`）、`Summary`/`Changes`（按 `summary_visible` 及脚本读取规则，grep `tests/gpui/*.ps1` 确认 Summary/Changes 读法）、所有 `*Error` 节点（错误字符串非空或对应 `auto_start_error_visible` 才渲染，否则不渲染）、`SocksFields` 整块（含 `SocksHost`/`SocksPort`/`SocksHostError`/`SocksPortError`，仅 `socks_fields_visible`）、`Auth`/`Username`/`Password`/`AuthError`（仅 `auth_panel_expanded`，它们位于 Expander 内容区；`AuthPanel` 外层与 `AuthState` 在 header 始终渲染，`AuthPanel` 设 `aria_expanded` 并在 header 点击切换 `set_auth_panel_expanded`）、`Preferences` 面板整块含 `Theme`/`AutoStart`/`AutoStartNote`/`DataPathNote`/`ConnectionTestNote`（**仅 `dialog` 为 `Preferences` 时渲染**，面板容器可带 `accessibility_id("Preferences")`）、`SettingsLabel`（宽 `<680` 不渲染，`Settings` 按钮本身始终渲染）。
    - 现成组件（均已核对含 `.accessibility_id` 方法）：
      - `Button`（`gpui_kit::component::button::{Button, ButtonVariants}`）：`.accessibility_id(...)`（`button.rs:404`）、`.accessibility_label(...)`（`button.rs:418`）、`.label(...)`、`.primary()`、`.disabled(...)`、`.on_click(...)`。
      - `Switch`（`gpui_kit::component::switch::Switch`）：`.accessibility_id(...)`（`switch.rs:97`）、`.accessibility_label(...)`（`switch.rs:91`）。
      - `Select`（`gpui_kit::component::select`）：`.accessibility_id(...)`（`select.rs:843`）、`.accessibility_label(...)`（`select.rs:837`）。选项文本：Scheme 为 `"SOCKS5"` / `"SOCKS5h"`，Theme 为 `"跟随系统"` / `"浅色"` / `"深色"`。
      - `Checkbox`：`checkbox.rs:102` 有 `.accessibility_label`，`accessibility_id` 是否存在请查 `checkbox.rs`（若没有则用 `div().id(...).accessibility_id(...)` 或选 `Switch` 代替 `Reuse`/`Auth` 开关 —— 注意 `Reuse`/`Auth` 在测试脚本里走 `TogglePattern` 或 T7 兼容处理，UIA 角色需记录到 `crates/UIA_NOTES.md`）。
      - `Input`（`gpui_kit::component::input::{Input, InputState}`）：`input/` 目录 `editor.rs:110,116` 有 `.aria_label`/`.accessibility_id`；查 `input.rs`/`state.rs` 确认 `Input` 组件本体或 builder 上暴露的 `accessibility_id`/`aria_label` 与密码掩码方法（如 `.mask(...)` / `.password(...)`，自查方法名）以及 `InputState` 事件（`InputEvent::Change` 等）订阅方式（`cx.subscribe_in`）。密码字段若 AccessKit 不暴露明文 value，属正常安全设计，记录到 `crates/UIA_NOTES.md` 供 T7 键盘输入兜底。
    - 主题切换：`gpui_kit::component::theme::{Theme, ThemeMode}`，`Theme::change(mode, None, cx)`（`theme/mod.rs:452`）。`ThemeMode` 只有 `Light`、`Dark` 两个变体（`mod.rs:883`）；`theme == "system"` 时用 `ThemeMode::from(window.appearance())`（跟随系统当前明暗）。
    - `Switch` 补充（上面已列）：`Power`/`Http`/`Socks`/`Reuse`/`Auth`/`AutoStart` 推荐全用 `Switch`（Role::Switch + toggled → 支持 TogglePattern，与 snapshot bool 同步）。**务必查 `switch.rs` `on_click`/`on_change` 回调参数是点击前还是点击后的值**再传给 Controller（传新值就直接传，不要二次取反）。`Select` 严禁设置 `title_prefix`（否则 `ValuePattern.Value` 带前缀）。
    - 对话框实现推荐（简单可靠、与 Controller 单一数据源同步）：直接在主 view 末尾按 `snapshot.dialog` **内嵌全屏模态 overlay**（绝对定位铺满窗口的半透明背景 + 居中卡片），不用全局 dialog manager。`kind == DialogKind::Preferences` 时渲染 `title`、Theme Select、AutoStart Switch、`AutoStartError`（仅 `auto_start_error_visible`）、`AutoStartNote`（XAML 固定文本）、`DataPathNote`（`snapshot.data_path_note`）、`ConnectionTestNote`（`snapshot.connection_test_note`）和 `primary_label`（`"完成"`）按钮 → `controller.dialog_primary()`；`close_label == None` 时**不渲染 `"取消"` 按钮**。其他 kind 渲染 `title`、`message`（用 `Role::Label`+`aria_value` 让 Name 含完整文本）及 `primary_label`/`secondary_label`（Some 才渲染）/`close_label`（Some 才渲染）按钮（`Button` + `.accessibility_label(label)`，分别调 `controller.dialog_primary()`/`dialog_secondary()`/`close_dialog_cancel()`），支持 Esc 调 `close_dialog_cancel()`。
    - 对话框（系统组件备选）：（`open_window` 返回根包装；查看 `gpui-component-1.2.0/src/dialog.rs`、`root.rs` 中 `window.open_dialog` 或 `Dialog` 用法，也可在项目内 `examples/` 或 `gpui-kit` recipes 源码参考：`%USERPROFILE%\.cargo\registry\src\index.crates.io-1949cf8c6b5b557f\gpui-component-1.2.0\`）。**弹窗按钮文本必须与上面契约完全一致**（`"保留外部值"`、`"覆盖外部修改"`、`"取消"`、`"备份并应用"`、`"重新加载"`、`"备份并重建"`、`"完成"`），因为 `Verify-UiIsolated.ps1` / `Verify-UiTray.ps1` 用 `Find-ButtonInProcess` 按 `ControlType Button` + `Name` 查找点击！确认这些按钮通过 AccessKit 暴露为 UIA `Button` 且 `Name` 正确；若 GPUI 默认按钮名称不符合，显式加 `.accessibility_label("...")`。

### 5.3 必须保留的 AutomationId（来自 `MainWindow.xaml` 全部 `x:Name`，WinUI 自动将其作为 UIA AutomationId）
全部 68 个：
`Root, Bar, ModeBadge, Settings, SettingsLabel, ContentScroll, Workspace, Actual, Scope, SavedInfo, PowerHint, Power, BannerGroup, Banner, BannerActions, RecoverButton, ResetStateButton, Editor, Http, Host, Port, HostError, PortError, Socks, Scheme, Reuse, SocksFields, SocksHost, SocksPort, SocksHostError, SocksPortError, BypassLabel, Bypass, BypassError, AuthPanel, AuthState, Auth, Username, Password, AuthError, RightColumn, Preview, PreviewTitle, Summary, Changes, Variables, PreviewHelp, RefreshCurrent, CurrentVariables, Footer, TestArea, Test, TestLabel, TestResult, HttpTestResult, SocksTestResult, TestTargetNote, Actions, Status, Discard, Apply, Preferences, Theme, AutoStart, AutoStartError, AutoStartNote, DataPathNote, ConnectionTestNote`

其中脚本直接读取 `.Current.Name` 的（**UIA Name 必须等于界面显示的文本**）：
`TestLabel`（=`"测试连接"`/`"取消测试"`）、`TestResult`、`HttpTestResult`、`SocksTestResult`、`TestTargetNote`、`ModeBadge`（隔离时含 `"隔离"`、锁定时含 `"锁定"`/`"参数错误"`，具体断言以 `Verify-UiIsolated.ps1` 原文为准，T7 核对脚本断言）。
`Test` 按钮本身的可访问名称（UIA Name）应为 `"测试连接"` / `"取消测试"`（C# 第 587/593 行 `AutomationProperties.SetName(Test, ...)` 显式设置过，所以 `Test` 按钮 `.accessibility_label(&test_label)`，同时内部文本节点用 `accessibility_id("TestLabel")`）。

布局要求（`MainWindow.xaml` / cs 145–174 行）：
- 默认窗口尺寸 **960×660 DIP**（初始尽量居中）；最小宽度 **380 DIP**、最小高度 **640 DIP**（`PreferredMinimumHeight = min(workArea.Height, ceil(640*scale))`）。
- 宽度 `< 760`：左右双栏折叠为上下单栏（Editor 在上，RightColumn 在下）；`< 680`：Footer 的 TestArea 与 Actions 上下堆叠，Status 左对齐，Workspace margin 12，隐藏设置按钮文字 `SettingsLabel`；`< 440`：副标题隐藏（或简化）。
- 界面中文、卡片式分区（v2.0 视觉基于「A · 原生设置」+ 差异预览卡：清爽留白、细边框、圆角卡片、主操作按钮用强调色，深浅色适配对比度，状态色与文案同时传达含义不只靠颜色），使用 `gpui_kit::component` 标准组件保证键盘 Tab/Enter/Space 与 AccessKit 可用。
- 窗口内元素若被折叠隐藏（如非测试通道的 `HttpTestResult` 不可见），`ui.rs` 不要渲染它（或在 GPUI 中设置不可见/不占位，使 UIA `IsOffscreen` 或不在树中符合测试脚本断言——T7 核对脚本如何判断隐藏元素）。
- 有滚动区域（左侧设置内容较长时）使用 GPUI 滚动容器，小高度 640 下内容可滚动到且底部 Footer 操作栏固定可见（不被挤出窗口）。

### 5.4 UIA 自测要求与脚本分工
- T6 完成 `ui.rs` 后，除 `cargo test`（`test-support` headless 测试）外，若获主会话安排的桌面窗口，可用隔离环境变量 + `PROXYENV2_VERIFY_TRAY=1`（另一个独立用例）运行自编译 EXE，用一小段 PowerShell `UIAutomationClient` 脚本验证 AutomationId 可找到、Name 正确、按钮可 Invoke、Toggle 可 Toggle、Input 可 SetValue，并把结果与注意事项写到 `crates/UIA_NOTES.md`。
- T7 只改 `tests/gpui/` 下的 3 个脚本副本（`Verify-UiIsolated.ps1`、`Verify-UiConnectionTest.ps1`、`Verify-UiTray.ps1`），业务断言数量与含义一条都不能少；脚本默认 `-ExePath` 改为仓库根 `target\release\ProxyEnv.exe`（运行时用参数传入主会话指定路径），默认 `-OutputDir` 改为 `dist\rust-proof`。原 `tests/LoopbackFixture.cs` 继续复用（`dotnet` 运行，看原脚本怎么调用它就怎么调用）。
- 三个 UIA 脚本只在**主会话指定的串行桌面窗口**内执行，执行时其他一切代理均已停止桌面操作。
