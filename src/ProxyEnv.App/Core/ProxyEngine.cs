using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Security.Cryptography;
using System.Text;
using System.Text.Json;
using System.Text.Json.Serialization;
using System.Threading;

namespace ProxyEnv;

internal enum ConflictMode
{
    Fail,
    Overwrite,
    KeepExternal
}

internal enum ApplyStatus
{
    Success,
    InvalidConfig,
    Conflict,
    ConcurrentModified,
    Busy,
    CorruptedConfig,
    CorruptedState,
    RecoveryRequired,
    UnsupportedType,
    Failed,
    RollbackFailed
}

// In-memory only binding of a user confirmation to exact conflict set and per-variable external state.
internal sealed record ConflictItem(string Name, EnvValue ExpectedCurrent)
{
    public override string ToString() => $"ConflictItem({Name})";
}

internal sealed record ConflictToken(IReadOnlyList<ConflictItem> Items)
{
    public override string ToString() => $"ConflictToken([{string.Join(",", Items.Select(i => i.Name))}])";
}

internal sealed record ApplyResult(
    ApplyStatus Status,
    string Message,
    IReadOnlyList<string> Variables,
    int EnvMutations = 0,
    bool RolledBack = false,
    ConflictToken? Token = null)
{
    public bool IsSuccess => Status == ApplyStatus.Success;
    public override string ToString() =>
        $"ApplyResult(Status={Status}, Vars=[{string.Join(",", Variables)}], EnvMutations={EnvMutations}, RolledBack={RolledBack})";
}

internal sealed record VariableView(
    string Name,
    string CurrentDisplay,
    string KindLabel,
    bool ManagedByUs,
    bool ExternallyChanged,
    string TargetDisplay,
    bool WouldWrite);

internal sealed record EngineView(
    ProxyConfig SavedConfig,
    bool HasSavedConfig,
    bool ConfigCorrupted,
    string? ConfigWarning,
    bool StateCorrupted,
    string? StateWarning,
    bool NeedsRecovery,
    bool Owned,
    bool HasExternalChanges,
    bool ProxyActiveInEnv,
    long Revision,
    IReadOnlyList<VariableView> Variables,
    IReadOnlyList<string> ActionableConflicts,
    IReadOnlyList<string> UnsupportedTypeVars);

internal sealed record EngineOptions(TimeSpan? LockTimeout = null)
{
    public TimeSpan EffectiveLockTimeout => LockTimeout ?? TimeSpan.FromSeconds(5);
}

// Internal engine: pure orchestration over injected store/protector/files/broadcaster.
// Scope is strictly the four variables below in one HKCU subkey. No system proxy, no admin.
internal sealed class ProxyEngine : IDisposable
{
    internal static readonly string[] Names = ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"];

    private readonly IEnvironmentStore env;
    private readonly IEnvironmentBroadcaster broadcaster;
    private readonly IProtector protector;
    private readonly IFileStore files;
    private readonly TimeSpan lockTimeout;
    private readonly string dataDir;
    private readonly string configPath;
    private readonly string statePath;
    private readonly Mutex mutex;
    private readonly object gate = new();
    private long expectedRevision;

    public string MutexName { get; }

    public ProxyEngine(
        IEnvironmentStore env,
        IEnvironmentBroadcaster broadcaster,
        IProtector protector,
        IFileStore files,
        string dataDir,
        string envSubKey = "Environment",
        EngineOptions? options = null)
    {
        this.env = env;
        this.broadcaster = broadcaster;
        this.protector = protector;
        this.files = files;
        this.dataDir = Path.GetFullPath(dataDir);
        envSubKey ??= "Environment";
        lockTimeout = (options ?? new EngineOptions()).EffectiveLockTimeout;
        configPath = Path.Combine(this.dataDir, "config.json");
        statePath = Path.Combine(this.dataDir, "state.json");

        string hashInput = this.dataDir.TrimEnd(Path.DirectorySeparatorChar).ToUpperInvariant() + "|" +
            envSubKey.ToUpperInvariant();
        string hash = Convert.ToHexString(SHA256.HashData(Encoding.UTF8.GetBytes(hashInput)))[..24];
        MutexName = @"Local\ProxyEnv2_" + hash;
        mutex = new Mutex(false, MutexName);
        expectedRevision = 0;
        lock (gate)
        {
            if (TryEnterMutex())
            {
                try { expectedRevision = LoadJournal().Revision; }
                catch { expectedRevision = 0; }
                finally { ExitMutex(); }
            }
            else expectedRevision = TryReadJournalRevisionQuietly();
        }
    }

    public void Dispose()
    {
        try { mutex.Dispose(); } catch { }
    }

    public ProxyConfig GetSavedOrDefault() => Refresh().SavedConfig;

    // Read-only preview refresh. NEVER adopts a newer revision into the write baseline; only
    // ReloadSaved (explicit reload / discard) or our own Apply/Recover completion moves the baseline.
    public EngineView Refresh(ProxyConfig? draftOverride = null) => ViewUnderLock(draftOverride, updateBaseline: false);

    // Explicit user reload: returns SavedConfig and sets write baseline from the SAME mutex-protected read.
    public EngineView ReloadSaved(ProxyConfig? draftOverride = null) => ViewUnderLock(draftOverride, updateBaseline: true);

    private EngineView ViewUnderLock(ProxyConfig? draftOverride, bool updateBaseline)
    {
        lock (gate)
        {
            bool locked = TryEnterMutex();
            try { return BuildView(draftOverride, updateBaseline && locked); }
            finally { if (locked) ExitMutex(); }
        }
    }

    private EngineView BuildView(ProxyConfig? draftOverride, bool updateBaseline)
    {
        var cfg = LoadConfig();
        var draft = draftOverride ?? cfg.Config ?? ProxyConfig.Initial;

        bool stateCorrupted = false;
        string? stateWarning = null;
        LoadedJournal journal;
        try { journal = LoadJournal(); }
        catch
        {
            stateCorrupted = true;
            journal = LoadedJournal.Empty;
            stateWarning = "状态/快照文件损坏或凭据校验失败，已停止环境写入以保护恢复信息。请先备份损坏的状态文件。";
        }

        if (updateBaseline && !stateCorrupted) expectedRevision = journal.Revision;

        bool readFailed = false;
        var cur = new Dictionary<string, EnvValue>(StringComparer.OrdinalIgnoreCase);
        foreach (var name in Names)
        {
            try { cur[name] = env.Read(name); }
            catch
            {
                readFailed = true;
                cur[name] = new EnvValue(true, "", EnvValueKind.Other, "READ_ERROR");
            }
        }
        if (readFailed)
            stateWarning = "读取用户环境变量失败，已拒绝写入。请确认当前用户配置正常后重试。";

        var variables = new List<VariableView>();
        PlanResult? plan = null;
        if (stateCorrupted || readFailed)
        {
            foreach (var name in Names)
            {
                string targetText = !draft.Enabled ? "停用（状态不可用，需先处理提示）"
                    : name == "HTTP_PROXY" || name == "HTTPS_PROXY" ? (draft.Http ? SecretMask.Mask(draft.HttpUrl) : "不改动")
                    : name == "ALL_PROXY" ? (draft.Socks ? SecretMask.Mask(draft.SocksUrl) : "不改动")
                    : (!string.IsNullOrWhiteSpace(draft.Bypass) ? SecretMask.Mask(draft.Bypass.Trim()) : "不改动");
                variables.Add(new VariableView(name, SecretMask.DisplayCurrent(cur[name]), cur[name].KindLabel,
                    false, false, targetText, false));
            }
        }
        else
        {
            plan = ComputePlan(draft, journal, cur, ConflictMode.Fail);
            foreach (var name in Names)
            {
                var row = plan.Rows[name];
                bool managed = journal.LastWritten.TryGetValue(name, out var lw) && cur[name].Equals(lw);
                bool extChanged = journal.LastWritten.ContainsKey(name) && !managed;
                variables.Add(new VariableView(name, SecretMask.DisplayCurrent(cur[name]), cur[name].KindLabel,
                    managed, extChanged, row.TargetDisplay, row.WouldWrite));
            }
        }

        bool hasExternal = !stateCorrupted && !readFailed && Names.Any(n =>
            journal.LastWritten.TryGetValue(n, out var lw) && !cur[n].Equals(lw));
        bool proxyActive = new[] { "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY" }
            .Any(n => cur[n].Exists && cur[n].Value.Length > 0);

        return new EngineView(
            cfg.Config ?? ProxyConfig.Initial,
            cfg.Config != null && !cfg.Corrupted,
            cfg.Corrupted,
            cfg.Corrupted ? "配置文件已损坏或凭据无法解密。当前显示默认草稿；不会自动覆盖原文件。点击「应用」时经确认会先备份原文件再保存。" : null,
            stateCorrupted || readFailed,
            stateWarning,
            !stateCorrupted && journal.Pending != null,
            !stateCorrupted && journal.Owned,
            hasExternal,
            proxyActive,
            journal.Revision,
            variables,
            plan != null && draft.Enabled ? plan.ExternalConflictNames : Array.Empty<string>(),
            plan != null ? (IReadOnlyList<string>)plan.UnsupportedNames : Array.Empty<string>());
    }

    public ApplyResult Apply(ProxyConfig draft, ConflictMode conflictMode = ConflictMode.Fail,
        bool confirmConfigBackup = false, bool allowConcurrentOverwrite = false,
        ConflictToken? confirmedConflict = null)
    {
        if (!draft.Valid)
            return new(ApplyStatus.InvalidConfig, "草稿配置无效，请检查代理地址、端口、直连清单或认证用户名。", []);

        lock (gate)
        {
            if (!TryEnterMutex()) return BusyResult();
            try
            {
                LoadedJournal journal;
                try { journal = LoadJournal(); }
                catch
                {
                    return new(ApplyStatus.CorruptedState,
                        "状态/快照文件损坏，已拒绝修改环境变量。请先备份损坏的状态文件并确认当前环境。", []);
                }

                if (journal.Pending != null)
                    return new(ApplyStatus.RecoveryRequired,
                        "存在上次未完成的环境更改，请先点击「立即恢复」完成回滚，再应用新配置。", []);

                if (!allowConcurrentOverwrite && journal.Revision != expectedRevision)
                    return new(ApplyStatus.ConcurrentModified,
                        "检测到另一个应用实例已修改状态或配置。请点「放弃更改」或重新加载后再应用。", []);

                var cfg = LoadConfig();
                if (cfg.Corrupted && !confirmConfigBackup)
                    return new(ApplyStatus.CorruptedConfig,
                        "配置文件已损坏，未执行覆盖。确认后应用会先将原文件备份为 .corrupt-时间.bak。", []);

                var cur = new Dictionary<string, EnvValue>(StringComparer.OrdinalIgnoreCase);
                try
                {
                    foreach (var name in Names) cur[name] = env.Read(name);
                }
                catch
                {
                    return new(ApplyStatus.Failed, "读取当前用户环境变量失败，未做任何修改。请稍后重试。", []);
                }

                var plan = ComputePlan(draft, journal, cur, conflictMode);
                if (plan.UnsupportedNames.Count > 0)
                    return new(ApplyStatus.UnsupportedType,
                        "以下变量不是字符串类型（仅支持 REG_SZ / REG_EXPAND_SZ），无法安全备份恢复，已拒绝启用/更新：" +
                        string.Join("、", plan.UnsupportedNames.Select(n => n + "（" + cur[n].KindLabel + "）")) +
                        "。如需清理本应用接管的其余变量，可切换总开关为关闭后点「应用停用」（非字符串外部值会被保留）。",
                        plan.UnsupportedNames);

                var currentConflicts = BuildConflictItems(plan, cur);

                if (draft.Enabled && conflictMode == ConflictMode.Fail && currentConflicts.Count > 0)
                    return new(ApplyStatus.Conflict,
                        "以下变量在本应用接管后被外部修改：" + string.Join("、", currentConflicts.Select(i => i.Name)) +
                        "。请选择保留外部值、覆盖外部修改或取消。",
                        currentConflicts.Select(i => i.Name).ToArray(),
                        Token: new ConflictToken(currentConflicts));

                if (draft.Enabled && conflictMode != ConflictMode.Fail)
                {
                    // Non-Fail modes require a token bound to the EXACT set and current external values that the
                    // user saw. Null token (no confirmation) or any set/value drift refuses without writing.
                    if (confirmedConflict == null && currentConflicts.Count > 0)
                        return new(ApplyStatus.Conflict,
                            "覆盖或保留外部值必须基于当前冲突快照确认。请确认以下变量：" +
                            string.Join("、", currentConflicts.Select(i => i.Name)),
                            currentConflicts.Select(i => i.Name).ToArray(),
                            Token: new ConflictToken(currentConflicts));

                    if (confirmedConflict != null && !ConflictTokenMatches(confirmedConflict, currentConflicts))
                    {
                        string names = currentConflicts.Count > 0 ? string.Join("、", currentConflicts.Select(i => i.Name)) : "（冲突已变化）";
                        return new(ApplyStatus.Conflict,
                            "等待确认期间外部冲突的变量集合或数值已变化，未执行写入、未覆盖任何未确认值。最新涉及变量：" + names + "。",
                            currentConflicts.Select(i => i.Name).ToArray(),
                            Token: new ConflictToken(currentConflicts));
                    }
                }

                bool envWork = plan.Planned.Count > 0;
                bool ownershipChange = journal.Owned != plan.NextOwned ||
                    !MapEquals(journal.LastWritten, plan.NextLastWritten) ||
                    !MapEqualsNullable(journal.Snapshot, plan.NextSnapshot);
                bool configDirty = !cfg.Exists || cfg.Corrupted || cfg.Config != draft;

                if (!envWork && !ownershipChange && !configDirty)
                {
                    expectedRevision = journal.Revision;
                    return new(ApplyStatus.Success, "配置与环境变量均已一致，无需写入。", []);
                }

                long nextRevision = journal.Revision + 1;
                // Pure config-only changes (incl. confirmed corrupted-config backup) share the same
                // write-ahead journal + backup + rollback flow; never overwrite corrupted config directly.
                string? backupFullPath = cfg.Corrupted
                    ? Path.Combine(dataDir, "config.json.corrupt-" + DateTime.Now.ToString("yyyyMMddHHmmss", System.Globalization.CultureInfo.InvariantCulture) + "-" +
                        Guid.NewGuid().ToString("N")[..6] + ".bak")
                    : null;

                var pending = new PendingData
                {
                    PreBatch = plan.PreBatch,
                    Planned = plan.Planned,
                    HadPreviousConfig = cfg.Exists && !cfg.Corrupted && cfg.Config != null,
                    PreviousConfig = cfg.RawDto,
                    BackupName = backupFullPath != null ? Path.GetFileName(backupFullPath) : null
                };

                // Phase A: durable snapshot + write-ahead recovery record BEFORE touching HKCU.
                var phaseAJournal = journal with { Revision = nextRevision, Pending = pending };
                try { SaveJournal(phaseAJournal); }
                catch (Exception ex)
                {
                    return new(ApplyStatus.Failed,
                        "写入前保存恢复快照失败，未修改任何环境变量（" + ex.GetType().Name + "）。请检查磁盘空间与目录权限后重试。", []);
                }

                int mutations = 0;
                bool configReplaced = false;
                var writtenNames = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
                try
                {
                    foreach (var name in Names)
                    {
                        if (!plan.Planned.TryGetValue(name, out var target)) continue;
                        // Re-read right before writing this item: any change since PreBatch (even to our exact
                        // target) means an external writer touched it -> abort BEFORE registering this item.
                        EnvValue currentNow = env.Read(name);
                        if (!currentNow.Equals(plan.PreBatch[name]))
                            throw new ExternalChangeAbortException(name);

                        // Durable write-ahead per-item registration: only items persisted in AttemptedItems are
                        // ever eligible for post-failure/manual recovery. Never-attempted items stay unlisted.
                        pending.AttemptedItems.Add(name);
                        try { SaveJournal(phaseAJournal); }
                        catch
                        {
                            // WriteAtomic throw guarantees disk journal still has the previous AttemptedItems (without this item).
                            pending.AttemptedItems.Remove(name);
                            throw;
                        }

                        ApplyEnvValue(name, target);
                        writtenNames.Add(name);
                        mutations++;
                    }

                    if (backupFullPath != null) files.Move(configPath, backupFullPath);
                    WriteConfig(draft);
                    configReplaced = true;

                    var finalJournal = new LoadedJournal
                    {
                        Revision = nextRevision,
                        Owned = plan.NextOwned,
                        Snapshot = plan.NextSnapshot,
                        LastWritten = plan.NextLastWritten,
                        Pending = null
                    };
                    SaveJournal(finalJournal);
                    expectedRevision = nextRevision;

                    if (mutations > 0) SafeBroadcast();

                    var notes = new List<string>();
                    if (!draft.Enabled)
                    {
                        notes.Add("已停用并恢复仍由本应用控制的变量原值，通道配置已保留");
                        if (plan.PreservedExternal.Count > 0)
                            notes.Add("外部修改已保留（" + string.Join("、", plan.PreservedExternal) + "）");
                    }
                    else
                    {
                        notes.Add(envWork ? "已写入环境变量并广播一次" : "已更新接管记录（无差异变量未重写）");
                        if (plan.PreservedExternal.Count > 0)
                            notes.Add("已跳过保留外部值（" + string.Join("、", plan.PreservedExternal) + "）");
                        if (draft.Auth) notes.Add("含认证的 URL 已写入用户环境，同用户进程仍可读取");
                    }
                    if (backupFullPath != null)
                        notes.Add("损坏的原配置已备份为 " + Path.GetFileName(backupFullPath));
                    var successNote = !envWork && !ownershipChange
                        ? "已保存配置；当前环境变量无需改动"
                        : string.Join("；", notes);
                    return new(ApplyStatus.Success, successNote + "。", plan.PreservedExternal, mutations);
                }
                catch (Exception ex)
                {
                    // Synchronous rollback ONLY touches items actually written by this process in this batch
                    // (writtenNames). Unattempted items are never restored by planned value, so an external
                    // write that happens to equal our planned target is never mistaken for our write.
                    var failedRollback = new List<string>();
                    var preservedExternal = new List<string>();
                    bool envOk = TryRestorePreBatch(plan.PreBatch, plan.Planned, writtenNames, ref mutations, failedRollback, preservedExternal);
                    bool configOk = RestorePreviousConfig(backupFullPath, configReplaced, pending);
                    bool cleanSaved = false;
                    if (envOk && configOk)
                    {
                        try { SaveJournal(journal with { Revision = nextRevision, Pending = null }); cleanSaved = true; expectedRevision = nextRevision; }
                        catch { /* Phase A journal with Pending stays on disk for recovery. */ }
                    }

                    if (mutations > 0) SafeBroadcast();
                    expectedRevision = TryReadJournalRevisionQuietly();

                    if (ex is ExternalChangeAbortException raceEx)
                    {
                        string varList = (new[] { raceEx.VariableName }.Concat(failedRollback)).Distinct().ToArray().Length > 0
                            ? string.Join("、", new[] { raceEx.VariableName }.Concat(failedRollback).Distinct()) : raceEx.VariableName;
                        if (envOk && configOk)
                        {
                            string suffix = cleanSaved ? "" : "恢复记录仍保留，可点击「立即恢复」收尾。";
                            return new(ApplyStatus.Failed,
                                "检测到外部并发修改（变量：" + raceEx.VariableName + "），已终止本批次、保留外部改动并回滚本进程已写入的项。" + suffix,
                                [raceEx.VariableName], mutations, RolledBack: true);
                        }
                        return new(ApplyStatus.RollbackFailed,
                            "检测到外部并发修改（变量：" + raceEx.VariableName + "）后回滚未完成（涉及变量：" + varList + "）。恢复信息已保留，请点击「立即恢复」。",
                            failedRollback.Count > 0 ? failedRollback : [raceEx.VariableName], mutations, RolledBack: false);
                    }

                    if (envOk && configOk)
                    {
                        string suffix = cleanSaved ? "" : "恢复记录仍保留，可点击「立即恢复」完成收尾。";
                        return new(ApplyStatus.Failed,
                            "更改未完成，已回滚环境变量与配置（" + ex.GetType().Name + "）。" + suffix,
                            failedRollback, mutations, RolledBack: true);
                    }

                    return new(ApplyStatus.RollbackFailed,
                        "更改失败且部分回滚未完成" +
                        (failedRollback.Count > 0 ? "（涉及变量：" + string.Join("、", failedRollback) + "）" : "") +
                        "。恢复信息已完整保留，请点击「立即恢复」重试。",
                        failedRollback, mutations, RolledBack: false);
                }
            }
            finally { ExitMutex(); }
        }
    }

    // Explicit user-initiated recovery of an interrupted or failed transaction.
    public ApplyResult RecoverPending()
    {
        lock (gate)
        {
            if (!TryEnterMutex()) return BusyResult();
            try
            {
                LoadedJournal journal;
                try { journal = LoadJournal(); }
                catch
                {
                    return new(ApplyStatus.CorruptedState, "状态文件损坏，无法执行恢复；请先备份损坏的状态文件。", []);
                }
                if (journal.Pending == null)
                {
                    expectedRevision = journal.Revision;
                    return new(ApplyStatus.Success, "当前没有需要恢复的环境更改。", []);
                }

                var pending = journal.Pending;
                var preBatch = pending.PreBatch;
                var planned = pending.Planned;
                int mutations = 0;
                var failed = new List<string>();
                var preserved = new List<string>();
                // Durable recovery gate: ONLY items registered in AttemptedItems before our write are eligible.
                // Never-attempted planned items (even if a third party wrote our exact target into them) are skipped.
                bool envOk = TryRestorePreBatch(preBatch, planned, pending.AttemptedItems, ref mutations, failed, preserved);

                bool configOk = true;
                try
                {
                    if (pending.BackupName != null)
                    {
                        string? bak = ResolveBackupPath(pending.BackupName);
                        if (bak == null) throw new FormatException("非法备份文件名");
                        if (files.Exists(bak))
                        {
                            if (files.Exists(configPath)) files.Delete(configPath);
                            files.Move(bak, configPath);
                        }
                    }
                    else if (pending.HadPreviousConfig && pending.PreviousConfig != null)
                    {
                        var existing = LoadConfig();
                        if (existing.Corrupted || !ConfigMatchesDto(existing.Config, pending.PreviousConfig))
                            WriteConfigDto(pending.PreviousConfig);
                    }
                    else if (files.Exists(configPath))
                    {
                        files.Delete(configPath);
                    }
                }
                catch { configOk = false; }

                if (mutations > 0) SafeBroadcast();

                if (envOk && configOk)
                {
                    try
                    {
                        SaveJournal(journal with { Revision = journal.Revision + 1, Pending = null });
                        expectedRevision = journal.Revision + 1;
                        string msg = mutations > 0
                            ? "已完成恢复：环境变量已回滚到更改前状态并广播一次，原配置已恢复。"
                            : "环境变量已处于更改前状态，恢复记录已清理。";
                        if (preserved.Count > 0)
                            msg += "外部修改的变量已保留：" + string.Join("、", preserved) + "。";
                        return new(ApplyStatus.Success, msg, [], mutations);
                    }
                    catch (Exception ex)
                    {
                        expectedRevision = TryReadJournalRevisionQuietly();
                        return new(ApplyStatus.Failed,
                            "环境已回滚，但清理恢复记录失败（" + ex.GetType().Name + "），请再次点击「立即恢复」。", [], mutations, RolledBack: true);
                    }
                }

                expectedRevision = TryReadJournalRevisionQuietly();
                return new(ApplyStatus.RollbackFailed,
                    "恢复仍有部分未完成" + (failed.Count > 0 ? "（变量：" + string.Join("、", failed) + "）" : "") +
                    "，恢复信息已保留，可稍后再次点击「立即恢复」。",
                    failed, mutations, RolledBack: false);
            }
            finally { ExitMutex(); }
        }
    }

    // Only callable after explicit user confirmation in UI. Renames corrupted journal; never touches env.
    public ApplyResult BackupAndResetCorruptedState()
    {
        lock (gate)
        {
            if (!TryEnterMutex()) return BusyResult();
            try
            {
                if (!files.Exists(statePath))
                    return new(ApplyStatus.Success, "状态文件不存在，无需备份。", []);
                string backupName = "state.json.corrupt-" + DateTime.Now.ToString("yyyyMMddHHmmss") + "-" +
                    Guid.NewGuid().ToString("N")[..6] + ".bak";
                files.Move(statePath, Path.Combine(dataDir, backupName));
                expectedRevision = 0;
                return new(ApplyStatus.Success,
                    "损坏的状态文件已备份为 " + backupName + "；Windows 环境变量未做任何修改。下次启用将按当前环境重新快照。", []);
            }
            catch (Exception ex)
            {
                return new(ApplyStatus.Failed, "备份状态文件失败（" + ex.GetType().Name + "），请关闭占用该文件的程序后重试。", []);
            }
            finally { ExitMutex(); }
        }
    }

    // ---------- Planning ----------

    private sealed record PlanRow(string TargetDisplay, bool WouldWrite);

    private sealed class PlanResult
    {
        public List<string> UnsupportedNames = new();
        public List<string> ExternalConflictNames = new();
        public List<string> PreservedExternal = new();
        public Dictionary<string, EnvValue> PreBatch = new(StringComparer.OrdinalIgnoreCase);
        public Dictionary<string, EnvValue> Planned = new(StringComparer.OrdinalIgnoreCase);
        public Dictionary<string, EnvValue> NextLastWritten = new(StringComparer.OrdinalIgnoreCase);
        public bool NextOwned;
        public Dictionary<string, EnvValue>? NextSnapshot;
        public Dictionary<string, PlanRow> Rows = new(StringComparer.OrdinalIgnoreCase);
    }

    private static PlanResult ComputePlan(ProxyConfig draft, LoadedJournal journal,
        Dictionary<string, EnvValue> cur, ConflictMode conflictMode)
    {
        var plan = new PlanResult();
        // Enable/update refuses unsupported registry kinds so snapshots never hold unmanageable types.
        // Disable never refuses for them: they are externally changed, so they are preserved & relinquished.
        if (draft.Enabled)
            foreach (var name in Names)
                if (cur[name].Kind == EnvValueKind.Other)
                    plan.UnsupportedNames.Add(name);

        Dictionary<string, EnvValue> baseSnapshot = journal.Owned && journal.Snapshot != null
            ? new Dictionary<string, EnvValue>(journal.Snapshot, StringComparer.OrdinalIgnoreCase)
            : Names.ToDictionary(n => n, n => cur[n], StringComparer.OrdinalIgnoreCase);

        var workingLast = new Dictionary<string, EnvValue>(journal.LastWritten, StringComparer.OrdinalIgnoreCase);

        foreach (var name in Names)
        {
            var c = cur[name];
            bool inLast = journal.LastWritten.TryGetValue(name, out var lw);
            // On an owned session, an unowned variable that diverged from its pre-enable snapshot is an
            // external change too (unless it already equals our desired target): never silently overwrite.
            bool extModified = inLast ? !c.Equals(lw)
                : journal.Owned && !c.Equals(baseSnapshot[name]);

            string? want = null;
            if (draft.Enabled)
            {
                if (name == "HTTP_PROXY" || name == "HTTPS_PROXY") want = draft.Http ? draft.HttpUrl : null;
                else if (name == "ALL_PROXY") want = draft.Socks ? draft.SocksUrl : null;
                else if (!string.IsNullOrWhiteSpace(draft.Bypass) && draft.BypassValid) want = draft.Bypass.Trim();
            }

            if (want != null)
            {
                var tv = EnvValue.Of(want, EnvValueKind.String);
                if (extModified)
                {
                    plan.ExternalConflictNames.Add(name);
                    if (conflictMode == ConflictMode.Fail)
                    {
                        plan.Rows[name] = new("外部已修改 · 应用时需确认", false);
                    }
                    else if (conflictMode == ConflictMode.KeepExternal)
                    {
                        workingLast.Remove(name);
                        plan.PreservedExternal.Add(name);
                        plan.Rows[name] = new("保留外部修改（不再接管）", false);
                    }
                    else
                    {
                        workingLast[name] = tv;
                        bool needWrite = !c.Equals(tv);
                        if (needWrite) { plan.PreBatch[name] = c; plan.Planned[name] = tv; }
                        plan.Rows[name] = new(SecretMask.Mask(want), needWrite);
                    }
                }
                else
                {
                    workingLast[name] = tv;
                    bool needWrite = !c.Equals(tv);
                    if (needWrite) { plan.PreBatch[name] = c; plan.Planned[name] = tv; }
                    plan.Rows[name] = new(SecretMask.Mask(want), needWrite);
                }
            }
            else if (!inLast)
            {
                plan.Rows[name] = new("不改动（未接管）", false);
            }
            else if (extModified)
            {
                if (draft.Enabled)
                    plan.ExternalConflictNames.Add(name);

                if (draft.Enabled && conflictMode == ConflictMode.Overwrite)
                {
                    var orig = baseSnapshot[name];
                    workingLast.Remove(name);
                    bool needWrite = !c.Equals(orig);
                    if (needWrite) { plan.PreBatch[name] = c; plan.Planned[name] = orig; }
                    plan.Rows[name] = new(DescribeOriginalWithPrefix(orig, "覆盖外部修改并"), needWrite);
                }
                else if (!draft.Enabled || conflictMode == ConflictMode.KeepExternal)
                {
                    workingLast.Remove(name);
                    plan.PreservedExternal.Add(name);
                    plan.Rows[name] = new("保留外部修改", false);
                }
                else
                {
                    plan.Rows[name] = new("外部已修改 · 应用时需确认", false);
                }
            }
            else
            {
                var orig = baseSnapshot[name];
                workingLast.Remove(name);
                bool needWrite = !c.Equals(orig);
                if (needWrite) { plan.PreBatch[name] = c; plan.Planned[name] = orig; }
                plan.Rows[name] = new(needWrite ? SecretMask.DescribeOriginal(orig) : "已为接管前原值", needWrite);
            }
        }

        plan.NextLastWritten = workingLast;
        plan.NextOwned = workingLast.Count > 0;
        plan.NextSnapshot = plan.NextOwned ? baseSnapshot : null;
        return plan;
    }

    private static string DescribeOriginalWithPrefix(EnvValue value, string prefix) =>
        prefix + "：" + SecretMask.DescribeOriginal(value);

    // ---------- Persistence helpers ----------

    private sealed class PendingData
    {
        public Dictionary<string, EnvValue> PreBatch { get; set; } = new(StringComparer.OrdinalIgnoreCase);
        public Dictionary<string, EnvValue> Planned { get; set; } = new(StringComparer.OrdinalIgnoreCase);
        public HashSet<string> AttemptedItems { get; set; } = new(StringComparer.OrdinalIgnoreCase);
        public bool HadPreviousConfig { get; set; }
        public ConfigDto? PreviousConfig { get; set; }
        public string? BackupName { get; set; }
    }

    private static List<ConflictItem> BuildConflictItems(PlanResult plan, Dictionary<string, EnvValue> cur)
    {
        var set = new HashSet<string>(plan.ExternalConflictNames, StringComparer.OrdinalIgnoreCase);
        return Names.Where(set.Contains).Select(n => new ConflictItem(n, cur[n])).ToList();
    }

    private static bool ConflictTokenMatches(ConflictToken token, List<ConflictItem> current)
    {
        if (token.Items.Count != current.Count) return false;
        for (int i = 0; i < current.Count; i++)
        {
            if (!string.Equals(token.Items[i].Name, current[i].Name, StringComparison.OrdinalIgnoreCase)) return false;
            if (!token.Items[i].ExpectedCurrent.Equals(current[i].ExpectedCurrent)) return false;
        }
        return true;
    }

    private sealed record LoadedJournal
    {
        public long Revision { get; init; }
        public bool Owned { get; init; }
        public Dictionary<string, EnvValue>? Snapshot { get; init; }
        public Dictionary<string, EnvValue> LastWritten { get; init; } = new(StringComparer.OrdinalIgnoreCase);
        public PendingData? Pending { get; init; }
        public static LoadedJournal Empty => new();
    }

    private sealed record ConfigLoad(ProxyConfig? Config, ConfigDto? RawDto, bool Exists, bool Corrupted);

    private ConfigLoad LoadConfig()
    {
        if (!files.Exists(configPath)) return new(null, null, false, false);
        try
        {
            var dto = JsonSerializer.Deserialize(files.ReadAllText(configPath), AppJsonContext.Default.ConfigDto)
                ?? throw new FormatException();
            if (dto.Version != 2 || dto.HttpHost == null || dto.HttpPort == null || dto.SocksHost == null ||
                dto.SocksPort == null || dto.Bypass == null || dto.Theme == null ||
                (dto.Scheme != "socks5" && dto.Scheme != "socks5h") ||
                (dto.Theme != "system" && dto.Theme != "light" && dto.Theme != "dark"))
                throw new FormatException();

            string user = "", pass = "";
            if (!string.IsNullOrEmpty(dto.AuthProtected))
            {
                var cred = JsonSerializer.Deserialize(protector.Unprotect(dto.AuthProtected), AppJsonContext.Default.CredentialsDto)
                    ?? throw new FormatException();
                if (cred.U == null || cred.P == null) throw new FormatException();
                user = cred.U;
                pass = cred.P;
            }
            dto.UsernamePlain = user;
            dto.PasswordPlain = pass;
            var cfg = new ProxyConfig(dto.Enabled, dto.Http, new Endpoint(dto.HttpHost, dto.HttpPort),
                dto.Socks, dto.Scheme, dto.Reuse, new Endpoint(dto.SocksHost, dto.SocksPort),
                dto.Bypass, dto.Auth, user, pass, dto.Theme);
            return new(cfg, dto, true, false);
        }
        catch
        {
            return new(null, null, true, true);
        }
    }

    private ConfigDto BuildConfigDto(ProxyConfig c) => new()
    {
        Version = 2,
        Enabled = c.Enabled,
        Http = c.Http,
        HttpHost = c.HttpAddress.Host,
        HttpPort = c.HttpAddress.Port,
        Socks = c.Socks,
        Scheme = c.SchemeNormalized,
        Reuse = c.Reuse,
        SocksHost = c.SocksAddress.Host,
        SocksPort = c.SocksAddress.Port,
        Bypass = c.Bypass,
        Auth = c.Auth,
        Theme = c.Theme is "light" or "dark" ? c.Theme : "system",
        UsernamePlain = c.Username,
        PasswordPlain = c.Password
    };

    private void WriteConfig(ProxyConfig c) => WriteConfigDto(BuildConfigDto(c));

    private void WriteConfigDto(ConfigDto dto)
    {
        var copy = new ConfigDto
        {
            Version = 2,
            Enabled = dto.Enabled,
            Http = dto.Http,
            HttpHost = dto.HttpHost,
            HttpPort = dto.HttpPort,
            Socks = dto.Socks,
            Scheme = dto.Scheme,
            Reuse = dto.Reuse,
            SocksHost = dto.SocksHost,
            SocksPort = dto.SocksPort,
            Bypass = dto.Bypass,
            Auth = dto.Auth,
            Theme = dto.Theme
        };
        if (dto.UsernamePlain.Length + dto.PasswordPlain.Length > 0)
            copy.AuthProtected = protector.Protect(JsonSerializer.Serialize(
                new CredentialsDto { U = dto.UsernamePlain, P = dto.PasswordPlain }, AppJsonContext.Default.CredentialsDto));
        files.WriteAtomic(configPath, JsonSerializer.Serialize(copy, AppJsonContext.Default.ConfigDto));
    }

    private StoredValueDto ToStoredDto(EnvValue v)
    {
        if (v.Kind == EnvValueKind.Other) throw new InvalidOperationException("不支持持久化非字符串类型。");
        return new StoredValueDto
        {
            Exists = v.Exists,
            Kind = v.Kind == EnvValueKind.ExpandString ? 2 : 1,
            ProtectedValue = v.Exists ? protector.Protect(v.Value) : null
        };
    }

    private EnvValue FromStoredDto(StoredValueDto? dto, bool allowMissing)
    {
        if (dto == null) throw new FormatException();
        if (dto.Kind != 1 && dto.Kind != 2) throw new FormatException();
        var kind = dto.Kind == 2 ? EnvValueKind.ExpandString : EnvValueKind.String;
        if (!dto.Exists)
        {
            if (!allowMissing || dto.ProtectedValue != null) throw new FormatException();
            return EnvValue.Missing;
        }
        if (dto.ProtectedValue == null) throw new FormatException();
        return new EnvValue(true, protector.Unprotect(dto.ProtectedValue), kind);
    }

    private Dictionary<string, EnvValue> ReadStoredMap(Dictionary<string, StoredValueDto>? map, bool allowMissing, bool requireAllFour = false)
    {
        if (map == null) throw new FormatException();
        if (requireAllFour && map.Count != 4) throw new FormatException();
        var result = new Dictionary<string, EnvValue>(StringComparer.OrdinalIgnoreCase);
        foreach (var kv in map)
        {
            string? canonical = Names.FirstOrDefault(n => string.Equals(n, kv.Key, StringComparison.OrdinalIgnoreCase));
            if (canonical == null) throw new FormatException();
            result[canonical] = FromStoredDto(kv.Value, allowMissing);
        }
        if (requireAllFour && result.Count != 4) throw new FormatException();
        return result;
    }

    private LoadedJournal LoadJournal()
    {
        if (!files.Exists(statePath)) return LoadedJournal.Empty;
        var dto = JsonSerializer.Deserialize(files.ReadAllText(statePath), AppJsonContext.Default.JournalDto)
            ?? throw new FormatException();
        if (dto.Version != 1 || dto.LastWritten == null || dto.Revision < 0) throw new FormatException();

        var lastWritten = ReadStoredMap(dto.LastWritten, false);
        if (!dto.Owned && lastWritten.Count > 0) throw new FormatException();
        var snapshot = dto.Snapshot == null ? null : ReadStoredMap(dto.Snapshot, true, true);
        if (dto.Owned && snapshot == null) throw new FormatException();

        PendingData? pending = null;
        if (dto.Pending != null)
        {
            var pre = ReadStoredMap(dto.Pending.PreBatch, true);
            var planned = ReadStoredMap(dto.Pending.Planned, true);
            if (pre.Count != planned.Count || pre.Keys.Any(k => !planned.ContainsKey(k))) throw new FormatException();
            if (dto.Pending.HadPreviousConfig && dto.Pending.PreviousConfig == null) throw new FormatException();
            if (dto.Pending.BackupName != null && !IsValidBackupName(dto.Pending.BackupName)) throw new FormatException();
            if (dto.Pending.AttemptedItems == null) throw new FormatException();
            var attempted = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
            foreach (var item in dto.Pending.AttemptedItems)
            {
                string? canonical = Names.FirstOrDefault(n => string.Equals(n, item, StringComparison.OrdinalIgnoreCase));
                if (canonical == null || !planned.ContainsKey(canonical) || !pre.ContainsKey(canonical)) throw new FormatException();
                attempted.Add(canonical);
            }
            pending = new PendingData
            {
                PreBatch = pre,
                Planned = planned,
                AttemptedItems = attempted,
                HadPreviousConfig = dto.Pending.HadPreviousConfig,
                PreviousConfig = dto.Pending.PreviousConfig,
                BackupName = dto.Pending.BackupName
            };
            // Validate PreviousConfig auth ciphertext decrypts now, so recovery never fails unexpectedly.
            if (dto.Pending.PreviousConfig != null)
            {
                var pc = dto.Pending.PreviousConfig;
                if (pc.HttpHost == null || pc.HttpPort == null || pc.SocksHost == null || pc.SocksPort == null ||
                    pc.Scheme == null || pc.Bypass == null || pc.Theme == null) throw new FormatException();
                if (!string.IsNullOrEmpty(pc.AuthProtected))
                {
                    var cred = JsonSerializer.Deserialize(protector.Unprotect(pc.AuthProtected), AppJsonContext.Default.CredentialsDto);
                    if (cred == null || cred.U == null || cred.P == null) throw new FormatException();
                    pc.UsernamePlain = cred.U;
                    pc.PasswordPlain = cred.P;
                }
            }
        }

        return new LoadedJournal
        {
            Revision = dto.Revision,
            Owned = dto.Owned,
            Snapshot = snapshot,
            LastWritten = lastWritten,
            Pending = pending
        };
    }

    private static Dictionary<string, StoredValueDto> WriteStoredMap(Dictionary<string, EnvValue> map,
        Func<EnvValue, StoredValueDto> convert) =>
        map.ToDictionary(kv => kv.Key, kv => convert(kv.Value), StringComparer.OrdinalIgnoreCase);

    private void SaveJournal(LoadedJournal j)
    {
        var dto = new JournalDto
        {
            Version = 1,
            Revision = j.Revision,
            Owned = j.Owned,
            Snapshot = j.Snapshot == null ? null : WriteStoredMap(j.Snapshot, ToStoredDto),
            LastWritten = WriteStoredMap(j.LastWritten, ToStoredDto),
            Pending = j.Pending == null ? null : new PendingDto
            {
                PreBatch = WriteStoredMap(j.Pending.PreBatch, ToStoredDto),
                Planned = WriteStoredMap(j.Pending.Planned, ToStoredDto),
                AttemptedItems = Names.Where(n => j.Pending.AttemptedItems.Contains(n)).ToList(),
                HadPreviousConfig = j.Pending.HadPreviousConfig,
                PreviousConfig = j.Pending.PreviousConfig,
                BackupName = j.Pending.BackupName
            }
        };
        files.WriteAtomic(statePath, JsonSerializer.Serialize(dto, AppJsonContext.Default.JournalDto));
    }

    private long TryReadJournalRevisionQuietly()
    {
        try
        {
            if (!files.Exists(statePath)) return 0;
            using var doc = JsonDocument.Parse(files.ReadAllText(statePath));
            if (doc.RootElement.TryGetProperty("revision", out var el) && el.TryGetInt64(out long rev) && rev >= 0)
                return rev;
            return 0;
        }
        catch { return 0; }
    }

    private static bool ConfigMatchesDto(ProxyConfig? cfg, ConfigDto dto) =>
        cfg != null &&
        cfg.Enabled == dto.Enabled && cfg.Http == dto.Http &&
        cfg.HttpAddress.Host == dto.HttpHost && cfg.HttpAddress.Port == dto.HttpPort &&
        cfg.Socks == dto.Socks && cfg.Scheme == dto.Scheme && cfg.Reuse == dto.Reuse &&
        cfg.SocksAddress.Host == dto.SocksHost && cfg.SocksAddress.Port == dto.SocksPort &&
        cfg.Bypass == dto.Bypass && cfg.Auth == dto.Auth && cfg.Theme == dto.Theme &&
        cfg.Username == dto.UsernamePlain && cfg.Password == dto.PasswordPlain;

    private static bool IsValidBackupName(string name) =>
        name.Length <= 80 && !name.Contains('/') && !name.Contains('\\') && !name.Contains(':') &&
        string.Equals(Path.GetFileName(name), name, StringComparison.Ordinal) &&
        System.Text.RegularExpressions.Regex.IsMatch(name,
            @"\Aconfig\.json\.corrupt-[0-9]{14}-[0-9a-f]{6}\.bak\z",
            System.Text.RegularExpressions.RegexOptions.CultureInvariant);

    // Containment + pattern check: backup files can only ever be plain files directly inside dataDir.
    private string? ResolveBackupPath(string? backupName)
    {
        if (string.IsNullOrEmpty(backupName) || !IsValidBackupName(backupName)) return null;
        string full = Path.GetFullPath(Path.Combine(dataDir, backupName));
        string prefix = Path.GetFullPath(dataDir).TrimEnd(Path.DirectorySeparatorChar) + Path.DirectorySeparatorChar;
        return full.StartsWith(prefix, StringComparison.OrdinalIgnoreCase) ? full : null;
    }

    private bool RestorePreviousConfig(string? backupFullPath, bool configReplaced, PendingData pending)
    {
        try
        {
            if (backupFullPath != null)
            {
                // backupFullPath is a fresh unique name generated this run: if it exists on disk, we moved the
                // original config there (covers Move succeeding before a throw, or crash before rollback).
                if (files.Exists(backupFullPath))
                {
                    if (files.Exists(configPath)) files.Delete(configPath);
                    files.Move(backupFullPath, configPath);
                }
                return true;
            }
            // WriteConfigAtomic failure guarantees config.json was not replaced; do not rewrite it needlessly.
            if (!configReplaced) return true;
            if (pending.HadPreviousConfig && pending.PreviousConfig != null)
            {
                var existing = LoadConfig();
                if (existing.Corrupted || !ConfigMatchesDto(existing.Config, pending.PreviousConfig))
                    WriteConfigDto(pending.PreviousConfig);
                return true;
            }
            if (!pending.HadPreviousConfig && files.Exists(configPath))
            {
                files.Delete(configPath);
            }
            return true;
        }
        catch { return false; }
    }

    private bool TryRestorePreBatch(Dictionary<string, EnvValue> preBatch, Dictionary<string, EnvValue> planned,
        HashSet<string>? onlyWritten, ref int mutations, List<string> failedNames, List<string> preservedNames)
    {
        bool ok = true;
        foreach (var name in Names)
        {
            if (!preBatch.TryGetValue(name, out var pre)) continue;
            if (onlyWritten != null && !onlyWritten.Contains(name)) continue;
            planned.TryGetValue(name, out var planTarget);
            EnvValue now;
            try { now = env.Read(name); }
            catch { ok = false; failedNames.Add(name); continue; }

            if (now.Equals(pre)) continue;
            if (planTarget != null && now.Equals(planTarget))
            {
                try { ApplyEnvValue(name, pre); mutations++; }
                catch { ok = false; failedNames.Add(name); }
            }
            else
            {
                // External change since our write: never clobber external values.
                preservedNames.Add(name);
            }
        }
        return ok;
    }

    private void ApplyEnvValue(string name, EnvValue v)
    {
        if (v.Exists)
        {
            if (v.Kind == EnvValueKind.Other) throw new InvalidOperationException("不支持的注册表类型");
            env.Write(name, v.Value, v.Kind);
        }
        else env.Delete(name);
    }

    private static bool MapEquals(Dictionary<string, EnvValue> a, Dictionary<string, EnvValue> b)
    {
        if (a.Count != b.Count) return false;
        foreach (var kv in a)
            if (!b.TryGetValue(kv.Key, out var bv) || !kv.Value.Equals(bv)) return false;
        return true;
    }

    private static bool MapEqualsNullable(Dictionary<string, EnvValue>? a, Dictionary<string, EnvValue>? b)
    {
        if (a == null || b == null) return a == null && b == null;
        return MapEquals(a, b);
    }

    private bool TryEnterMutex()
    {
        try { return mutex.WaitOne(lockTimeout); }
        catch (AbandonedMutexException) { return true; }
        catch { return false; }
    }

    private void ExitMutex()
    {
        try { mutex.ReleaseMutex(); } catch { }
    }

    private void SafeBroadcast()
    {
        try { broadcaster.Broadcast(); } catch { }
    }

    private static ApplyResult BusyResult() =>
        new(ApplyStatus.Busy, "另一个应用实例正在修改环境变量或状态，本次未执行写入。请稍后重试。", []);

    private sealed class ExternalChangeAbortException(string variableName) : Exception
    {
        public string VariableName { get; } = variableName;
    }
}
internal sealed class StoredValueDto
{
    public bool Exists { get; set; }
    public int Kind { get; set; }
    public string? ProtectedValue { get; set; }
}

internal sealed class CredentialsDto
{
    public string U { get; set; } = "";
    public string P { get; set; } = "";
}

internal sealed class ConfigDto
{
    public int Version { get; set; } = 2;
    public bool Enabled { get; set; }
    public bool Http { get; set; }
    public string HttpHost { get; set; } = "";
    public string HttpPort { get; set; } = "";
    public bool Socks { get; set; }
    public string Scheme { get; set; } = "socks5h";
    public bool Reuse { get; set; }
    public string SocksHost { get; set; } = "";
    public string SocksPort { get; set; } = "";
    public string Bypass { get; set; } = "";
    public bool Auth { get; set; }
    public string Theme { get; set; } = "system";
    public string? AuthProtected { get; set; }

    [JsonIgnore] public string UsernamePlain { get; set; } = "";
    [JsonIgnore] public string PasswordPlain { get; set; } = "";
}

internal sealed class PendingDto
{
    public Dictionary<string, StoredValueDto> PreBatch { get; set; } = new();
    public Dictionary<string, StoredValueDto> Planned { get; set; } = new();
    public List<string> AttemptedItems { get; set; } = new();
    public bool HadPreviousConfig { get; set; }
    public ConfigDto? PreviousConfig { get; set; }
    public string? BackupName { get; set; }
}

internal sealed class JournalDto
{
    public int Version { get; set; } = 1;
    public long Revision { get; set; }
    public bool Owned { get; set; }
    public Dictionary<string, StoredValueDto>? Snapshot { get; set; }
    public Dictionary<string, StoredValueDto> LastWritten { get; set; } = new();
    public PendingDto? Pending { get; set; }
}

[JsonSourceGenerationOptions(WriteIndented = true, PropertyNamingPolicy = JsonKnownNamingPolicy.CamelCase, PropertyNameCaseInsensitive = true)]
[JsonSerializable(typeof(ConfigDto))]
[JsonSerializable(typeof(CredentialsDto))]
[JsonSerializable(typeof(JournalDto))]
internal sealed partial class AppJsonContext : JsonSerializerContext;
