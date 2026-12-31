#!/usr/bin/env dotnet
#:property TargetFramework=net10.0-windows10.0.19041.0
#:include ../src/ProxyEnv.App/ProxyConfig.cs
#:include ../src/ProxyEnv.App/Core/EnvPrimitives.cs
#:include ../src/ProxyEnv.App/Core/PlatformAdapters.cs
#:include ../src/ProxyEnv.App/Core/ProxyEngine.cs
using Microsoft.Win32;
using ProxyEnv;
using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Security.Cryptography;
using System.Text;
using System.Text.Json;
using System.Text.Json.Nodes;
using System.Threading;
using System.Threading.Tasks;

return TestSuite.RunAll();

internal sealed class TempDir : IDisposable
{
    public string Path { get; } = System.IO.Path.Combine(System.IO.Path.GetTempPath(), "ProxyEnv2Tests", Guid.NewGuid().ToString("N"));

    public TempDir() => Directory.CreateDirectory(Path);

    public void Dispose()
    {
        try { if (Directory.Exists(Path)) Directory.Delete(Path, true); } catch { }
    }
}

// Case-insensitive value names like Windows registry, exact ordinal values, operation logs without values.
internal sealed class MemoryEnvironmentStore : IEnvironmentStore
{
    private readonly object sync = new();
    private readonly Dictionary<string, (string ActualName, EnvValue Value)> values = new(StringComparer.OrdinalIgnoreCase);

    public int WriteCalls;
    public int DeleteCalls;
    public int ActiveMutations;
    public int MaxActiveMutations;
    public int WriteDelayMs;
    public Func<string, EnvValue, Exception?>? FailOnWrite;
    public Func<string, Exception?>? FailOnDelete = null;
    public Action<string, EnvValue>? AfterMutate = null;

    public Dictionary<string, int> WriteCountByName = new(StringComparer.OrdinalIgnoreCase);
    public Dictionary<string, int> DeleteCountByName = new(StringComparer.OrdinalIgnoreCase);

    // Simulates an external writer directly in registry: bypasses engine write counters and hooks.
    public void Seed(string name, EnvValue value)
    {
        lock (sync)
        {
            string actual = values.TryGetValue(name, out var existing) ? existing.ActualName : name;
            values[name] = (actual, value);
        }
    }

    public EnvValue Read(string name)
    {
        lock (sync) return values.TryGetValue(name, out var v) ? v.Value : EnvValue.Missing;
    }

    public int TotalMutations => WriteCalls + DeleteCalls;

    public void Write(string name, string value, EnvValueKind kind)
    {
        var attempted = new EnvValue(true, value, kind);
        int active = Interlocked.Increment(ref ActiveMutations);
        TrackMax(active);
        try
        {
            if (WriteDelayMs > 0) Thread.Sleep(WriteDelayMs);
            Exception? error = FailOnWrite?.Invoke(name, attempted);
            if (error != null) throw error;
            lock (sync)
            {
                string actual = values.TryGetValue(name, out var existing) ? existing.ActualName : name;
                values[name] = (actual, attempted);
                WriteCountByName[name] = WriteCountByName.TryGetValue(name, out int c) ? c + 1 : 1;
                WriteCalls++;
            }
            AfterMutate?.Invoke(name, attempted);
        }
        finally { Interlocked.Decrement(ref ActiveMutations); }
    }

    public void Delete(string name)
    {
        int active = Interlocked.Increment(ref ActiveMutations);
        TrackMax(active);
        try
        {
            if (WriteDelayMs > 0) Thread.Sleep(WriteDelayMs);
            Exception? error = FailOnDelete?.Invoke(name);
            if (error != null) throw error;
            lock (sync)
            {
                values.Remove(name);
                DeleteCountByName[name] = DeleteCountByName.TryGetValue(name, out int c) ? c + 1 : 1;
                DeleteCalls++;
            }
            AfterMutate?.Invoke(name, EnvValue.Missing);
        }
        finally { Interlocked.Decrement(ref ActiveMutations); }
    }

    public Dictionary<string, EnvValue> SnapshotAll()
    {
        lock (sync) return values.ToDictionary(kv => kv.Key, kv => kv.Value.Value, StringComparer.OrdinalIgnoreCase);
    }

    private void TrackMax(int candidate)
    {
        while (true)
        {
            int cur = Volatile.Read(ref MaxActiveMutations);
            if (candidate <= cur || Interlocked.CompareExchange(ref MaxActiveMutations, candidate, cur) == cur) return;
        }
    }
}

internal sealed class RecordingBroadcaster : IEnvironmentBroadcaster
{
    private int count;
    public int Count => Volatile.Read(ref count);
    public void Broadcast() => Interlocked.Increment(ref count);
}

internal sealed class FaultFileStore : IFileStore
{
    private readonly IFileStore inner = new PhysicalFileStore();
    private readonly Dictionary<string, int> attempts = new(StringComparer.OrdinalIgnoreCase);
    public Func<string, int, Exception?>? FailOnWriteAtomic;
    public Func<string, string, Exception?>? FailOnMove = null;
    public Func<string, string, Exception?>? AfterMove = null;
    public Func<string, string, int, Exception?>? FailOnWriteContent = null;
    public List<string> WrittenPaths = new();

    public bool Exists(string path) => inner.Exists(path);
    public string ReadAllText(string path) => inner.ReadAllText(path);
    public void Delete(string path) => inner.Delete(path);
    public void Move(string sourcePath, string destPath)
    {
        var before = FailOnMove?.Invoke(sourcePath, destPath);
        if (before != null) throw before;
        inner.Move(sourcePath, destPath);
        var after = AfterMove?.Invoke(sourcePath, destPath);
        if (after != null) throw after;
    }

    public void WriteAtomic(string path, string content)
    {
        int attempt;
        lock (attempts)
        {
            attempt = attempts.TryGetValue(path, out int n) ? n + 1 : 1;
            attempts[path] = attempt;
        }
        var error = FailOnWriteContent?.Invoke(path, content, attempt) ?? FailOnWriteAtomic?.Invoke(path, attempt);
        if (error != null) throw error;
        inner.WriteAtomic(path, content);
        lock (WrittenPaths) WrittenPaths.Add(path);
    }
}

internal sealed class World : IDisposable
{
    public TempDir Temp = new();
    public string DataDir => System.IO.Path.Combine(Temp.Path, "Data");
    public MemoryEnvironmentStore Env = new();
    public RecordingBroadcaster Broadcast = new();
    public FaultFileStore Files = new();
    public DpapiProtector Protector = new();
    public ProxyEngine Engine;

    public World(EngineOptions? options = null, string envSubKey = "Environment")
    {
        Engine = new ProxyEngine(Env, Broadcast, Protector, Files, DataDir, envSubKey, options);
    }

    public void RecreateEngine()
    {
        Engine.Dispose();
        Engine = new ProxyEngine(Env, Broadcast, Protector, Files, DataDir, "Environment");
    }

    public string ConfigPath => System.IO.Path.Combine(DataDir, "config.json");
    public string StatePath => System.IO.Path.Combine(DataDir, "state.json");

    public void Dispose()
    {
        Engine.Dispose();
        Temp.Dispose();
    }
}

internal static class TestSuite
{
    private static int passed;

    public static int RunAll()
    {
        Console.OutputEncoding = Encoding.UTF8;
        var realEnvBefore = FingerprintRealEnvironment();

        Run("1. Startup has zero env/file writes, defaults, masked external view", StartupHasZeroWrites);
        Run("2. Save, restart restore, draft vs saved separation", SaveRestartAndRecovery);
        Run("3. Four-variable write, diff-only update, disable restore", FourVariablesWriteDiffOnlyAndDisable);
        Run("4. Original missing/empty/REG_SZ/REG_EXPAND_SZ/case restore + unsupported kind refusal", OriginalKindsRestoreAndUnsupported);
        Run("5. External changes preserved, conflicts explicit, never misrecorded", ExternalChangesPreservedAndConflicts);
        Run("6. Partial write / rollback failure / pre & post persistence failure / recovery", PersistenceAndRollbackFailures);
        Run("7. Concurrency: mutex busy, stale revision, parallel multi-instance", ConcurrencyChecks);
        Run("8. DPAPI credential/snapshot encryption and preview/error masking", CredentialsAndMasking);
        Run("9. Corrupted config/snapshot prompt, no silent overwrite, backup", CorruptionHandling);
        Run("10. Real registry adapter on isolated HKCU subkey", IsolatedRealRegistryAdapter);
        Run("11. Isolation options fail-closed pairing/namespace/directory rules + BackupName traversal", IsolationFailClosedAndBackupName);
        Run("12. Config-only confirmed corrupted backup & failure recovery", ConfigOnlyCorruptedBackupFlow);
        Run("13. Write baseline stability (B edit -> A commit -> B refresh/apply refused -> reload) + conflict-only Apply", BaselineStabilityAndConflictApply);
        Run("14. TOCTOU pre-write re-read abort, written-only rollback, disable races, non-string preserve on disable", RaceWindowsAndNonStringDisable);
        Run("15. Conflict confirmation token binds exact set and per-variable external values", ConflictTokenBinding);
        Run("16. Durable AttemptedItems gate for post-failure recovery (never-attempted items never restored)", AttemptedItemsRecoveryGate);

        var realEnvAfter = FingerprintRealEnvironment();
        Check(realEnvBefore.names.SequenceEqual(realEnvAfter.names) && realEnvBefore.hashes.SequenceEqual(realEnvAfter.hashes),
            "real HKCU\\Environment must remain completely unchanged");
        Console.WriteLine($"Real HKCU\\Environment unchanged: True (value count {realEnvBefore.names.Length}).");
        Console.WriteLine($"All {passed} Phase 2 checks passed.");
        return 0;
    }

    private static void Run(string name, Action test)
    {
        try
        {
            test();
            passed++;
            Console.WriteLine("[PASS] " + name);
        }
        catch (Exception ex)
        {
            Console.Error.WriteLine("[FAIL] " + name + " -> " + ex.GetType().Name + ": " + ex.Message);
            throw;
        }
    }

    private static void Check(bool condition, string scenario)
    {
        if (!condition) throw new Exception("Assertion failed: " + scenario);
    }

    private static (string[] names, string[] hashes) FingerprintRealEnvironment()
    {
        using var key = Registry.CurrentUser.OpenSubKey("Environment", false);
        if (key == null) return ([], []);
        var names = key.GetValueNames().OrderBy(x => x, StringComparer.Ordinal).ToArray();
        var hashes = new List<string>();
        foreach (var name in names)
        {
            var kind = key.GetValueKind(name);
            byte[] data;
            if (kind == RegistryValueKind.String || kind == RegistryValueKind.ExpandString)
            {
                var s = key.GetValue(name, "", RegistryValueOptions.DoNotExpandEnvironmentNames) as string ?? "";
                data = Encoding.UTF8.GetBytes(((int)kind) + "|" + name.ToUpperInvariant() + "|" + s);
            }
            else data = Encoding.UTF8.GetBytes(((int)kind) + "|" + name.ToUpperInvariant() + "|nonstring");
            hashes.Add(Convert.ToHexString(SHA256.HashData(data)));
        }
        return (names, hashes.ToArray());
    }

    private static ProxyConfig BaseConfig() => new(true, true, new Endpoint("127.0.0.1", "7890"), true,
        "socks5h", true, new Endpoint("localhost", "7890"), "localhost,127.0.0.1", false);

    // Prompts with Fail to obtain the exact ConflictToken, then confirms with that bound token (same as UI).
    private static ApplyResult ApplyConfirmed(ProxyEngine engine, ProxyConfig draft, ConflictMode mode, bool confirmConfigBackup = false)
    {
        if (mode == ConflictMode.Fail) return engine.Apply(draft, ConflictMode.Fail, confirmConfigBackup);
        var prompt = engine.Apply(draft, ConflictMode.Fail, confirmConfigBackup);
        return engine.Apply(draft, mode, confirmConfigBackup, confirmedConflict: prompt.Token);
    }

    private static bool TryCreateJunction(string linkPath, string targetDir)
    {
        try
        {
            var psi = new System.Diagnostics.ProcessStartInfo("cmd.exe", $"/c mklink /J \"{linkPath}\" \"{targetDir}\"")
            { UseShellExecute = false, CreateNoWindow = true, RedirectStandardOutput = true, RedirectStandardError = true };
            using var p = System.Diagnostics.Process.Start(psi)!;
            p.WaitForExit(5000);
            return p.ExitCode == 0 && Directory.Exists(linkPath);
        }
        catch { return false; }
    }

    [System.Runtime.InteropServices.DllImport("kernel32.dll", CharSet = System.Runtime.InteropServices.CharSet.Unicode, SetLastError = true)]
    private static extern int GetShortPathNameW(string lpszLongPath, StringBuilder lpszShortPath, int cchBuffer);

    [System.Runtime.InteropServices.DllImport("kernel32.dll", CharSet = System.Runtime.InteropServices.CharSet.Unicode, SetLastError = true)]
    private static extern bool CreateHardLinkW(string lpFileName, string lpExistingFileName, IntPtr lpSecurityAttributes);

    private static void StartupHasZeroWrites()
    {
        using var w = new World();
        w.Env.Seed("HTTP_PROXY", EnvValue.Of("http://ExternalUser_aaa111:ExternalPass_bbb222@external.invalid:3128"));
        w.Env.Seed("NO_PROXY", EnvValue.Of(""));
        w.Env.Seed("PATH", EnvValue.Of("C:\\Sentinel"));

        // Decoy legacy config outside our independent data directory must never be read or touched.
        string legacyDir = System.IO.Path.Combine(w.Temp.Path, "LegacyRoamingProxyEnv");
        Directory.CreateDirectory(legacyDir);
        string legacyFile = System.IO.Path.Combine(legacyDir, "config.json");
        File.WriteAllText(legacyFile, "{\"host\":\"legacy-should-never-load\"}");
        string legacyBefore = File.ReadAllText(legacyFile);

        Check(!Directory.Exists(w.DataDir), "data dir absent before startup");
        var view = w.Engine.Refresh();
        Check(!Directory.Exists(w.DataDir), "startup must not create data dir or files");
        Check(w.Env.TotalMutations == 0, "startup env writes/deletes must be 0");
        Check(w.Files.WrittenPaths.Count == 0, "startup file writes must be 0");
        Check(w.Broadcast.Count == 0, "startup broadcast must be 0");
        Check(view.SavedConfig == ProxyConfig.Initial && !view.HasSavedConfig, "first launch uses default config");
        Check(view.SavedConfig.HttpAddress.Host == "127.0.0.1", "draft not populated from external env");

        var httpRow = view.Variables.Single(v => v.Name == "HTTP_PROXY");
        Check(httpRow.CurrentDisplay.Contains("external.invalid:3128"), "external host visible in current env view");
        Check(!httpRow.CurrentDisplay.Contains("ExternalUser_aaa111") && !httpRow.CurrentDisplay.Contains("ExternalPass_bbb222"),
            "external userinfo masked in current env view");
        Check(httpRow.CurrentDisplay.Contains("••••@"), "userinfo replaced by mask marker");
        Check(view.Variables.Single(v => v.Name == "NO_PROXY").CurrentDisplay == "（空值）", "empty string distinguished from missing");
        Check(view.Variables.Single(v => v.Name == "HTTPS_PROXY").CurrentDisplay == "未设置", "missing shown as 未设置");
        Check(view.Variables.Single(v => v.Name == "HTTP_PROXY").ExternallyChanged == false, "unmanaged external value is not marked as our external change");

        // Restart read-only startup with saved config also performs zero env writes.
        Check(w.Engine.Apply(BaseConfig()).IsSuccess, "baseline apply");
        int mutationsBefore = w.Env.TotalMutations;
        int broadcastsBefore = w.Broadcast.Count;
        w.Files.WrittenPaths.Clear();
        w.RecreateEngine();
        var restartView = w.Engine.Refresh();
        Check(restartView.HasSavedConfig && restartView.SavedConfig == BaseConfig(), "restart loads saved config");
        Check(w.Env.TotalMutations == mutationsBefore, "restart startup performs no env writes");
        Check(w.Files.WrittenPaths.Count == 0, "restart startup performs no file writes");
        Check(w.Broadcast.Count == broadcastsBefore, "restart startup performs no broadcast");
        Check(File.ReadAllText(legacyFile) == legacyBefore, "legacy config never read or modified");
        Check(AppRuntimeOptions.DefaultDataDir.EndsWith("ProxyEnv2"), "independent default path ProxyEnv2 under LocalAppData");
        Check(!AppRuntimeOptions.DefaultDataDir.StartsWith(Environment.GetFolderPath(Environment.SpecialFolder.ApplicationData)),
            "default path is LocalAppData, not legacy Roaming\\ProxyEnv");
    }

    private static void SaveRestartAndRecovery()
    {
        using var w = new World();
        var c1 = new ProxyConfig(true, true, new Endpoint("proxy.example.com", "8080"), true,
            "socks5", false, new Endpoint("socks.example.com", "1080"), "localhost,10.0.0.1", true,
            "AuthUser_9f8e7d", "AuthPass_1a2b3c中文:@/", "dark");

        var r1 = w.Engine.Apply(c1);
        Check(r1.IsSuccess, "apply c1 success");
        Check(w.Engine.Refresh().SavedConfig == c1, "saved config matches applied config immediately");

        int mutations = w.Env.TotalMutations;
        w.RecreateEngine();
        var view2 = w.Engine.Refresh();
        Check(view2.HasSavedConfig && view2.SavedConfig == c1, "restart restores full saved config incl. credentials and theme");
        Check(view2.SavedConfig.Username == c1.Username && view2.SavedConfig.Password == c1.Password, "credentials roundtrip exactly");
        Check(w.Env.TotalMutations == mutations, "restart does not rewrite env");

        // Unapplied draft edits never touch env or saved config; Discard source is saved config.
        var unsaved = c1 with { HttpAddress = new Endpoint("draft-only.local", "9999") };
        var viewDraft = w.Engine.Refresh(unsaved);
        Check(viewDraft.SavedConfig == c1, "Refresh(draft) keeps saved config separate from draft");
        Check(w.Engine.GetSavedOrDefault() == c1, "Discard source (saved on disk) unchanged by draft edits");
        Check(w.Env.TotalMutations == mutations, "draft edit without Apply does not write env");

        // Disabling saves Enabled=false while retaining channel settings across restart.
        var rDis = w.Engine.Apply(c1 with { Enabled = false });
        Check(rDis.IsSuccess, "disable success");
        w.RecreateEngine();
        var afterDisable = w.Engine.Refresh();
        Check(afterDisable.SavedConfig.Enabled == false && afterDisable.SavedConfig.HttpAddress.Port == "8080"
            && afterDisable.SavedConfig.Username == c1.Username, "restart restores disabled config and keeps channels/auth");
    }

    private static void FourVariablesWriteDiffOnlyAndDisable()
    {
        using var w = new World();
        w.Env.Seed("NO_PROXY", EnvValue.Of("localhost"));
        w.Env.Seed("PATH", EnvValue.Of("C:\\Keep"));

        var c = BaseConfig(); // Http+Socks, NO_PROXY = localhost,127.0.0.1
        var r = w.Engine.Apply(c);
        Check(r.IsSuccess && r.EnvMutations == 4, "initial enable writes 4 variables");
        Check(w.Env.Read("HTTP_PROXY") == EnvValue.Of("http://127.0.0.1:7890"), "HTTP_PROXY value");
        Check(w.Env.Read("HTTPS_PROXY") == EnvValue.Of("http://127.0.0.1:7890"), "HTTPS_PROXY value");
        Check(w.Env.Read("ALL_PROXY") == EnvValue.Of("socks5h://127.0.0.1:7890"), "ALL_PROXY value");
        Check(w.Env.Read("NO_PROXY") == EnvValue.Of("localhost,127.0.0.1"), "NO_PROXY value");
        Check(w.Env.Read("PATH") == EnvValue.Of("C:\\Keep"), "unrelated PATH untouched");
        Check(w.Broadcast.Count == 1, "exactly one broadcast after initial enable");

        var c2 = c with { HttpAddress = new Endpoint("127.0.0.1", "8080") };
        int noProxyWritesBefore = w.Env.WriteCountByName.GetValueOrDefault("NO_PROXY");
        int httpWritesBefore = w.Env.WriteCountByName.GetValueOrDefault("HTTP_PROXY");
        var r2 = w.Engine.Apply(c2);
        Check(r2.IsSuccess && r2.EnvMutations == 3, "port change updates only 3 proxy vars (diff-only)");
        Check(w.Env.WriteCountByName.GetValueOrDefault("NO_PROXY") == noProxyWritesBefore, "NO_PROXY not rewritten when unchanged");
        Check(w.Env.WriteCountByName.GetValueOrDefault("HTTP_PROXY") == httpWritesBefore + 1, "HTTP_PROXY rewritten once");
        Check(w.Broadcast.Count == 2, "exactly one additional broadcast on update");

        int totalWrites = w.Env.TotalMutations;
        int fileWrites = w.Files.WrittenPaths.Count;
        var r3 = w.Engine.Apply(c2);
        Check(r3.IsSuccess && r3.EnvMutations == 0, "idempotent re-apply is no-op");
        Check(w.Env.TotalMutations == totalWrites, "no-op apply performs zero env writes/deletes");
        Check(w.Broadcast.Count == 2, "no-op apply performs zero broadcasts");
        Check(w.Files.WrittenPaths.Count == fileWrites, "no-op apply performs zero file writes");

        // Disable restores all originals and preserves configuration.
        var rDis = w.Engine.Apply(c2 with { Enabled = false });
        Check(rDis.IsSuccess, "disable success");
        Check(!w.Env.Read("HTTP_PROXY").Exists && !w.Env.Read("HTTPS_PROXY").Exists && !w.Env.Read("ALL_PROXY").Exists,
            "originally missing proxy vars deleted on disable");
        Check(w.Env.Read("NO_PROXY") == EnvValue.Of("localhost"), "NO_PROXY restored to original value and kind");
        Check(w.Env.Read("PATH") == EnvValue.Of("C:\\Keep"), "PATH still untouched");
        Check(w.Broadcast.Count == 3, "one broadcast on disable");
        Check(!w.Engine.Refresh().Owned, "ownership cleared after disable");
        var savedAfter = w.Engine.Refresh().SavedConfig;
        Check(savedAfter.Enabled == false && savedAfter.HttpAddress.Port == "8080" && savedAfter.Socks,
            "config retained after disable");

        // NO_PROXY blank while enabled restores an owned NO_PROXY rather than leaving stale value.
        w.Env.Seed("NO_PROXY", EnvValue.Of("orig.bypass"));
        w.Engine.Apply(c2 with { Enabled = true });
        w.Engine.Apply(c2 with { Enabled = true, Bypass = "  " });
        Check(w.Env.Read("NO_PROXY") == EnvValue.Of("orig.bypass"), "blanking bypass restores original NO_PROXY");
        w.Engine.Apply(c2 with { Enabled = false });
        Check(w.Env.Read("NO_PROXY") == EnvValue.Of("orig.bypass"), "disable after blank bypass keeps original NO_PROXY");
    }

    private static void OriginalKindsRestoreAndUnsupported()
    {
        var permutations = new[]
        {
            new (string Name, EnvValue Val)[]
            {
                ("HTTP_PROXY", EnvValue.Missing),
                ("HTTPS_PROXY", EnvValue.Of("", EnvValueKind.String)),
                ("ALL_PROXY", new EnvValue(true, "%USERPROFILE%\\proxy", EnvValueKind.ExpandString)),
                ("NO_PROXY", EnvValue.Of(" localhost , example.com ", EnvValueKind.String))
            },
            new (string Name, EnvValue Val)[]
            {
                ("HTTP_PROXY", new EnvValue(true, "", EnvValueKind.ExpandString)),
                ("HTTPS_PROXY", new EnvValue(true, "%TEMP%\\p1", EnvValueKind.ExpandString)),
                ("ALL_PROXY", EnvValue.Of("http://CaseSensitive:1")),
                ("NO_PROXY", EnvValue.Missing)
            },
            new (string Name, EnvValue Val)[]
            {
                ("HTTP_PROXY", EnvValue.Of("http://CaseSensitive:1")),
                ("HTTPS_PROXY", EnvValue.Missing),
                ("ALL_PROXY", EnvValue.Of("", EnvValueKind.String)),
                ("NO_PROXY", new EnvValue(true, "", EnvValueKind.ExpandString))
            }
        };

        foreach (var perm in permutations)
        {
            using var w = new World();
            foreach (var (name, val) in perm) w.Env.Seed(name, val);
            var pre = w.Env.SnapshotAll();

            Check(w.Engine.Apply(BaseConfig()).IsSuccess, "enable writes over mixed original kinds");
            foreach (var name in ProxyEngine.Names)
                Check(w.Env.Read(name).Kind == EnvValueKind.String, "active proxy values written as REG_SZ");

            // Toggle channel off while enabled: HTTP restored to original, ALL_PROXY still managed.
            var socksOnly = BaseConfig() with { Http = false, Reuse = false, SocksAddress = new Endpoint("s5.local", "1080") };
            Check(w.Engine.Apply(socksOnly).IsSuccess, "HTTP off while enabled");
            Check(w.Env.Read("HTTP_PROXY").Equals(pre["HTTP_PROXY"]) && w.Env.Read("HTTPS_PROXY").Equals(pre["HTTPS_PROXY"]),
                "channel-off vars restored to exact originals");
            Check(w.Env.Read("ALL_PROXY").Value.StartsWith("socks5h://"), "SOCKS var still active");

            Check(w.Engine.Apply(socksOnly with { Enabled = false }).IsSuccess, "disable after partial channel restore");
            foreach (var (name, val) in perm)
                Check(w.Env.Read(name).Equals(val), $"exact original restoration for {name} (missing/empty/kind/case/spaces)");
        }

        // Case sensitivity of values: case-only diff must be written and exact case restored.
        using (var w = new World())
        {
            w.Env.Seed("HTTP_PROXY", EnvValue.Of("http://CaseHost:7890"));
            Check(w.Engine.Apply(BaseConfig()).IsSuccess, "enable over case-diff value");
            Check(w.Env.Read("HTTP_PROXY").Value == "http://127.0.0.1:7890", "value comparison is case-sensitive");
            w.Engine.Apply(BaseConfig() with { Enabled = false });
            Check(w.Env.Read("HTTP_PROXY").Value == "http://CaseHost:7890", "original value case preserved");
        }

        // Unsupported registry kinds (REG_DWORD) explicitly refused on first enable, preserved on disable.
        using (var w = new World())
        {
            w.Env.Seed("NO_PROXY", new EnvValue(true, "", EnvValueKind.Other, "REG_DWORD"));
            int writes = w.Env.TotalMutations;
            var rEn = w.Engine.Apply(BaseConfig());
            Check(rEn.Status == ApplyStatus.UnsupportedType && rEn.Variables.Contains("NO_PROXY"), "DWord refused on first enable");
            Check(rEn.Message.Contains("REG_DWORD"), "error names unsupported kind");
            Check(w.Env.TotalMutations == writes && w.Broadcast.Count == 0, "first-enable unsupported refusal writes nothing and never broadcasts");
            Check(w.Env.Read("NO_PROXY").Kind == EnvValueKind.Other, "DWord value left completely untouched");
            Check(!File.Exists(w.StatePath) && !File.Exists(w.ConfigPath), "first-enable refusal creates no snapshot/config");

            // Disabling when DWord was never managed leaves it untouched and does not refuse.
            var rDis = w.Engine.Apply(BaseConfig() with { Enabled = false });
            Check(rDis.IsSuccess, "disable with unmanaged external DWord succeeds without touching it");
            Check(w.Env.Read("NO_PROXY").Kind == EnvValueKind.Other && !w.Env.Read("HTTP_PROXY").Exists,
                "unmanaged DWord preserved and no proxy var written on disable");
        }
    }

    private static void ExternalChangesPreservedAndConflicts()
    {
        const string extUrl = "http://ExtUser_11aa22:{{PASSWORD_w6xay4l7}}@external.local:8888";
        // Direct disable preserves external changes without refusing.
        using (var w = new World())
        {
            w.Env.Seed("NO_PROXY", EnvValue.Of("orig.bypass"));
            Check(w.Engine.Apply(BaseConfig()).IsSuccess, "baseline enable");
            w.Env.Write("HTTPS_PROXY", extUrl, EnvValueKind.String); // simulated external process
            w.Env.Delete("ALL_PROXY"); // simulated external delete
            int before = w.Env.TotalMutations;
            w.Env.Write("HTTP_PROXY", w.Env.Read("HTTP_PROXY").Value, EnvValueKind.String); // external write matching ours
            w.Env.Delete("NO_PROXY"); // external delete of NO_PROXY
            int externalOps = w.Env.TotalMutations - before;

            int engineWritesBefore = w.Env.TotalMutations;
            var view = w.Engine.Refresh(BaseConfig());
            Check(view.HasExternalChanges, "Refresh detects external changes");
            Check(w.Env.TotalMutations == engineWritesBefore, "Refresh performs zero env writes");
            var httpsRow = view.Variables.Single(v => v.Name == "HTTPS_PROXY");
            Check(httpsRow.ExternallyChanged && !httpsRow.ManagedByUs, "externally modified var flagged");
            Check(!httpsRow.CurrentDisplay.Contains("ExtUser_11aa22") && !httpsRow.CurrentDisplay.Contains("ExtPass_22cc33"),
                "external secret masked in preview");
            Check(w.Broadcast.Count == 1, "no extra broadcast from Refresh");

            // Disable must succeed and preserve externally changed vars (external delete included).
            var r = w.Engine.Apply(BaseConfig() with { Enabled = false });
            Check(r.IsSuccess, "disable succeeds despite external changes");
            Check(!w.Env.Read("HTTP_PROXY").Exists, "unmodified owned HTTP_PROXY restored (was missing)");
            Check(!w.Env.Read("NO_PROXY").Exists, "externally deleted NO_PROXY left missing, original NOT written back");
            Check(w.Env.Read("HTTPS_PROXY").Value == extUrl, "externally modified HTTPS_PROXY preserved verbatim");
            Check(!w.Env.Read("ALL_PROXY").Exists, "externally deleted ALL_PROXY stays missing");
            Check(r.Message.Contains("HTTPS_PROXY") && !r.Message.Contains("ExtPass_22cc33") && !r.Message.Contains("orig.bypass"),
                "status names preserved variables without values");
            Check(!File.ReadAllText(w.StatePath).Contains("ExtPass_22cc33"), "external secret never persisted in state file");
        }

        // Update with conflict: Fail blocks all writes; KeepExternal skips & relinquishes; Overwrite keeps snapshot.
        using (var w = new World())
        {
            Check(w.Engine.Apply(BaseConfig()).IsSuccess, "enable");
            w.Env.Write("HTTPS_PROXY", extUrl, EnvValueKind.String);
            w.Env.Delete("ALL_PROXY");
            int baselineOps = w.Env.TotalMutations;

            var draftNext = BaseConfig() with { HttpAddress = new Endpoint("127.0.0.1", "7891") };
            var fail = w.Engine.Apply(draftNext, ConflictMode.Fail);
            Check(fail.Status == ApplyStatus.Conflict, "default conflict mode refuses silently overwriting");
            Check(fail.Variables.OrderBy(x => x).SequenceEqual(new[] { "ALL_PROXY", "HTTPS_PROXY" }), "conflict lists exact conflicting names");
            Check(w.Env.TotalMutations == baselineOps && w.Broadcast.Count == 1, "conflict refusal performs zero env writes and zero broadcasts");
            Check(w.Env.Read("HTTPS_PROXY").Value == extUrl, "external value intact after conflict refusal");

            // Overwrite explicitly overwrites HTTPS_PROXY with draft target, keeps original snapshot for later restore.
            var over = ApplyConfirmed(w.Engine, draftNext, ConflictMode.Overwrite);
            Check(over.IsSuccess, "explicit overwrite succeeds");
            Check(w.Env.Read("HTTP_PROXY").Value == "http://127.0.0.1:7891", "non-conflicted HTTP updated");
            Check(w.Env.Read("HTTPS_PROXY").Value == "http://127.0.0.1:7891", "HTTPS overwritten after explicit confirmation");
            Check(w.Env.Read("ALL_PROXY").Value == "socks5h://127.0.0.1:7891", "ALL_PROXY desired URL written after explicit Overwrite");
            Check(w.Broadcast.Count == 2, "one broadcast for explicit overwrite");

            // Disable now: all restored to original snapshot (all originally missing), NOT external extUrl.
            Check(w.Engine.Apply(draftNext with { Enabled = false }).IsSuccess, "disable after overwrite");
            Check(!w.Env.Read("HTTPS_PROXY").Exists && !w.Env.Read("ALL_PROXY").Exists,
                "original snapshot restored, external value never misrecorded as original");

            // Case B Overwrite (channel turned off while var externally changed) restores original snapshot.
            Check(w.Engine.Apply(BaseConfig()).IsSuccess, "re-enable for Case B overwrite");
            w.Env.Write("ALL_PROXY", "http://external.changed:4444", EnvValueKind.String);
            var socksOff = BaseConfig() with { Socks = false };
            Check(ApplyConfirmed(w.Engine, socksOff, ConflictMode.Overwrite).IsSuccess, "Case B overwrite succeeds");
            Check(!w.Env.Read("ALL_PROXY").Exists, "Case B Overwrite restored original missing value for ALL_PROXY");
            w.Engine.Apply(socksOff with { Enabled = false });
        }

        using (var w = new World())
        {
            Check(w.Engine.Apply(BaseConfig()).IsSuccess, "enable for KeepExternal");
            w.Env.Write("HTTP_PROXY", extUrl, EnvValueKind.String);
            var draftNext = BaseConfig() with { HttpAddress = new Endpoint("127.0.0.1", "7891") };
            var keep = ApplyConfirmed(w.Engine, draftNext, ConflictMode.KeepExternal);
            Check(keep.IsSuccess, "KeepExternal update succeeds");
            Check(w.Env.Read("HTTP_PROXY").Value == extUrl, "KeepExternal leaves external value untouched");
            Check(w.Env.Read("HTTPS_PROXY").Value == "http://127.0.0.1:7891", "non-conflicted HTTPS updated to new port");
            Check(!w.Engine.Refresh(draftNext).Variables.Single(v => v.Name == "HTTP_PROXY").ManagedByUs,
                "relinquished var no longer managed after KeepExternal");
            // Subsequent plain Apply on the still-owned session must NOT silently overwrite the preserved external value.
            int keepOps = w.Env.TotalMutations;
            var afterKeepPlain = w.Engine.Apply(draftNext);
            Check(afterKeepPlain.Status == ApplyStatus.Conflict, "plain Apply after KeepExternal still refuses to silently overwrite external value");
            Check(w.Env.TotalMutations == keepOps && w.Env.Read("HTTP_PROXY").Value == extUrl,
                "external value remains untouched by plain Apply after KeepExternal");
            Check(w.Engine.Apply(draftNext with { Enabled = false }).IsSuccess, "later disable after KeepExternal");
            Check(w.Env.Read("HTTP_PROXY").Value == extUrl, "relinquished external var preserved even on later disable");
        }
    }

    private static void PersistenceAndRollbackFailures()
    {
        // 6a: Partial write failure (3rd var fails), rollback restores exact prior state; retry succeeds.
        using (var w = new World())
        {
            const string origSecretUrl = "http://SnapUser_qwerty:{{PASSWORD_i4a7cx6s}}@orig:111";
            w.Env.Seed("HTTP_PROXY", EnvValue.Of(origSecretUrl));
            var pre = w.Env.SnapshotAll();
            w.Env.FailOnWrite = (name, val) => name == "ALL_PROXY"
                ? new IOException("simulated failure containing http://u:TopSecretToken_999@h") : null;

            var draft = BaseConfig() with { Auth = true, Username = "DraftUser_abc", Password = "DraftPass_defSecret" };
            var r = w.Engine.Apply(draft);
            Check(r.Status == ApplyStatus.Failed && r.RolledBack, "partial write failure reported as rolled-back failure");
            foreach (var kv in pre) Check(w.Env.Read(kv.Key).Equals(kv.Value), "env restored after partial write: " + kv.Key);
            Check(!w.Env.Read("ALL_PROXY").Exists, "failed var never applied");
            Check(w.Env.WriteCountByName.GetValueOrDefault("NO_PROXY") == 0, "4th var never attempted after 3rd failed");
            Check(w.Broadcast.Count == 1, "one broadcast after rollback of transient mutations");
            Check(!File.Exists(w.ConfigPath), "config.json not saved when env apply failed");
            Check(!w.Engine.Refresh().NeedsRecovery, "clean rollback leaves no pending recovery");
            Check(!r.Message.Contains("TopSecretToken_999") && !r.Message.Contains("DraftPass_defSecret") && !r.Message.Contains("SnapPass_zxcvb"),
                "failure message leaks no secrets");

            w.Env.FailOnWrite = null;
            var retry = w.Engine.Apply(draft);
            Check(retry.IsSuccess && w.Engine.Refresh().SavedConfig == draft, "retry after failure succeeds");

            // Disable partial delete failure -> previously deleted vars restored on rollback via Write.
            w.Env.Seed("NO_PROXY", EnvValue.Of("keep.bypass"));
            var enabledState = w.Env.SnapshotAll();
            w.Env.FailOnDelete = name => name == "ALL_PROXY" ? new IOException("delete blocked SecretDelete_777") : null;
            var rd = w.Engine.Apply(BaseConfig() with { Enabled = false });
            Check(rd.Status == ApplyStatus.Failed && rd.RolledBack, "partial delete failure rolled back");
            foreach (var kv in enabledState) Check(w.Env.Read(kv.Key).Equals(kv.Value), "env restored after partial delete rollback: " + kv.Key);
            Check(!rd.Message.Contains("SecretDelete_777"), "delete failure message sanitized");
            w.Env.FailOnDelete = null;
        }

        // 6b: Rollback itself fails -> visible RollbackFailed, recovery info retained, restart no writes, RecoverPending works.
        using (var w = new World())
        {
            const string origHttp = "http://SnapUser_55:{{PASSWORD_6i3g4q32}}@orig:111";
            w.Env.Seed("HTTP_PROXY", EnvValue.Of(origHttp));
            w.Env.Seed("NO_PROXY", EnvValue.Of("origbypass"));
            var pre = w.Env.SnapshotAll();
            bool fail = true;
            w.Env.FailOnWrite = (name, val) => fail &&
                (name == "ALL_PROXY" || (name == "HTTP_PROXY" && val.Value == origHttp))
                ? new IOException("err embedding secret " + val.Value) : null;

            var r = w.Engine.Apply(BaseConfig());
            Check(r.Status == ApplyStatus.RollbackFailed && !r.IsSuccess, "rollback failure reported as RollbackFailed");
            Check(r.Variables.Contains("HTTP_PROXY"), "failed rollback variable listed");
            Check(!r.Message.Contains("SnapPass_66Secret") && !r.Message.Contains("SnapUser_55"), "rollback failure message contains no secret");

            int opsBeforeRead = w.Env.TotalMutations;
            int fileWritesBefore = w.Files.WrittenPaths.Count;
            var view = w.Engine.Refresh();
            Check(view.NeedsRecovery, "NeedsRecovery visible after rollback failure");
            Check(w.Env.TotalMutations == opsBeforeRead, "Refresh on failed state performs zero env writes");
            Check(w.Files.WrittenPaths.Count == fileWritesBefore, "Refresh on failed state performs zero file writes");

            string stateText = File.ReadAllText(w.StatePath);
            Check(!stateText.Contains("SnapPass_66Secret") && !stateText.Contains("SnapUser_55"), "recovery journal snapshot DPAPI-encrypted on disk");
            using (var doc = JsonDocument.Parse(stateText))
            {
                Check(doc.RootElement.GetProperty("pending").ValueKind == JsonValueKind.Object, "durable pending transaction retained");
                Check(doc.RootElement.GetProperty("pending").GetProperty("preBatch").EnumerateObject().Any(), "preBatch recovery info present");
            }

            // Crash/restart simulation: new instance must not write env on startup and must block new Apply until recovery.
            w.RecreateEngine();
            int beforeRestartRead = w.Env.TotalMutations;
            Check(w.Engine.Refresh().NeedsRecovery, "restart detects pending recovery");
            Check(w.Env.TotalMutations == beforeRestartRead, "restart with pending recovery performs zero env writes");
            var blocked = w.Engine.Apply(BaseConfig() with { HttpAddress = new Endpoint("other.local", "1234") });
            Check(blocked.Status == ApplyStatus.RecoveryRequired, "Apply blocked until pending recovery handled");
            Check(w.Env.TotalMutations == beforeRestartRead, "blocked Apply writes nothing");

            fail = false;
            int bBefore = w.Broadcast.Count;
            var rec = w.Engine.RecoverPending();
            Check(rec.IsSuccess, "RecoverPending succeeds after fault cleared");
            foreach (var kv in pre) Check(w.Env.Read(kv.Key).Equals(kv.Value), "recovery restores exact preBatch: " + kv.Key);
            Check(!w.Engine.Refresh().NeedsRecovery, "NeedsRecovery cleared after successful recovery");
            Check(w.Broadcast.Count - bBefore == 1, "recovery broadcasts at most once when env restored");
        }

        // 6c: Pre-write journal persistence failure aborts before touching environment at all.
        using (var w = new World())
        {
            w.Env.Seed("HTTP_PROXY", EnvValue.Of("http://keepme:1234"));
            w.Files.FailOnWriteAtomic = (path, attempt) => path.EndsWith("state.json")
                ? new IOException("disk full SecretInError_123") : null;
            var r = w.Engine.Apply(BaseConfig());
            Check(r.Status == ApplyStatus.Failed && !r.RolledBack, "Phase A persistence failure returns Failed without rollback needed");
            Check(w.Env.TotalMutations == 0 && w.Broadcast.Count == 0, "Phase A failure performs zero env mutations and zero broadcasts");
            Check(!File.Exists(w.StatePath) && !File.Exists(w.ConfigPath), "no state/config files created on Phase A failure");
            Check(!r.Message.Contains("SecretInError_123"), "Phase A error message sanitized");
            w.Files.FailOnWriteAtomic = null;
            Check(w.Engine.Apply(BaseConfig()).IsSuccess, "retry after pre-write failure succeeds");
        }

        // 6d-1: Post-write config.json persistence failure rolls back env and restores prior config/journal.
        using (var w = new World())
        {
            var c0 = BaseConfig() with { Auth = true, Username = "KeepUser_7788", Password = "KeepPass_9900Secret" };
            Check(w.Engine.Apply(c0).IsSuccess, "baseline enabled config c0");
            var c1 = c0 with { HttpAddress = new Endpoint("127.0.0.1", "8080") };
            w.Env.FailOnWrite = null;
            w.Files.FailOnWriteAtomic = (path, attempt) => path.EndsWith("config.json")
                ? new IOException("config persist failed with secret " + c1.Password) : null;
            int bBefore = w.Broadcast.Count;
            var r = w.Engine.Apply(c1);
            Check(r.Status == ApplyStatus.Failed && r.RolledBack, "config persist failure reported and rolled back");
            Check(w.Env.Read("HTTP_PROXY").Value == c0.HttpUrl && w.Env.Read("ALL_PROXY").Value == c0.SocksUrl,
                "env rolled back to previous enabled config values");
            Check(w.Engine.Refresh().SavedConfig == c0, "previous saved config on disk unchanged after failed config write");
            Check(!w.Engine.Refresh().NeedsRecovery && w.Engine.Refresh().Owned, "journal clean and still owned at previous config");
            Check(w.Broadcast.Count - bBefore == 1, "single broadcast after write-and-rollback");
            Check(!r.Message.Contains("KeepPass_9900Secret"), "config failure message leaks no password");

            w.Files.FailOnWriteAtomic = null;
            Check(w.Engine.Apply(c1).IsSuccess && w.Env.Read("HTTP_PROXY").Value == c1.HttpUrl, "retry after config persistence failure works");
        }

        // 6d-2: Final journal write (C2) fails once -> env and config both rolled back cleanly.
        using (var w = new World())
        {
            w.Env.Seed("HTTP_PROXY", EnvValue.Of("http://before:111"));
            var pre = w.Env.SnapshotAll();
            bool failC2Once = true;
            w.Files.FailOnWriteContent = (path, content, attempt) =>
            {
                if (!path.EndsWith("state.json") || !failC2Once) return null;
                using var doc = JsonDocument.Parse(content);
                bool isCommittedNoPending = doc.RootElement.TryGetProperty("pending", out var p) && p.ValueKind == JsonValueKind.Null;
                if (!isCommittedNoPending) return null;
                failC2Once = false;
                return new IOException("final C2 journal write failed");
            };
            var r = w.Engine.Apply(BaseConfig());
            Check(r.Status == ApplyStatus.Failed && r.RolledBack, "C2 failure triggers rollback");
            foreach (var kv in pre) Check(w.Env.Read(kv.Key).Equals(kv.Value), "C2 rollback restores env");
            Check(!File.Exists(w.ConfigPath), "C2 rollback removes newly written config.json for first enable");
            Check(!w.Engine.Refresh().NeedsRecovery && !w.Engine.Refresh().Owned, "C2 rollback journal clean and not owned");
            w.Files.FailOnWriteContent = null;
        }

        // 6d-3: Persistent post-Phase-A journal write failure -> durable Pending stays, recovery is idempotent (0 env mutations).
        using (var w = new World())
        {
            w.Env.Seed("NO_PROXY", EnvValue.Of("orig"));
            var pre = w.Env.SnapshotAll();
            bool failAfterFirstState = true;
            int stateWrites = 0;
            w.Files.FailOnWriteAtomic = (path, attempt) =>
            {
                if (!path.EndsWith("state.json")) return null;
                stateWrites++;
                return failAfterFirstState && stateWrites > 1 ? new IOException("journal dir locked") : null;
            };
            var r = w.Engine.Apply(BaseConfig());
            Check(r.Status == ApplyStatus.Failed, "persistent post-Phase-A failure visible");
            foreach (var kv in pre) Check(w.Env.Read(kv.Key).Equals(kv.Value), "env already rolled back to preBatch");
            Check(w.Engine.Refresh().NeedsRecovery, "durable Pending record remains on disk when clean write fails");

            failAfterFirstState = false;
            w.RecreateEngine();
            int mutationsBeforeRecover = w.Env.TotalMutations;
            int broadcastsBeforeRecover = w.Broadcast.Count;
            var rec = w.Engine.RecoverPending();
            Check(rec.IsSuccess && rec.EnvMutations == 0, "idempotent recovery needs zero env mutations when already rolled back");
            Check(w.Env.TotalMutations == mutationsBeforeRecover && w.Broadcast.Count == broadcastsBeforeRecover,
                "idempotent recovery performs zero env writes and zero broadcasts");
            Check(!w.Engine.Refresh().NeedsRecovery, "journal Pending cleaned by idempotent recovery");
        }
    }

    private static void ConcurrencyChecks()
    {
        // 7a: Named mutex held by another thread -> Busy with zero writes; retry after release succeeds.
        using (var w = new World(new EngineOptions(TimeSpan.FromMilliseconds(150))))
        {
            using var entered = new ManualResetEventSlim(false);
            using var release = new ManualResetEventSlim(false);
            var holder = new Thread(() =>
            {
                using var m = new Mutex(false, w.Engine.MutexName);
                m.WaitOne();
                try { entered.Set(); release.Wait(TimeSpan.FromSeconds(5)); }
                finally { m.ReleaseMutex(); }
            });
            holder.Start();
            Check(entered.Wait(TimeSpan.FromSeconds(5)), "mutex holder entered");
            try
            {
                var busy = w.Engine.Apply(BaseConfig());
                Check(busy.Status == ApplyStatus.Busy, "held mutex yields Busy result");
                Check(w.Env.TotalMutations == 0 && !File.Exists(w.ConfigPath) && !File.Exists(w.StatePath),
                    "Busy result performs zero env and zero file writes");
            }
            finally
            {
                release.Set();
                holder.Join(TimeSpan.FromSeconds(5));
            }
            Check(w.Engine.Apply(BaseConfig()).IsSuccess, "retry succeeds after mutex released");

            // Abandoned mutex: another thread dies without releasing -> engine still recovers safely.
            var abandoner = new Thread(() =>
            {
                var m = new Mutex(false, w.Engine.MutexName);
                m.WaitOne();
                // Intentionally do not release/dispose before thread exit.
            });
            abandoner.Start();
            abandoner.Join(TimeSpan.FromSeconds(5));
            Thread.Sleep(50);
            Check(w.Engine.Apply(BaseConfig() with { HttpAddress = new Endpoint("127.0.0.1", "7892") }).IsSuccess,
                "abandoned mutex handled and state re-read safely");
        }

        // 7b: Stale revision across two instances -> refused without writes until refreshed.
        using (var w = new World())
        {
            var e1 = new ProxyEngine(w.Env, w.Broadcast, w.Protector, w.Files, w.DataDir);
            var e2 = new ProxyEngine(w.Env, w.Broadcast, w.Protector, w.Files, w.DataDir);
            try
            {
                e1.Refresh();
                e2.Refresh();
                var draftA = BaseConfig() with { HttpAddress = new Endpoint("127.0.0.1", "1111") };
                var draftB = BaseConfig() with { HttpAddress = new Endpoint("127.0.0.1", "2222") };
                Check(e1.Apply(draftA).IsSuccess, "instance 1 applies draft A");

                int opsBeforeE2 = w.Env.TotalMutations;
                var stale = e2.Apply(draftB);
                Check(stale.Status == ApplyStatus.ConcurrentModified, "stale instance 2 refused by optimistic revision check");
                Check(w.Env.TotalMutations == opsBeforeE2 && w.Env.Read("HTTP_PROXY").Value == "http://127.0.0.1:1111",
                    "stale instance 2 did not overwrite instance 1 env values");

                // View refresh / typing refresh must NOT move write baseline.
                e2.Refresh(draftB);
                Check(e2.Apply(draftB).Status == ApplyStatus.ConcurrentModified,
                    "view Refresh after external instance commit does not silently adopt new revision");

                // Explicit ReloadSaved adopts new baseline and saved config from the same stable read.
                var reloaded = e2.ReloadSaved();
                Check(reloaded.SavedConfig == draftA, "ReloadSaved returns latest committed config");
                Check(e2.Apply(draftB).IsSuccess && w.Env.Read("HTTP_PROXY").Value == "http://127.0.0.1:2222",
                    "instance 2 succeeds only after explicit reload");
            }
            finally { e1.Dispose(); e2.Dispose(); }
        }

        // 7c: Parallel multi-instance storm -> mutex serializes registry mutations and keeps journal & env consistent.
        using (var w = new World())
        {
            w.Env.WriteDelayMs = 3;
            var tasks = Enumerable.Range(0, 8).Select(index => Task.Run(() =>
            {
                using var engine = new ProxyEngine(w.Env, w.Broadcast, w.Protector, new PhysicalFileStore(), w.DataDir);
                for (int round = 0; round < 6; round++)
                {
                    bool enable = (index + round) % 2 == 0;
                    var draft = BaseConfig() with
                    {
                        Enabled = enable,
                        HttpAddress = new Endpoint("127.0.0.1", (7000 + index * 10 + round).ToString())
                    };
                    engine.Refresh(draft);
                    engine.Apply(draft); // Success, ConcurrentModified or Busy are all handled safe outcomes
                }
            })).ToArray();
            Task.WaitAll(tasks);

            Check(w.Env.MaxActiveMutations == 1, "named mutex guarantees at most one thread mutating registry at any time");
            var view = w.Engine.Refresh();
            Check(!view.StateCorrupted && !view.ConfigCorrupted && !view.NeedsRecovery, "journal and config intact after concurrent storm");

            // Verify persisted LastWritten equals actual env for every managed var.
            using var doc = JsonDocument.Parse(File.ReadAllText(w.StatePath));
            foreach (var entry in doc.RootElement.GetProperty("lastWritten").EnumerateObject())
            {
                string protectedVal = entry.Value.GetProperty("protectedValue").GetString()!;
                string plain = w.Protector.Unprotect(protectedVal);
                var actual = w.Env.Read(entry.Name);
                Check(actual.Exists && actual.Value == plain, "journal lastWritten matches actual env after concurrency");
            }
            Check(!view.HasExternalChanges, "no spurious external conflicts after serialized applies");
        }
    }

    private static void CredentialsAndMasking()
    {
        const string user = "SecretUser_77aa88bb";
        const string pass = "SecretPass_99cc00dd中文:@/";
        const string snapUrl = "http://SnapUser_a1b2c3:SnapPass_d4e5f6@orig:8080";

        // URL safety & encoding roundtrip
        var cfg = BaseConfig() with { Auth = true, Username = user, Password = pass };
        string expectedUserinfo = Uri.EscapeDataString(user) + ":" + Uri.EscapeDataString(pass) + "@";
        Check(cfg.HttpUrl == "http://" + expectedUserinfo + "127.0.0.1:7890", "auth URL uses UTF-8 percent-encoded userinfo");
        Check(Uri.UnescapeDataString(Uri.EscapeDataString(pass)) == pass, "percent-encoding roundtrip");
        Check(!cfg.HttpUrl.Contains("中文") && !cfg.HttpUrl.Contains(":@/"), "reserved and non-ASCII characters percent-encoded");

        using var w = new World();
        w.Env.Seed("HTTP_PROXY", EnvValue.Of(snapUrl));
        Check(w.Engine.Apply(cfg).IsSuccess, "apply with credentials and secret snapshot");

        string configText = File.ReadAllText(w.ConfigPath);
        string stateText = File.ReadAllText(w.StatePath);
        foreach (var secret in new[] { user, pass, Uri.EscapeDataString(pass), "SnapUser_a1b2c3", "SnapPass_d4e5f6", Uri.EscapeDataString("中文") })
        {
            Check(!configText.Contains(secret), "config.json does not contain plaintext/encoded secret");
            Check(!stateText.Contains(secret), "state.json does not contain plaintext/encoded secret or snapshot secret");
        }

        using (var cdoc = JsonDocument.Parse(configText))
        {
            string authProtected = cdoc.RootElement.GetProperty("authProtected").GetString()!;
            string plain = w.Protector.Unprotect(authProtected);
            using var credDoc = JsonDocument.Parse(plain);
            Check(credDoc.RootElement.GetProperty("u").GetString() == user && credDoc.RootElement.GetProperty("p").GetString() == pass,
                "config authProtected decrypts via current-user DPAPI to credentials");
        }
        using (var sdoc = JsonDocument.Parse(stateText))
        {
            var snapHttp = sdoc.RootElement.GetProperty("snapshot").GetProperty("HTTP_PROXY");
            Check(snapHttp.GetProperty("protectedValue").GetString() != null, "snapshot values DPAPI protected");
            Check(w.Protector.Unprotect(snapHttp.GetProperty("protectedValue").GetString()!) == snapUrl,
                "snapshot ProtectedValue decrypts to original value");
        }

        var filesOnDisk = Directory.GetFiles(w.DataDir).Select(System.IO.Path.GetFileName).OrderBy(x => x).ToArray();
        Check(filesOnDisk.SequenceEqual(new[] { "config.json", "state.json" }), "no stray logs or temp files in data dir");

        // Preview & ToString masking
        var view = w.Engine.Refresh(cfg with { HttpAddress = new Endpoint("127.0.0.1", "7891") });
        foreach (var row in view.Variables)
        {
            Check(!row.TargetDisplay.Contains(pass) && !row.TargetDisplay.Contains(user), "TargetDisplay never leaks auth credentials");
            Check(!row.CurrentDisplay.Contains("SnapPass_d4e5f6"), "CurrentDisplay never leaks snapshot secrets");
        }
        Check(!cfg.ToString()!.Contains("SecretPass") && !cfg.ToString()!.Contains("SecretUser"), "ProxyConfig.ToString hides credentials");
        Check(!EnvValue.Of(snapUrl).ToString()!.Contains("SnapPass_d4e5f6"), "EnvValue.ToString hides value");

        Check(SecretMask.Mask("http://u:p%40ss@host:1") == "http://••••@host:1", "mask URL userinfo");
        Check(SecretMask.Mask("socks5h://useronly@host:1080") == "socks5h://••••@host:1080", "mask username-only userinfo");
        Check(SecretMask.Mask("bareuser:barepass@host:1080") == "••••@host:1080", "mask bare user:pass@");
        Check(SecretMask.Mask("http://host:7890/path?password=abc123&x=1") == "http://host:7890/path?password=••••&x=1", "mask password query param");
        Check(SecretMask.Mask("localhost,127.0.0.1") == "localhost,127.0.0.1", "plain NO_PROXY unchanged by masker");

        // DPAPI tamper detection & roundtrip edge cases
        var dp = new DpapiProtector();
        Check(dp.Unprotect(dp.Protect("")) == "", "DPAPI empty string roundtrip");
        string cipher = dp.Protect("test-value");
        byte[] rawCipher = Convert.FromBase64String(cipher);
        rawCipher[^1] ^= 0x01;
        bool threw = false;
        try { dp.Unprotect(Convert.ToBase64String(rawCipher)); } catch (CryptographicException) { threw = true; }
        Check(threw, "DPAPI tampered ciphertext rejected");

        // Exceptions carrying secrets from adapters must never leak into engine messages (including rollback failure).
        using (var w2 = new World())
        {
            w2.Env.Seed("HTTP_PROXY", EnvValue.Of(snapUrl));
            bool fail = true;
            w2.Env.FailOnWrite = (name, val) => fail && (name == "ALL_PROXY" || (name == "HTTP_PROXY" && val.Value == snapUrl))
                ? new InvalidOperationException("adapter boom secret=" + pass + " other=" + snapUrl) : null;
            var r = w2.Engine.Apply(cfg);
            Check(r.Status == ApplyStatus.RollbackFailed, "setup produced rollback failure");
            Check(!r.Message.Contains(pass) && !r.Message.Contains("SnapPass_d4e5f6") && !r.Message.Contains("SecretUser_77aa88bb"),
                "engine error message never forwards adapter exception message");
        }
    }

    private static void CorruptionHandling()
    {
        // 9a: Invalid JSON config.json — prompt, never silently overwrite; explicit confirm backs up then saves.
        using (var w = new World())
        {
            Directory.CreateDirectory(w.DataDir);
            const string garbage = "{ not valid json, leaked=ShouldNotAppearInError }";
            File.WriteAllText(w.ConfigPath, garbage);

            var view = w.Engine.Refresh();
            Check(view.ConfigCorrupted && !string.IsNullOrEmpty(view.ConfigWarning) && !view.HasSavedConfig, "corrupted config flagged with warning");
            Check(view.ConfigWarning!.Contains("损坏"), "warning text prompts user");
            Check(!view.ConfigWarning.Contains("ShouldNotAppearInError"), "warning never echoes file content");
            Check(File.ReadAllText(w.ConfigPath) == garbage && w.Env.TotalMutations == 0, "startup leaves corrupted config bytes untouched and env untouched");

            var refused = w.Engine.Apply(BaseConfig());
            Check(refused.Status == ApplyStatus.CorruptedConfig && File.ReadAllText(w.ConfigPath) == garbage,
                "Apply without confirmation refuses to overwrite corrupted config");

            var confirmed = w.Engine.Apply(BaseConfig() with { Auth = true, Username = "u1", Password = "p1secret" }, confirmConfigBackup: true);
            Check(confirmed.IsSuccess, "confirmed Apply saves new config");
            string backupPath = Directory.GetFiles(w.DataDir, "config.json.corrupt-*.bak").Single();
            Check(File.ReadAllText(backupPath) == garbage, "corrupted original preserved verbatim in .bak backup");
            Check(w.Engine.Refresh().SavedConfig.Password == "p1secret" && !w.Engine.Refresh().ConfigCorrupted, "new config saved cleanly");
        }

        // 9b: Valid JSON with tampered DPAPI authProtected -> ConfigCorrupted (not silently defaulted and overwritten).
        using (var w = new World())
        {
            Check(w.Engine.Apply(BaseConfig() with { Auth = true, Username = "user", Password = "pass" }).IsSuccess, "baseline saved config");
            var node = JsonNode.Parse(File.ReadAllText(w.ConfigPath))!;
            node["authProtected"] = Convert.ToBase64String(RandomNumberGenerator.GetBytes(32));
            string tampered = node.ToJsonString();
            Check(tampered != File.ReadAllText(w.ConfigPath), "test actually modified config.json");
            File.WriteAllText(w.ConfigPath, tampered);
            w.RecreateEngine();
            Check(w.Engine.Refresh().ConfigCorrupted, "tampered AuthProtected ciphertext detected as corrupted config");
            Check(w.Engine.Apply(BaseConfig()).Status == ApplyStatus.CorruptedConfig && File.ReadAllText(w.ConfigPath) == tampered,
                "tampered config never silently overwritten");
        }

        // 9c: Corrupted state.json blocks Apply enable & disable without touching snapshot; explicit backup resets safely.
        using (var w = new World())
        {
            w.Env.Seed("HTTP_PROXY", EnvValue.Of("http://existing:7777"));
            Check(w.Engine.Apply(BaseConfig()).IsSuccess, "enable so real snapshot exists");
            w.Env.Write("HTTP_PROXY", "http://external-later:9999", EnvValueKind.String);
            string goodState = File.ReadAllText(w.StatePath);

            // Tamper snapshot ciphertext inside state.json (valid JSON, invalid DPAPI value).
            var snode = JsonNode.Parse(goodState)!;
            snode["snapshot"]!["HTTP_PROXY"]!["protectedValue"] = Convert.ToBase64String(RandomNumberGenerator.GetBytes(32));
            string tamperedState = snode.ToJsonString();
            Check(tamperedState != goodState, "test tampered protectedValue string");
            File.WriteAllText(w.StatePath, tamperedState);

            w.RecreateEngine();
            int opsBefore = w.Env.TotalMutations;
            var view = w.Engine.Refresh();
            Check(view.StateCorrupted && !string.IsNullOrEmpty(view.StateWarning), "corrupted snapshot ciphertext flagged via Refresh");
            Check(w.Env.TotalMutations == opsBefore && File.ReadAllText(w.StatePath) == tamperedState, "startup leaves corrupted state and env untouched");

            Check(w.Engine.Apply(BaseConfig()).Status == ApplyStatus.CorruptedState, "enable blocked on corrupted state");
            Check(w.Engine.Apply(BaseConfig() with { Enabled = false }).Status == ApplyStatus.CorruptedState, "disable blocked on corrupted state");
            Check(w.Env.TotalMutations == opsBefore && File.ReadAllText(w.StatePath) == tamperedState,
                "neither enable nor disable writes env or overwrites corrupted snapshot");

            var reset = w.Engine.BackupAndResetCorruptedState();
            Check(reset.IsSuccess, "explicit backup-and-reset state succeeds");
            Check(!File.Exists(w.StatePath), "corrupted state file renamed away");
            string stateBackup = Directory.GetFiles(w.DataDir, "state.json.corrupt-*.bak").Single();
            Check(File.ReadAllText(stateBackup) == tamperedState, "corrupted state preserved verbatim in backup file");
            Check(w.Env.TotalMutations == opsBefore && w.Env.Read("HTTP_PROXY").Value == "http://external-later:9999",
                "reset state backup performs zero env modifications");
            Check(!w.Engine.Refresh().StateCorrupted, "state clean after backup reset");
        }
    }

    private static void IsolatedRealRegistryAdapter()
    {
        string guid = Guid.NewGuid().ToString("N");
        string rootSubKey = @"Software\ProxyEnv2.IsolatedTests\" + guid;
        string envSubKey = rootSubKey + @"\Environment";
        string tempDir = System.IO.Path.Combine(System.IO.Path.GetTempPath(), "ProxyEnv2Tests", "RegAdapter-" + guid);

        try
        {
            using (var key = Registry.CurrentUser.CreateSubKey(envSubKey)!)
            {
                key.SetValue("http_proxy", "http://lowercase:111", RegistryValueKind.String);
                key.SetValue("HTTPS_PROXY", "", RegistryValueKind.String);
                key.SetValue("ALL_PROXY", @"%USERPROFILE%\proxy", RegistryValueKind.ExpandString);
                key.SetValue("PATH", @"C:\SentinelPath", RegistryValueKind.String);
            }

            var store = new RegistryEnvironmentStore(envSubKey);
            var broadcaster = new RecordingBroadcaster();
            using var engine = new ProxyEngine(store, broadcaster, new DpapiProtector(), new PhysicalFileStore(), tempDir, envSubKey);

            var startupView = engine.Refresh();
            Check(startupView.StateCorrupted == false, "isolated registry startup read ok");
            using (var key = Registry.CurrentUser.OpenSubKey(envSubKey, false)!)
            {
                Check(key.GetValue("http_proxy", "", RegistryValueOptions.DoNotExpandEnvironmentNames)?.ToString() == "http://lowercase:111",
                    "startup did not modify isolated registry");
            }

            var draft = BaseConfig() with { Auth = true, Username = "reguser", Password = "regpass:@", Bypass = "localhost" };
            var rEn = engine.Apply(draft);
            Check(rEn.IsSuccess, "apply enable against real isolated registry key");
            Check(broadcaster.Count == 1, "engine calls broadcaster once (recording broadcaster in isolated test)");

            using (var key = Registry.CurrentUser.OpenSubKey(envSubKey, false)!)
            {
                Check(key.GetValueNames().Count(n => string.Equals(n, "HTTP_PROXY", StringComparison.OrdinalIgnoreCase)) == 1,
                    "no duplicate differently-cased registry value names created");
                Check(key.GetValueNames().Contains("http_proxy"), "existing lowercase registry value name casing preserved");
                Check(key.GetValueKind("http_proxy") == RegistryValueKind.String, "written kind REG_SZ");
                Check(key.GetValue("http_proxy", null, RegistryValueOptions.DoNotExpandEnvironmentNames)!.ToString() ==
                    "http://" + Uri.EscapeDataString("reguser") + ":" + Uri.EscapeDataString("regpass:@") + "@127.0.0.1:7890",
                    "encoded auth URL written to isolated registry");
                Check(key.GetValueKind("ALL_PROXY") == RegistryValueKind.String, "ALL_PROXY overwritten as REG_SZ");
                Check(Equals(key.GetValue("PATH"), @"C:\SentinelPath"), "PATH value in same subkey untouched");
            }

            Check(engine.Apply(draft with { Enabled = false }).IsSuccess, "disable against real isolated registry key");
            using (var key = Registry.CurrentUser.OpenSubKey(envSubKey, false)!)
            {
                Check(key.GetValue("http_proxy")!.ToString() == "http://lowercase:111" &&
                    key.GetValueKind("http_proxy") == RegistryValueKind.String, "http_proxy restored exact value");
                Check(key.GetValueKind("HTTPS_PROXY") == RegistryValueKind.String &&
                    key.GetValue("HTTPS_PROXY")!.ToString() == "", "empty REG_SZ restored as present empty string");
                Check(key.GetValueKind("ALL_PROXY") == RegistryValueKind.ExpandString &&
                    Equals(key.GetValue("ALL_PROXY", null, RegistryValueOptions.DoNotExpandEnvironmentNames), @"%USERPROFILE%\proxy"),
                    "REG_EXPAND_SZ restored with exact kind and unexpanded raw text");
                Check(!key.GetValueNames().Any(n => string.Equals(n, "NO_PROXY", StringComparison.OrdinalIgnoreCase)),
                    "originally missing NO_PROXY deleted on disable");
                Check(Equals(key.GetValue("PATH"), @"C:\SentinelPath"), "PATH untouched after disable");
            }

            using (var key = Registry.CurrentUser.OpenSubKey(envSubKey, true)!)
                key.SetValue("NO_PROXY", 123, RegistryValueKind.DWord);
            var rDword = engine.Apply(draft);
            Check(rDword.Status == ApplyStatus.UnsupportedType, "real REG_DWORD in HKCU subkey explicitly refused");
            using (var key = Registry.CurrentUser.OpenSubKey(envSubKey, false)!)
            {
                Check(key.GetValueKind("NO_PROXY") == RegistryValueKind.DWord && (int)key.GetValue("NO_PROXY")! == 123,
                    "real REG_DWORD value untouched after refusal");
            }
        }
        finally
        {
            Registry.CurrentUser.DeleteSubKeyTree(rootSubKey, false);
            try
            {
                using var parent = Registry.CurrentUser.OpenSubKey(@"Software\ProxyEnv2.IsolatedTests", false);
                if (parent != null && parent.SubKeyCount == 0 && parent.ValueCount == 0)
                    Registry.CurrentUser.DeleteSubKey(@"Software\ProxyEnv2.IsolatedTests", false);
            }
            catch { }
            try { if (Directory.Exists(tempDir)) Directory.Delete(tempDir, true); } catch { }
        }
        using (var check = Registry.CurrentUser.OpenSubKey(rootSubKey, false))
            Check(check == null, "isolated test registry key cleaned up");
    }

    private static void IsolationFailClosedAndBackupName()
    {
        // A. Pure option resolution with synthetic roots (never touches real dirs).
        using (var tw = new TempDir())
        {
            string la = Path.Combine(tw.Path, "LocalAppData");
            string ra = Path.Combine(tw.Path, "RoamingAppData");
            string up = Path.Combine(tw.Path, "UserProfile");
            string tp = Path.Combine(tw.Path, "TempRoot");
            string prod = Path.Combine(la, "ProxyEnv2"); // pseudo production dir inside synthetic temp only
            string isoRoot = Path.Combine(tp, AppRuntimeOptions.IsolatedRootFolderName);
            string ded = Path.Combine(isoRoot, "Run1");
            string goodKey = @"Software\ProxyEnv2.IsolatedTests\CaseA\Environment";

            var prodOpt = AppRuntimeOptions.Resolve(null, null, la, ra, up, tp);
            Check(prodOpt.ConfigurationError == null && !prodOpt.IsIsolated && prodOpt.EnvSubKey == "Environment" && prodOpt.DataDir == prod,
                "both env vars unset selects production");
            var wsOpt = AppRuntimeOptions.Resolve("  ", "", la, ra, up, tp);
            Check(wsOpt.ConfigurationError == null && !wsOpt.IsIsolated, "whitespace pair treated as both unset");

            var onlyDir = AppRuntimeOptions.Resolve(ded, null, la, ra, up, tp);
            Check(onlyDir.ConfigurationError != null && onlyDir.EnvSubKey != "Environment" && onlyDir.DataDir != prod,
                "only DATA_DIR set fails closed without real Environment or prod data dir");
            var onlyKey = AppRuntimeOptions.Resolve(null, goodKey, la, ra, up, tp);
            Check(onlyKey.ConfigurationError != null && onlyKey.DataDir != prod,
                "only ENV_KEY set fails closed without polluting prod data dir");

            foreach (string badKey in new[]
            {
                "Environment", "environment", @"Environment\sub",
                @"Software\ProxyEnv2.IsolatedTests", @"Software\ProxyEnv2.IsolatedTests\",
                @"Software\ProxyEnv2.IsolatedTests\..\Other\Environment",
                @"Software\Other\Foo", @"Software\ProxyEnv2.IsolatedTests\A\\B"
            })
                Check(AppRuntimeOptions.Resolve(ded, badKey, la, ra, up, tp).ConfigurationError != null,
                    "bad isolated key rejected: " + badKey);

            string[] badDirs =
            [
                prod, prod.ToUpperInvariant(), prod + ".", prod + " ", prod + Path.DirectorySeparatorChar,
                Path.Combine(prod, "..", "ProxyEnv2"),
                Path.Combine(ra, "ProxyEnv"), Path.Combine(ra, "com.proxyenv.portable"), Path.Combine(la, "com.proxyenv.portable"),
                la, ra, up, tp, isoRoot, // roots and isoRoot itself (must be a child, not the root itself)
                Path.Combine(isoRoot, "Run1", "TooDeep"), // nested deeper than single child
                Path.Combine(tw.Path, "ArbitraryElsewhereDir"), // arbitrary dir outside dedicated isolated root
                Path.Combine(isoRoot, "RUN1~1"), // 8.3 short-name marker
                Path.Combine(isoRoot, "Run1.") // trailing dot normalization alias
            ];
            foreach (string badDir in badDirs)
                Check(AppRuntimeOptions.Resolve(badDir, goodKey, la, ra, up, tp).ConfigurationError != null,
                    "bad isolated data dir rejected: " + badDir);
            Check(AppRuntimeOptions.Resolve(@"relative\testdir", goodKey, la, ra, up, tp).ConfigurationError != null,
                "relative data dir rejected");

            var okOpt = AppRuntimeOptions.Resolve(ded + Path.DirectorySeparatorChar, goodKey, la, ra, up, tp);
            Check(okOpt.ConfigurationError == null && okOpt.IsIsolated && okOpt.DataDir == Path.GetFullPath(ded),
                "valid paired dedicated isolated options accepted");

            // --- Real reparse / junction / 8.3 / hardlink / symlink tests using ONLY pseudo prod dirs inside tw ---
            Directory.CreateDirectory(prod);
            File.WriteAllText(Path.Combine(prod, "sentinel.txt"), "PSEUDO-PROD-SENTINEL");
            int prodFilesBefore = Directory.GetFiles(prod, "*", SearchOption.AllDirectories).Length;

            // 1) Intermediate junction + NON-EXISTENT leaf pointing at pseudo prod's parent (la).
            string midJunc = Path.Combine(tw.Path, "MidJunctionToLa");
            if (TryCreateJunction(midJunc, la))
            {
                try
                {
                    Check(AppRuntimeOptions.Resolve(Path.Combine(midJunc, "ProxyEnv2"), goodKey, la, ra, up, tp).ConfigurationError != null,
                        "intermediate junction + child pointing to pseudo prod rejected");
                    Check(AppRuntimeOptions.Resolve(Path.Combine(midJunc, "BrandNewLeafNeverExisted"), goodKey, la, ra, up, tp).ConfigurationError != null,
                        "intermediate junction + non-existent leaf rejected");
                }
                finally { Directory.Delete(midJunc, false); }
            }

            // 2) Dedicated isoRoot itself replaced by junction to la (pseudo prod's parent).
            string tp2 = Path.Combine(tw.Path, "TempRoot2");
            string isoRoot2 = Path.Combine(tp2, AppRuntimeOptions.IsolatedRootFolderName);
            Directory.CreateDirectory(tp2);
            if (TryCreateJunction(isoRoot2, la))
            {
                try
                {
                    Check(AppRuntimeOptions.Resolve(Path.Combine(isoRoot2, "ProxyEnv2"), goodKey, la, ra, up, tp2).ConfigurationError != null,
                        "isoRoot itself being junction to pseudo prod parent is rejected via chain reparse check");
                }
                finally { Directory.Delete(isoRoot2, false); }
            }

            // 3) Leaf inside real isoRoot is itself a junction to pseudo prod.
            Directory.CreateDirectory(isoRoot);
            string leafJunc = Path.Combine(isoRoot, "LeafJunction");
            if (TryCreateJunction(leafJunc, prod))
            {
                try
                {
                    Check(AppRuntimeOptions.Resolve(leafJunc, goodKey, la, ra, up, tp).ConfigurationError != null,
                        "leaf junction inside dedicated root pointing to pseudo prod rejected");
                }
                finally { Directory.Delete(leafJunc, false); }
            }

            // 4) 8.3 short name alias of an existing child inside isoRoot (if volume has 8.3 enabled).
            string longChild = Path.Combine(isoRoot, "LongChildDirectoryName");
            Directory.CreateDirectory(longChild);
            var sbShort = new StringBuilder(1024);
            int sn = GetShortPathNameW(longChild, sbShort, sbShort.Capacity);
            string shortPath = sn > 0 && sn < sbShort.Capacity ? sbShort.ToString() : longChild;
            Check(AppRuntimeOptions.Resolve(shortPath, goodKey, la, ra, up, tp).ConfigurationError != null ||
                  string.Equals(shortPath, longChild, StringComparison.OrdinalIgnoreCase),
                  "8.3 short path alias rejected when present");

            // 5) Hardlink on config.json inside an existing valid isolated child -> Resolve rejects; PhysicalFileStore refuses all ops.
            string hardDir = Path.Combine(isoRoot, "HardlinkCase");
            Directory.CreateDirectory(hardDir);
            Check(AppRuntimeOptions.Resolve(hardDir, goodKey, la, ra, up, tp).ConfigurationError == null, "clean dir accepted before planting hardlink");
            string victimHard = Path.Combine(tw.Path, "hardlink-victim.txt");
            File.WriteAllText(victimHard, "HARDLINK-VICTIM-CONTENT");
            Check(CreateHardLinkW(Path.Combine(hardDir, "config.json"), victimHard, IntPtr.Zero),
                "hardlink created (no admin needed on NTFS)");
            Check(AppRuntimeOptions.Resolve(hardDir, goodKey, la, ra, up, tp).ConfigurationError != null,
                "hardlinked config.json inside test dir rejected by Resolve");
            var pfs = new PhysicalFileStore();
            bool readThrew = false, writeThrew = false, moveThrew = false, delThrew = false;
            try { _ = pfs.ReadAllText(Path.Combine(hardDir, "config.json")); } catch (IOException) { readThrew = true; }
            try { pfs.WriteAtomic(Path.Combine(hardDir, "config.json"), "overwrite"); } catch (IOException) { writeThrew = true; }
            try { pfs.Move(Path.Combine(hardDir, "config.json"), Path.Combine(hardDir, "moved.json")); } catch (IOException) { moveThrew = true; }
            try { pfs.Delete(Path.Combine(hardDir, "config.json")); } catch (IOException) { delThrew = true; }
            Check(readThrew && writeThrew && moveThrew && delThrew, "PhysicalFileStore refuses read/write/move/delete on hardlinked file");
            Check(File.ReadAllText(victimHard) == "HARDLINK-VICTIM-CONTENT", "hardlink victim content never touched");
            // PhysicalFileStore also refuses symlink file write/read if symlink creation privilege exists.
            string symPath = Path.Combine(hardDir, "state.json");
            bool symCreated = false;
            try { File.CreateSymbolicLink(symPath, victimHard); symCreated = true; }
            catch { symCreated = false; } // privilege not held without admin/Developer Mode
            if (symCreated)
            {
                try
                {
                    bool symReadThrew = false, symWriteThrew = false;
                    try { _ = pfs.ReadAllText(symPath); } catch (IOException) { symReadThrew = true; }
                    try { pfs.WriteAtomic(symPath, "overwrite"); } catch (IOException) { symWriteThrew = true; }
                    Check(symReadThrew && symWriteThrew && File.ReadAllText(victimHard) == "HARDLINK-VICTIM-CONTENT",
                        "PhysicalFileStore refuses symlink config/state files and never follows them");
                    Check(AppRuntimeOptions.Resolve(hardDir, goodKey, la, ra, up, tp).ConfigurationError != null,
                        "symlink state.json inside existing isolated dir rejected by Resolve");
                }
                finally { File.Delete(symPath); }
            }

            Check(File.ReadAllText(Path.Combine(prod, "sentinel.txt")) == "PSEUDO-PROD-SENTINEL" &&
                Directory.GetFiles(prod, "*", SearchOption.AllDirectories).Length == prodFilesBefore,
                "pseudo production directory never touched or written by isolation checks");
        }

        // B. Real FromEnvironment process env reads (child test process only, restored in finally).
        string? origDirVar = Environment.GetEnvironmentVariable(AppRuntimeOptions.DataDirEnvVar);
        string? origKeyVar = Environment.GetEnvironmentVariable(AppRuntimeOptions.EnvKeyEnvVar);
        string neverCreatedDir = Path.Combine(Path.GetTempPath(), "ProxyEnv2FailClosedNever-" + Guid.NewGuid().ToString("N"));
        try
        {
            Environment.SetEnvironmentVariable(AppRuntimeOptions.DataDirEnvVar, neverCreatedDir, EnvironmentVariableTarget.Process);
            Environment.SetEnvironmentVariable(AppRuntimeOptions.EnvKeyEnvVar, null, EnvironmentVariableTarget.Process);
            var bad1 = AppRuntimeOptions.FromEnvironment();
            Check(bad1.ConfigurationError != null && bad1.EnvSubKey != "Environment", "FromEnvironment fails closed when only DATA_DIR set");

            Environment.SetEnvironmentVariable(AppRuntimeOptions.DataDirEnvVar, null, EnvironmentVariableTarget.Process);
            Environment.SetEnvironmentVariable(AppRuntimeOptions.EnvKeyEnvVar, @"Software\ProxyEnv2.IsolatedTests\Proc\Environment", EnvironmentVariableTarget.Process);
            var bad2 = AppRuntimeOptions.FromEnvironment();
            Check(bad2.ConfigurationError != null && bad2.DataDir != AppRuntimeOptions.DefaultDataDir, "FromEnvironment fails closed when only ENV_KEY set");

            Environment.SetEnvironmentVariable(AppRuntimeOptions.EnvKeyEnvVar, "Environment", EnvironmentVariableTarget.Process);
            Environment.SetEnvironmentVariable(AppRuntimeOptions.DataDirEnvVar, neverCreatedDir, EnvironmentVariableTarget.Process);
            Check(AppRuntimeOptions.FromEnvironment().ConfigurationError != null, "FromEnvironment rejects explicit Environment key");

            using var lockedEngine = new ProxyEngine(new LockedEnvironmentStore(), new RecordingBroadcaster(), new DpapiProtector(),
                new LockedFileStore(), bad2.DataDir, bad2.EnvSubKey);
            var applyBad = lockedEngine.Apply(BaseConfig());
            Check(!applyBad.IsSuccess && !Directory.Exists(neverCreatedDir) && !Directory.Exists(bad2.DataDir),
                "locked stores cause Apply to fail without creating any directory or touching disk/registry");
            Check(new LockedEnvironmentStore().Read("HTTP_PROXY") == EnvValue.Missing, "LockedEnvironmentStore never touches registry");
        }
        finally
        {
            Environment.SetEnvironmentVariable(AppRuntimeOptions.DataDirEnvVar, origDirVar, EnvironmentVariableTarget.Process);
            Environment.SetEnvironmentVariable(AppRuntimeOptions.EnvKeyEnvVar, origKeyVar, EnvironmentVariableTarget.Process);
        }

        // C. Tampered pending.backupName traversal/absolute/unpatterned names rejected, victim untouched.
        string victimOutside = Path.Combine(Path.GetTempPath(), "ProxyEnv2Victim-" + Guid.NewGuid().ToString("N") + ".txt");
        File.WriteAllText(victimOutside, "DO-NOT-MOVE-SENTINEL");
        try
        {
            // Build the exact relative traversal to our temp victim in its own case.
            foreach (string mode in new[] { "relTraverse", "abs", "sub", "plainConfig", "badPattern", "upperHex" })
            {
                using var w = new World();
                w.Env.Seed("HTTP_PROXY", EnvValue.Of("http://orig:1"));
                bool fail = true;
                w.Env.FailOnWrite = (name, val) => fail &&
                    (name == "ALL_PROXY" || (name == "HTTP_PROXY" && val.Value == "http://orig:1")) ? new IOException("fail") : null;
                Check(w.Engine.Apply(BaseConfig()).Status == ApplyStatus.RollbackFailed, "setup pending state exists");
                fail = false;

                string relToVictim = Path.GetRelativePath(w.DataDir, victimOutside);
                string bad = mode switch
                {
                    "relTraverse" => relToVictim,
                    "abs" => victimOutside,
                    "sub" => @"sub\config.json.corrupt-20261231120000-abcdef.bak",
                    "plainConfig" => "config.json",
                    "badPattern" => "config.json.corrupt-2026-abc.bak",
                    _ => "config.json.corrupt-20261231120000-ABCDEF.bak"
                };

                var node = JsonNode.Parse(File.ReadAllText(w.StatePath))!;
                node["pending"]!["backupName"] = bad;
                File.WriteAllText(w.StatePath, node.ToJsonString());
                string tamperedBytes = File.ReadAllText(w.StatePath);

                w.RecreateEngine();
                Check(w.Engine.Refresh().StateCorrupted, "unsafe BackupName (" + mode + ") treated as corrupted journal on read");
                Check(w.Engine.RecoverPending().Status == ApplyStatus.CorruptedState, "RecoverPending refuses unsafe BackupName");
                Check(w.Engine.Apply(BaseConfig() with { Enabled = false }).Status == ApplyStatus.CorruptedState,
                    "Apply refuses while journal with unsafe BackupName present");
                Check(File.Exists(victimOutside) && File.ReadAllText(victimOutside) == "DO-NOT-MOVE-SENTINEL",
                    "victim file outside dataDir never moved or deleted");
                Check(File.ReadAllText(w.StatePath) == tamperedBytes, "corrupted journal not silently overwritten");
            }
        }
        finally { try { File.Delete(victimOutside); } catch { } }
    }

    private static void ConfigOnlyCorruptedBackupFlow()
    {
        const string garbage = "{ CORRUPTED_GARBAGE_SENTINEL_9911 : not json";
        var disDraft = BaseConfig() with { Enabled = false };

        // 1) Confirm-before + pure config-only disable confirmed Apply backs up exact bytes (not direct overwrite).
        using (var w = new World())
        {
            Directory.CreateDirectory(w.DataDir);
            File.WriteAllText(w.ConfigPath, garbage);
            var refused = w.Engine.Apply(disDraft);
            Check(refused.Status == ApplyStatus.CorruptedConfig, "config-only corrupted apply refused without confirmation");
            Check(File.ReadAllText(w.ConfigPath) == garbage && w.Files.WrittenPaths.Count == 0 && w.Env.TotalMutations == 0,
                "unconfirmed refusal touches neither config nor journal nor env");

            var ok = w.Engine.Apply(disDraft, confirmConfigBackup: true);
            Check(ok.IsSuccess, "confirmed config-only disable apply succeeds");
            string bak = Directory.GetFiles(w.DataDir, "config.json.corrupt-*.bak").Single();
            Check(File.ReadAllText(bak) == garbage, "corrupted original bytes preserved verbatim in .bak on config-only path");
            Check(w.Engine.Refresh().SavedConfig == disDraft && !w.Engine.Refresh().ConfigCorrupted, "new config saved and clean");
            Check(w.Env.TotalMutations == 0 && w.Broadcast.Count == 0, "config-only disable writes zero env values and broadcasts zero times");
        }

        // 2) Config-only C1 config write failure rolls back backup: original garbage restored byte-identical.
        using (var w = new World())
        {
            Directory.CreateDirectory(w.DataDir);
            File.WriteAllText(w.ConfigPath, garbage);
            w.Files.FailOnWriteAtomic = (path, attempt) => path.EndsWith("config.json") ? new IOException("disk full") : null;
            var r = w.Engine.Apply(disDraft, confirmConfigBackup: true);
            Check(r.Status == ApplyStatus.Failed && r.RolledBack, "failed config-only write reports rolled back");
            Check(File.Exists(w.ConfigPath) && File.ReadAllText(w.ConfigPath) == garbage,
                "original corrupted config bytes restored verbatim after failed config-only write");
            Check(Directory.GetFiles(w.DataDir, "*.bak").Length == 0, "backup file moved back, none orphaned");
            Check(!w.Engine.Refresh().NeedsRecovery, "clean rollback clears pending recovery state");
            Check(w.Env.TotalMutations == 0 && w.Broadcast.Count == 0, "config-only rollback performs zero env writes and zero broadcasts");
            Check(!r.Message.Contains("CORRUPTED_GARBAGE_SENTINEL_9911"), "error message never echoes corrupted file content");

            w.Files.FailOnWriteAtomic = null;
            Check(w.Engine.Apply(disDraft, confirmConfigBackup: true).IsSuccess, "retry after config-only failure succeeds and backs up");
            Check(File.ReadAllText(Directory.GetFiles(w.DataDir, "config.json.corrupt-*.bak").Single()) == garbage, "retry backup exact bytes");
        }

        // 3) Move to backup succeeds but throws afterwards -> backup on disk detected and restored verbatim.
        using (var w = new World())
        {
            Directory.CreateDirectory(w.DataDir);
            File.WriteAllText(w.ConfigPath, garbage);
            bool failOnce = true;
            w.Files.AfterMove = (src, dest) =>
            {
                if (failOnce && dest.EndsWith(".bak")) { failOnce = false; return new IOException("throw after move completed"); }
                return null;
            };
            var r = w.Engine.Apply(disDraft, confirmConfigBackup: true);
            Check(!r.IsSuccess && File.ReadAllText(w.ConfigPath) == garbage,
                "Move-succeeded-then-threw still restores original config from backup");
            Check(Directory.GetFiles(w.DataDir, "*.bak").Length == 0 && !w.Engine.Refresh().NeedsRecovery, "backup cleaned and journal clean");
        }

        // 4) Rollback move-back fails persistently -> RollbackFailed keeps Pending and .bak; RecoverPending after restart restores bytes.
        using (var w = new World())
        {
            Directory.CreateDirectory(w.DataDir);
            File.WriteAllText(w.ConfigPath, garbage);
            bool blockMoveBack = true;
            w.Files.FailOnWriteAtomic = (path, attempt) => path.EndsWith("config.json") ? new IOException("config write blocked") : null;
            w.Files.FailOnMove = (src, dst) => blockMoveBack && src.EndsWith(".bak") ? new IOException("move back blocked") : null;

            var r = w.Engine.Apply(disDraft, confirmConfigBackup: true);
            Check(r.Status == ApplyStatus.RollbackFailed, "move-back failure surfaces RollbackFailed");
            Check(w.Engine.Refresh().NeedsRecovery, "recovery required remains visible");
            string bakStillThere = Directory.GetFiles(w.DataDir, "config.json.corrupt-*.bak").Single();
            Check(File.ReadAllText(bakStillThere) == garbage, "original bytes still safely preserved in .bak, never lost");
            Check(!File.Exists(w.ConfigPath), "broken config.json absent while original safe in .bak");

            w.RecreateEngine();
            Check(w.Engine.Refresh().NeedsRecovery, "new instance after restart sees pending recovery");
            Check(!File.ReadAllText(w.StatePath).Contains("CORRUPTED_GARBAGE_SENTINEL_9911"),
                "state.json never stores raw previous corrupted config text");

            blockMoveBack = false;
            w.Files.FailOnWriteAtomic = null;
            var rec = w.Engine.RecoverPending();
            Check(rec.IsSuccess, "RecoverPending after restart restores original config from backup");
            Check(File.Exists(w.ConfigPath) && File.ReadAllText(w.ConfigPath) == garbage, "recovered config.json byte-identical to original garbage");
            Check(Directory.GetFiles(w.DataDir, "*.bak").Length == 0 && !w.Engine.Refresh().NeedsRecovery, "recovery complete and clean");
        }
    }

    private static void BaselineStabilityAndConflictApply()
    {
        // Required sequence: B edits -> A commits -> B refresh/views -> B Apply refused -> B explicit reload -> B can apply.
        using (var w = new World())
        {
            using var eA = new ProxyEngine(w.Env, w.Broadcast, w.Protector, w.Files, w.DataDir);
            var eB = w.Engine;
            eA.ReloadSaved();
            eB.ReloadSaved();

            var draftB = BaseConfig() with { HttpAddress = new Endpoint("127.0.0.1", "8888") };
            eB.Refresh(draftB); // B edits draft (view refresh)

            var draftA = BaseConfig() with { HttpAddress = new Endpoint("127.0.0.1", "7777") };
            Check(eA.Apply(draftA).IsSuccess, "A commits draft A");

            // B views/refreshes preview (UI does this on edit and again right before ApplyChanges).
            var viewB = eB.Refresh(draftB);
            Check(viewB.SavedConfig == draftA, "view sees A's saved config on disk while baseline unchanged");
            _ = eB.GetSavedOrDefault();

            int opsBeforeB = w.Env.TotalMutations;
            eB.Refresh(draftB); // UI ApplyChanges also calls Refresh() before engine.Apply
            var rejected = eB.Apply(draftB);
            Check(rejected.Status == ApplyStatus.ConcurrentModified, "B Apply refused after A commit despite B Refresh calls");
            Check(w.Env.TotalMutations == opsBeforeB && w.Env.Read("HTTP_PROXY").Value == "http://127.0.0.1:7777",
                "B refusal leaves A env values untouched");
            Check(eA.Refresh().SavedConfig == draftA, "B refusal leaves A saved config on disk untouched");

            // B explicitly reloads -> adopts A's saved config and new revision baseline from same read.
            var loaded = eB.ReloadSaved();
            Check(loaded.SavedConfig == draftA, "explicit ReloadSaved returns A's saved config");
            Check(eB.Apply(draftB).IsSuccess && w.Env.Read("HTTP_PROXY").Value == "http://127.0.0.1:8888",
                "after explicit reload B can apply its reviewed draft");

            // Discard also explicitly adopts latest revision. A must also reload after B's intervening commit.
            eA.ReloadSaved();
            Check(eA.Apply(draftA with { HttpAddress = new Endpoint("127.0.0.1", "6666") }).IsSuccess, "A reloads then commits again");
            Check(eB.Apply(BaseConfig() with { HttpAddress = new Endpoint("127.0.0.1", "5555") }).Status == ApplyStatus.ConcurrentModified,
                "B stale again after A second commit");
            _ = eB.ReloadSaved(); // Discard path
            Check(eB.Apply(BaseConfig() with { HttpAddress = new Endpoint("127.0.0.1", "5555") }).IsSuccess,
                "Discard baseline reload unblocks subsequent explicit apply");
        }

        // External-only conflict with unchanged (non-dirty) draft: Apply must have an actionable path and never overwrite silently.
        using (var w = new World())
        {
            var c = BaseConfig();
            Check(w.Engine.Apply(c).IsSuccess, "baseline enable");
            w.Env.Seed("NO_PROXY", EnvValue.Of("external.only.bypass")); // external change to NO_PROXY target
            int opsBefore = w.Env.TotalMutations;

            var view = w.Engine.Refresh(c);
            Check(view.SavedConfig == c, "draft equals saved config (not dirty)");
            Check(view.Variables.Count(v => v.WouldWrite) == 0, "no preview write rows (old logic would disable Apply)");
            Check(view.ActionableConflicts.Contains("NO_PROXY"), "ActionableConflicts exposes external conflict so UI enables Apply");

            var refused = w.Engine.Apply(c); // ConflictMode.Fail default from button click
            Check(refused.Status == ApplyStatus.Conflict && refused.Variables.Contains("NO_PROXY"), "clicking Apply surfaces Conflict for resolution");
            Check(w.Env.TotalMutations == opsBefore && w.Env.Read("NO_PROXY").Value == "external.only.bypass",
                "conflict path never silently overwrites external value");

            Check(ApplyConfirmed(w.Engine, c, ConflictMode.KeepExternal).IsSuccess, "user choosing KeepExternal succeeds");
            Check(w.Env.Read("NO_PROXY").Value == "external.only.bypass", "KeepExternal preserved external value");
        }
    }

    private static void RaceWindowsAndNonStringDisable()
    {
        // A. Third party changes item 2 to a different value after item 1 write -> abort batch, preserve external, roll back written item 1 only.
        using (var w = new World())
        {
            w.Env.Seed("HTTP_PROXY", EnvValue.Of("http://orig.http:111"));
            w.Env.Seed("NO_PROXY", EnvValue.Of("orig.bypass"));
            bool injected = false;
            w.Env.AfterMutate = (name, val) =>
            {
                if (!injected && name == "HTTP_PROXY")
                {
                    injected = true;
                    w.Env.Seed("HTTPS_PROXY", EnvValue.Of("http://thirdparty.external:7777"));
                }
            };
            var r = w.Engine.Apply(BaseConfig());
            Check(r.Status == ApplyStatus.Failed && r.RolledBack, "mid-batch external change on item 2 aborts and rolls back");
            Check(r.Message.Contains("外部并发修改") && r.Message.Contains("HTTPS_PROXY"), "abort message names race variable without values");
            Check(w.Env.Read("HTTP_PROXY") == EnvValue.Of("http://orig.http:111"), "already-written item 1 rolled back to preBatch");
            Check(w.Env.Read("HTTPS_PROXY").Value == "http://thirdparty.external:7777", "externally changed item 2 preserved verbatim");
            Check(!w.Env.Read("ALL_PROXY").Exists && w.Env.Read("NO_PROXY").Value == "orig.bypass", "items 3 and 4 never attempted and untouched");
            Check(w.Env.WriteCountByName.GetValueOrDefault("HTTPS_PROXY") == 0, "engine performed zero Write calls to raced item 2");
            Check(w.Env.WriteCountByName.GetValueOrDefault("NO_PROXY") == 0, "engine performed zero Write calls to item 4");
            Check(w.Broadcast.Count == 1, "at most one broadcast after abort and rollback");
            Check(!w.Engine.Refresh().NeedsRecovery && !w.Engine.Refresh().Owned, "clean abort rollback leaves no pending and not owned");
            Check(!File.Exists(w.ConfigPath), "aborted enable does not save config.json");
        }

        // B. Third party changes item 2 to EXACT planned target value after item 1 write -> still detected vs preBatch and preserved.
        using (var w = new World())
        {
            w.Env.Seed("HTTPS_PROXY", EnvValue.Of("http://orig.https:222"));
            var draft = BaseConfig();
            string plannedHttps = draft.HttpUrl; // HTTP_PROXY/HTTPS_PROXY both draft.HttpUrl
            bool injected = false;
            w.Env.AfterMutate = (name, val) =>
            {
                if (!injected && name == "HTTP_PROXY")
                {
                    injected = true;
                    w.Env.Seed("HTTPS_PROXY", EnvValue.Of(plannedHttps));
                }
            };
            var r = w.Engine.Apply(draft);
            Check(r.Status == ApplyStatus.Failed && r.RolledBack, "race to exact target value still aborts batch");
            Check(w.Env.Read("HTTPS_PROXY").Value == plannedHttps && w.Env.Read("HTTPS_PROXY").Exists,
                "item 2 holding external value equal to planned target is NOT restored to preBatch");
            Check(w.Env.WriteCountByName.GetValueOrDefault("HTTPS_PROXY") == 0, "item 2 never written by engine");
            Check(!w.Env.Read("HTTP_PROXY").Exists && w.Env.DeleteCountByName.GetValueOrDefault("HTTP_PROXY") == 1,
                "item 1 (originally missing) rolled back via Delete");
        }

        // C. Synchronous failure on item 3 while external writes UNATTEMPTED item 4 to exact planned target -> item 4 untouched.
        using (var w = new World())
        {
            w.Env.Seed("NO_PROXY", EnvValue.Of("original.bypass"));
            var draft = BaseConfig() with { Bypass = "planned.bypass.example" };
            bool injected = false;
            w.Env.AfterMutate = (name, val) =>
            {
                if (!injected && name == "HTTP_PROXY")
                {
                    injected = true;
                    w.Env.Seed("NO_PROXY", EnvValue.Of("planned.bypass.example"));
                }
            };
            w.Env.FailOnWrite = (name, val) => name == "ALL_PROXY" ? new IOException("ALL_PROXY blocked") : null;

            var r = w.Engine.Apply(draft);
            Check(r.Status == ApplyStatus.Failed && r.RolledBack, "sync item 3 failure rolled back");
            Check(!w.Env.Read("HTTP_PROXY").Exists && !w.Env.Read("HTTPS_PROXY").Exists && !w.Env.Read("ALL_PROXY").Exists,
                "attempted items rolled back to original missing");
            Check(w.Env.Read("NO_PROXY").Value == "planned.bypass.example",
                "unattempted item 4 external write equal to target NOT rolled back to original");
            Check(w.Env.WriteCountByName.GetValueOrDefault("NO_PROXY") == 0 && w.Env.DeleteCountByName.GetValueOrDefault("NO_PROXY") == 0,
                "rollback issued zero writes and zero deletes to unattempted item 4");
        }

        // D. External modification during disable -> abort disable, preserve external, roll back partial disable; second disable handles it cleanly.
        using (var w = new World())
        {
            w.Env.Seed("HTTP_PROXY", EnvValue.Missing);
            w.Env.Seed("HTTPS_PROXY", EnvValue.Of("http://orig.https:111"));
            w.Env.Seed("NO_PROXY", EnvValue.Of("orig.bypass"));
            Check(w.Engine.Apply(BaseConfig()).IsSuccess, "enable before race-on-disable test");

            bool injected = false;
            w.Env.AfterMutate = (name, val) =>
            {
                if (!injected && name == "HTTP_PROXY" && !val.Exists)
                {
                    injected = true;
                    w.Env.Seed("HTTPS_PROXY", EnvValue.Of("http://external.in.disable:5555"));
                }
            };
            var disDraft = BaseConfig() with { Enabled = false };
            int bBefore = w.Broadcast.Count;
            var r = w.Engine.Apply(disDraft);
            Check(r.Status == ApplyStatus.Failed && r.RolledBack, "external change during disable aborts and rolls back partial disable");
            Check(r.Message.Contains("外部并发修改") && r.Message.Contains("HTTPS_PROXY"), "disable abort message clear");
            Check(w.Env.Read("HTTP_PROXY") == EnvValue.Of("http://127.0.0.1:7890"), "partially disabled HTTP_PROXY rolled back to pre-disable managed value");
            Check(w.Env.Read("HTTPS_PROXY").Value == "http://external.in.disable:5555", "external value set during disable preserved, not overwritten");
            Check(w.Env.Read("ALL_PROXY").Value == BaseConfig().SocksUrl && w.Env.Read("NO_PROXY").Value == "localhost,127.0.0.1",
                "unattempted disable vars untouched");
            Check(w.Engine.Refresh().SavedConfig.Enabled == true, "aborted disable does not persist Enabled=false config");
            Check(!w.Engine.Refresh().NeedsRecovery, "disable abort rollback clean");
            Check(w.Broadcast.Count - bBefore == 1, "disable abort broadcasts at most once");

            // Retry disable now: external HTTPS_PROXY preserved, all remaining managed vars restored.
            w.Env.AfterMutate = null;
            var retryDis = w.Engine.Apply(disDraft);
            Check(retryDis.IsSuccess, "subsequent disable after race succeeds");
            Check(w.Env.Read("HTTPS_PROXY").Value == "http://external.in.disable:5555" && !w.Env.Read("HTTP_PROXY").Exists
                && !w.Env.Read("ALL_PROXY").Exists && w.Env.Read("NO_PROXY").Value == "orig.bypass",
                "subsequent disable restores still-owned vars and preserves external var");
        }

        // E. Managed variable replaced externally by non-string REG_DWORD: disable preserves it and restores other managed vars.
        using (var w = new World())
        {
            w.Env.Seed("NO_PROXY", EnvValue.Of("orig.bypass"));
            Check(w.Engine.Apply(BaseConfig()).IsSuccess, "enable before non-string replacement");
            var dword = new EnvValue(true, "", EnvValueKind.Other, "REG_DWORD");
            w.Env.Seed("HTTPS_PROXY", dword);

            var disDraft = BaseConfig() with { Enabled = false };
            var view = w.Engine.Refresh(disDraft);
            Check(view.UnsupportedTypeVars.Count == 0, "disable plan not blocked by unsupported external type");
            Check(view.Variables.Single(v => v.Name == "HTTPS_PROXY").TargetDisplay.Contains("保留外部"), "preview shows non-string external var preserved");

            var r = w.Engine.Apply(disDraft);
            Check(r.IsSuccess, "disable succeeds when a managed var was externally replaced with REG_DWORD");
            Check(r.Message.Contains("HTTPS_PROXY"), "disable summary lists preserved non-string external variable");
            Check(w.Env.Read("HTTPS_PROXY").Kind == EnvValueKind.Other && w.Env.Read("HTTPS_PROXY").OtherKind == "REG_DWORD",
                "external REG_DWORD value never written or deleted");
            Check(!w.Env.Read("HTTP_PROXY").Exists && !w.Env.Read("ALL_PROXY").Exists && w.Env.Read("NO_PROXY").Value == "orig.bypass",
                "other still-managed variables restored to originals");
            Check(!w.Engine.Refresh().Owned && !w.Engine.Refresh().NeedsRecovery, "ownership cleared cleanly");
            Check(w.Broadcast.Count == 2, "one broadcast for enable and one for disable, none extra");
        }
    }

    private static void ConflictTokenBinding()
    {
        using var w = new World();
        var baseCfg = BaseConfig();
        Check(w.Engine.Apply(baseCfg).IsSuccess, "enable baseline before token tests");
        w.Env.Seed("HTTPS_PROXY", EnvValue.Of("http://first.https.external:1001"));
        var draft = baseCfg with { HttpAddress = new Endpoint("127.0.0.1", "7891") };
        int opsBaseline = w.Env.TotalMutations;

        var first = w.Engine.Apply(draft, ConflictMode.Fail);
        Check(first.Status == ApplyStatus.Conflict && first.Token != null, "first conflict returns bound token");
        Check(first.Token!.Items.Select(i => i.Name).SequenceEqual(new[] { "HTTPS_PROXY" }), "token1 lists only HTTPS_PROXY");

        // Raw global Overwrite/KeepExternal without a token can NEVER execute.
        Check(w.Engine.Apply(draft, ConflictMode.Overwrite, confirmedConflict: null).Status == ApplyStatus.Conflict,
            "Overwrite without token refused");
        Check(w.Engine.Apply(draft, ConflictMode.KeepExternal, confirmedConflict: null).Status == ApplyStatus.Conflict,
            "KeepExternal without token refused");

        // A. During dialog 1 wait, HTTP (not previously listed) also changes externally -> stale confirmation refused.
        w.Env.Seed("HTTP_PROXY", EnvValue.Of("http://http.external.during.wait:2002"));
        var second = w.Engine.Apply(draft, ConflictMode.Overwrite, confirmedConflict: first.Token);
        Check(second.Status == ApplyStatus.Conflict && second.Token != null, "stale token after new HTTP conflict returns fresh Conflict");
        Check(second.Token!.Items.Select(i => i.Name).SequenceEqual(new[] { "HTTP_PROXY", "HTTPS_PROXY" }),
            "token2 now lists both HTTP_PROXY and HTTPS_PROXY");
        Check(w.Env.Read("HTTP_PROXY").Value == "http://http.external.during.wait:2002" &&
            w.Env.Read("HTTPS_PROXY").Value == "http://first.https.external:1001",
            "neither newly-changed HTTP nor HTTPS overwritten by stale Overwrite confirmation");
        Check(w.Env.TotalMutations == opsBaseline, "stale token rejection performs zero env mutations");

        // B. Same variable's value changes AGAIN during second dialog wait -> refused again.
        w.Env.Seed("HTTPS_PROXY", EnvValue.Of("http://second.https.external:1003"));
        var third = w.Engine.Apply(draft, ConflictMode.Overwrite, confirmedConflict: second.Token);
        Check(third.Status == ApplyStatus.Conflict && third.Token != null, "same variable value changed again -> refused and new token issued");
        Check(w.Env.Read("HTTPS_PROXY").Value == "http://second.https.external:1003",
            "re-changed HTTPS external value NOT overwritten by previous confirmation");
        Check(w.Engine.Apply(draft, ConflictMode.KeepExternal, confirmedConflict: second.Token).Status == ApplyStatus.Conflict,
            "KeepExternal with stale token also refused");
        Check(w.Env.TotalMutations == opsBaseline, "all stale token attempts performed zero env mutations");

        // C. Fresh matching token succeeds and restores original snapshot on disable (Overwrite did not misrecord external as original).
        var ok = w.Engine.Apply(draft, ConflictMode.Overwrite, confirmedConflict: third.Token);
        Check(ok.IsSuccess, "Overwrite succeeds once token matches exact current conflict set and values");
        Check(w.Env.Read("HTTP_PROXY").Value == draft.HttpUrl && w.Env.Read("HTTPS_PROXY").Value == draft.HttpUrl,
            "confirmed variables updated to draft target");
        Check(w.Engine.Apply(draft with { Enabled = false }).IsSuccess, "disable after confirmed overwrite");
        Check(!w.Env.Read("HTTP_PROXY").Exists && !w.Env.Read("HTTPS_PROXY").Exists,
            "original pre-first-enable snapshot (missing) restored, external URLs never misrecorded");
        Check(first.Token.ToString()!.IndexOf("1001", StringComparison.Ordinal) < 0, "ConflictToken.ToString leaks no values");

        // D. Token set shrinks (conflict resolved externally during wait) -> refused, no unintended write.
        using var w2 = new World();
        w2.Engine.Apply(baseCfg);
        w2.Env.Seed("NO_PROXY", EnvValue.Of("ext.bypass.only"));
        var p1 = w2.Engine.Apply(baseCfg, ConflictMode.Fail);
        Check(p1.Token != null && p1.Token.Items.Count == 1, "setup NO_PROXY conflict token");
        // External restores NO_PROXY to our exact lastWritten target so NO_PROXY no longer conflicts.
        w2.Env.Seed("NO_PROXY", EnvValue.Of(baseCfg.Bypass));
        var afterResolve = w2.Engine.Apply(baseCfg with { HttpAddress = new Endpoint("127.0.0.1", "7900") },
            ConflictMode.KeepExternal, confirmedConflict: p1.Token);
        Check(afterResolve.Status == ApplyStatus.Conflict, "conflict set shrinking during wait requires re-evaluation");
    }

    private static void AttemptedItemsRecoveryGate()
    {
        // Parent's exact scenario:
        // - Item 1 (HTTP_PROXY) is written by us, and its synchronous rollback FAILS.
        // - Item 2 (HTTPS_PROXY) is NEVER attempted by us (external set it to exact planned target, aborting item 2 pre-check before registration).
        // - After restart, manual RecoverPending must restore ONLY item 1 and leave item 2 untouched.
        using (var w = new World())
        {
            w.Env.Seed("HTTP_PROXY", EnvValue.Of("http://orig.first:111"));
            // HTTPS_PROXY originally missing -> preBatch Missing. If recovery wrongly restores it, it gets DELETED!
            w.Env.Seed("ALL_PROXY", EnvValue.Of("http://orig.all:333"));
            w.Env.Seed("NO_PROXY", EnvValue.Of("orig.np"));
            var draft = BaseConfig(); // HTTP_PROXY & HTTPS_PROXY planned values both draft.HttpUrl
            string plannedTarget = draft.HttpUrl;

            bool injectExternal = true;
            w.Env.AfterMutate = (name, val) =>
            {
                if (injectExternal && name == "HTTP_PROXY")
                {
                    injectExternal = false;
                    // Third party writes item 2 to EXACT planned target right after item 1 write (engine never wrote item 2).
                    w.Env.Seed("HTTPS_PROXY", EnvValue.Of(plannedTarget));
                }
            };
            // Rollback of item 1 back to original fails -> leaves partial state + durable Pending.
            w.Env.FailOnWrite = (name, val) =>
                name == "HTTP_PROXY" && val.Value == "http://orig.first:111"
                    ? new IOException("rollback of item 1 failed") : null;

            var r = w.Engine.Apply(draft);
            Check(r.Status == ApplyStatus.RollbackFailed, "scenario produces RollbackFailed with durable pending");
            Check(w.Env.Read("HTTP_PROXY").Value == plannedTarget, "item 1 still holds our written value (rollback failed)");
            Check(w.Env.Read("HTTPS_PROXY").Value == plannedTarget, "item 2 holds third-party value equal to planned target");

            // Inspect durable JSON: planned map may mention item 2, but AttemptedItems lists ONLY item 1.
            using (var doc = JsonDocument.Parse(File.ReadAllText(w.StatePath)))
            {
                var pend = doc.RootElement.GetProperty("pending");
                var attempted = pend.GetProperty("attemptedItems").EnumerateArray().Select(x => x.GetString()!).ToArray();
                Check(attempted.SequenceEqual(new[] { "HTTP_PROXY" }),
                    "durable attemptedItems contains ONLY item 1, not never-attempted item 2");
                Check(pend.GetProperty("planned").EnumerateObject().Any(p => p.Name == "HTTPS_PROXY"),
                    "planned map indeed still mentions item 2 (proves AttemptedItems is the gate, not Planned)");
            }

            // Simulate restart: new instance must have 0 env writes at startup.
            w.RecreateEngine();
            int opsBeforeStartupRead = w.Env.TotalMutations;
            Check(w.Engine.Refresh().NeedsRecovery, "restart sees pending recovery");
            Check(w.Env.TotalMutations == opsBeforeStartupRead, "startup recovery detection performs zero env writes");

            // Manual recovery after faults cleared:
            w.Env.FailOnWrite = null;
            w.Env.AfterMutate = null;
            int httpWritesBeforeRec = w.Env.WriteCountByName.GetValueOrDefault("HTTP_PROXY");
            int httpsWritesBeforeRec = w.Env.WriteCountByName.GetValueOrDefault("HTTPS_PROXY");
            int httpsDeletesBeforeRec = w.Env.DeleteCountByName.GetValueOrDefault("HTTPS_PROXY");

            var rec = w.Engine.RecoverPending();
            Check(rec.IsSuccess, "manual RecoverPending succeeds");
            Check(w.Env.Read("HTTP_PROXY") == EnvValue.Of("http://orig.first:111"), "item 1 (attempted) rolled back to original value");
            Check(w.Env.Read("HTTPS_PROXY") == EnvValue.Of(plannedTarget),
                "item 2 (never attempted, external target value) still EXISTS and is NOT deleted/restored");
            Check(w.Env.Read("ALL_PROXY") == EnvValue.Of("http://orig.all:333") && w.Env.Read("NO_PROXY") == EnvValue.Of("orig.np"),
                "items 3 and 4 untouched");
            Check(w.Env.WriteCountByName.GetValueOrDefault("HTTP_PROXY") == httpWritesBeforeRec + 1, "recovery wrote item 1 exactly once");
            Check(w.Env.WriteCountByName.GetValueOrDefault("HTTPS_PROXY") == httpsWritesBeforeRec &&
                w.Env.DeleteCountByName.GetValueOrDefault("HTTPS_PROXY") == httpsDeletesBeforeRec,
                "recovery issued zero writes and zero deletes to item 2");
            Check(!w.Engine.Refresh().NeedsRecovery, "pending journal cleared after successful recovery");
        }

        // Also: clean-journal write failure after partial abort -> durable AttemptedItems still gates recovery.
        using (var w = new World())
        {
            w.Env.Seed("HTTP_PROXY", EnvValue.Of("http://orig.h1:55"));
            w.Env.Seed("HTTPS_PROXY", EnvValue.Of("http://orig.h2:66"));
            var draft = BaseConfig();
            string targetHttps = draft.HttpUrl;
            bool inj = true;
            w.Env.AfterMutate = (name, val) =>
            {
                if (inj && name == "HTTP_PROXY") { inj = false; w.Env.Seed("HTTPS_PROXY", EnvValue.Of(targetHttps)); }
            };
            // Fail C2/clean-journal write (first state.json write whose pending is null after Phase A? Careful: rollback clean save is pending:null too;
            // we fail the rollback clean save ONCE, keeping durable Phase-A+item1 registration with AttemptedItems={HTTP_PROXY}).
            bool failCleanOnce = true;
            w.Files.FailOnWriteContent = (path, content, attempt) =>
            {
                if (!path.EndsWith("state.json") || !failCleanOnce) return null;
                using var doc = JsonDocument.Parse(content);
                if (doc.RootElement.TryGetProperty("pending", out var p) && p.ValueKind == JsonValueKind.Null)
                {
                    failCleanOnce = false;
                    return new IOException("clean journal write failed");
                }
                return null;
            };
            var r = w.Engine.Apply(draft);
            Check(r.Status == ApplyStatus.Failed && !r.IsSuccess, "abort with failed clean journal save leaves durable pending");
            Check(w.Engine.Refresh().NeedsRecovery, "NeedsRecovery true after clean journal save failure");
            // Item 1 was already rolled back by sync rollback (now == preBatch); item 2 never attempted and equals target.
            w.Env.FailOnWrite = null;
            var rec = w.Engine.RecoverPending();
            Check(rec.IsSuccess && rec.EnvMutations == 0, "recovery is idempotent for already-restored item 1 and does zero env writes");
            Check(w.Env.Read("HTTP_PROXY") == EnvValue.Of("http://orig.h1:55"), "item 1 still original");
            Check(w.Env.Read("HTTPS_PROXY") == EnvValue.Of(targetHttps), "item 2 external target value untouched by recovery");
            Check(!w.Engine.Refresh().NeedsRecovery, "pending cleaned after idempotent recovery");
        }

        // Tampered AttemptedItems naming an unplanned variable -> treated as corrupted journal, refused without writes.
        using (var w = new World())
        {
            w.Env.Seed("HTTP_PROXY", EnvValue.Of("http://orig:1"));
            bool fail = true;
            w.Env.FailOnWrite = (name, val) => fail && (name == "ALL_PROXY" || (name == "HTTP_PROXY" && val.Value == "http://orig:1"))
                ? new IOException("fail") : null;
            w.Engine.Apply(BaseConfig());
            fail = false;

            var node = JsonNode.Parse(File.ReadAllText(w.StatePath))!;
            node["pending"]!["attemptedItems"] = new JsonArray("NO_SUCH_VAR");
            File.WriteAllText(w.StatePath, node.ToJsonString());
            w.RecreateEngine();
            Check(w.Engine.Refresh().StateCorrupted, "unplanned entry in AttemptedItems rejected as corrupted journal");
            Check(w.Engine.RecoverPending().Status == ApplyStatus.CorruptedState, "RecoverPending refuses tampered AttemptedItems");
        }
    }
}
