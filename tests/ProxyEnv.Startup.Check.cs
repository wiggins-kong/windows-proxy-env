#!/usr/bin/env dotnet
#:property TargetFramework=net10.0-windows10.0.19041.0
#:include ../src/ProxyEnv.App/Core/EnvPrimitives.cs
#:include ../src/ProxyEnv.App/Core/PlatformAdapters.cs
#:include ../src/ProxyEnv.App/Core/StartupRegistration.cs
using Microsoft.Win32;
using ProxyEnv;
using System;
using System.Collections.Generic;
using System.Globalization;
using System.IO;
using System.Linq;
using System.Text;

return StartupChecks.RunAll();

internal static class StartupChecks
{
    private const string ProductionRunKey = @"Software\Microsoft\Windows\CurrentVersion\Run";
    private const string ValueName = "ProxyEnv2";
    private const string LeakSentinel = "SecretSentinel98765";
    private static int passed;

    public static int RunAll()
    {
        Console.OutputEncoding = Encoding.UTF8;
        string[] realRunBefore = SnapshotKey(ProductionRunKey);
        string[] realEnvBefore = SnapshotKey("Environment");

        string guid = Guid.NewGuid().ToString("N");
        string instanceId = "StartupCheck." + guid;
        string rootSubKey = AppRuntimeOptions.IsolatedKeyPrefix + instanceId;
        string envSubKey = rootSubKey + @"\Environment";
        string runSubKey = rootSubKey + @"\Run";
        string isoTempRoot = Path.Combine(Path.GetTempPath(), AppRuntimeOptions.IsolatedRootFolderName);
        string dataDir = Path.Combine(isoTempRoot, "StartupRun-" + guid);

        string nestedInstance = "StartupNested." + guid;
        string nestedRootKey = AppRuntimeOptions.IsolatedKeyPrefix + nestedInstance;
        string nestedEnvKey = nestedRootKey + @"\Env\CustomData";
        string nestedRunKey = nestedRootKey + @"\Run";
        string nestedDataDir = Path.Combine(isoTempRoot, "StartupNest-" + guid);

        var createdKeys = new List<string> { rootSubKey, nestedRootKey };
        var createdDirs = new List<string> { dataDir, nestedDataDir };

        string fakeExeA = Path.Combine(Path.GetTempPath(), "Fake ZIP " + LeakSentinel + " " + guid,
            "Old & 100% Folder", "ProxyEnv2 Portable 测试.exe");
        string fakeExeB = Path.Combine(Path.GetTempPath(), "Relocated ZIP " + guid,
            "New Folder (Moved)", "ProxyEnv2 Moved.exe");
        string expectedCmdA = "\"" + fakeExeA + "\" --startup";
        string expectedCmdB = "\"" + fakeExeB + "\" --startup";

        try
        {
            Directory.CreateDirectory(dataDir);
            Directory.CreateDirectory(nestedDataDir);
            var options = AppRuntimeOptions.Resolve(dataDir, envSubKey);
            Check(options.ConfigurationError == null && options.IsIsolated && options.EnvSubKey == envSubKey,
                "AppRuntimeOptions.Resolve produced valid isolated options");
            var prodOptions = AppRuntimeOptions.Resolve(null, null);
            Check(prodOptions.ConfigurationError == null && !prodOptions.IsIsolated && prodOptions.EnvSubKey == "Environment",
                "production options resolved");

            using (var envKey = Registry.CurrentUser.CreateSubKey(envSubKey, true)!)
            {
                envKey.SetValue("PATH", @"C:\SentinelEnvPath", RegistryValueKind.String);
                envKey.SetValue("HTTP_PROXY", "http://127.0.0.1:9", RegistryValueKind.String);
            }
            string[] envKeyBefore = SnapshotKey(envSubKey);

            Run("1. Constructor and default-off read are zero-write", () =>
            {
                var reg = new StartupRegistration(options, fakeExeA);
                Check(!reg.ReadEnabled(), "default off");
                using var rk = Registry.CurrentUser.OpenSubKey(runSubKey, false);
                Check(rk == null, "neither construction nor ReadEnabled creates isolated Run subkey");
                Check(SnapshotKey(envSubKey).SequenceEqual(envKeyBefore), "Environment data values untouched");
                reg.SetEnabled(false);
                using var rkAfter = Registry.CurrentUser.OpenSubKey(runSubKey, false);
                Check(rkAfter == null, "SetEnabled(false) on missing key does not create key");
            });

            Run("2. Explicit enable writes exact quoted REG_SZ and keeps legacy/other names", () =>
            {
                using (var rk = Registry.CurrentUser.CreateSubKey(runSubKey, true)!)
                {
                    rk.SetValue("ProxyEnv", @"""C:\Legacy\ProxyEnv.exe"" --legacy", RegistryValueKind.String);
                    rk.SetValue("OtherApp", "other-value", RegistryValueKind.String);
                    rk.SetValue("", "default-value-sentinel", RegistryValueKind.String);
                }
                var reg = new StartupRegistration(options, fakeExeA);
                reg.SetEnabled(true);
                Check(reg.ReadEnabled(), "ReadEnabled true after enable");
                using var read = Registry.CurrentUser.OpenSubKey(runSubKey, false)!;
                Check(Equals(read.GetValue(ValueName, null, RegistryValueOptions.DoNotExpandEnvironmentNames), expectedCmdA),
                    "exact quoted exe + space + --startup, unexpanded literal (spaces, &, %, CJK)");
                Check(read.GetValueKind(ValueName) == RegistryValueKind.String, "value kind REG_SZ");
                Check(read.GetValueNames().Count(n => n.Equals(ValueName, StringComparison.OrdinalIgnoreCase)) == 1,
                    "single ProxyEnv2 value (case-insensitive)");
                Check(Equals(read.GetValue("ProxyEnv"), @"""C:\Legacy\ProxyEnv.exe"" --legacy"), "legacy ProxyEnv untouched on enable");
                Check(Equals(read.GetValue("OtherApp"), "other-value"), "unrelated Run value untouched");
                Check(Equals(read.GetValue("", null, RegistryValueOptions.DoNotExpandEnvironmentNames), "default-value-sentinel"),
                    "unnamed default value untouched");
                Check(SnapshotKey(envSubKey).SequenceEqual(envKeyBefore), "Environment key still untouched");
                using var nestedInEnv = Registry.CurrentUser.OpenSubKey(envSubKey + @"\Run", false);
                Check(nestedInEnv == null, "no Run subkey nested under Environment data key");
            });

            Run("3. ReadEnabled is read-only and never auto-heals stale path or writes non-strings", () =>
            {
                string stale = @"""C:\Old Moved Place\ProxyEnv2.exe"" --startup";
                using (var w = Registry.CurrentUser.OpenSubKey(runSubKey, true)!)
                    w.SetValue(ValueName, stale, RegistryValueKind.String);
                var reg = new StartupRegistration(options, fakeExeB);
                Check(reg.ReadEnabled(), "existing ProxyEnv2 string registration reads enabled");
                Check(reg.ReadEnabled(), "repeat read still true");
                using (var r = Registry.CurrentUser.OpenSubKey(runSubKey, false)!)
                    Check(Equals(r.GetValue(ValueName), stale), "ReadEnabled did not rewrite stale command");

                using (var w = Registry.CurrentUser.OpenSubKey(runSubKey, true)!)
                    w.SetValue(ValueName, 123, RegistryValueKind.DWord);
                Check(!reg.ReadEnabled(), "non-string ProxyEnv2 value does not read as enabled");
                using (var r = Registry.CurrentUser.OpenSubKey(runSubKey, false)!)
                    Check(r.GetValueKind(ValueName) == RegistryValueKind.DWord && Equals(r.GetValue(ValueName), 123),
                        "ReadEnabled left non-string value untouched");
                reg.SetEnabled(true); // restore valid baseline
            });

            Run("4. Moved ZIP path is rewritten only on explicit enable", () =>
            {
                new StartupRegistration(options, fakeExeA).SetEnabled(true);
                var moved = new StartupRegistration(options, fakeExeB);
                Check(moved.ReadEnabled(), "registration appears enabled from old location");
                using (var r = Registry.CurrentUser.OpenSubKey(runSubKey, false)!)
                    Check(Equals(r.GetValue(ValueName), expectedCmdA), "construct + read for new location does not auto-write");
                moved.SetEnabled(true);
                using (var r = Registry.CurrentUser.OpenSubKey(runSubKey, false)!)
                    Check(Equals(r.GetValue(ValueName), expectedCmdB), "explicit SetEnabled(true) rewrites current exe path");
                Check(moved.ReadEnabled(), "enabled after move refresh");
            });

            Run("5. Disable deletes only ProxyEnv2, never legacy/other values or Run key", () =>
            {
                var reg = new StartupRegistration(options, fakeExeB);
                reg.SetEnabled(false);
                Check(!reg.ReadEnabled(), "disabled after SetEnabled(false)");
                using (var r = Registry.CurrentUser.OpenSubKey(runSubKey, false)!)
                {
                    Check(r.GetValue(ValueName, null, RegistryValueOptions.DoNotExpandEnvironmentNames) == null &&
                          !r.GetValueNames().Any(n => n.Equals(ValueName, StringComparison.OrdinalIgnoreCase)),
                        "ProxyEnv2 value removed");
                    Check(Equals(r.GetValue("ProxyEnv"), @"""C:\Legacy\ProxyEnv.exe"" --legacy"), "legacy ProxyEnv untouched on disable");
                    Check(Equals(r.GetValue("OtherApp"), "other-value"), "unrelated Run value untouched on disable");
                    Check(Equals(r.GetValue("", null, RegistryValueOptions.DoNotExpandEnvironmentNames), "default-value-sentinel"),
                        "default value still present");
                }
                reg.SetEnabled(false);
                Check(!reg.ReadEnabled(), "repeated disable idempotent");
            });

            Run("6. Different isolated instances and Environment subkeys stay separate", () =>
            {
                var first = new StartupRegistration(options, fakeExeA);
                first.SetEnabled(true);
                string secondInstance = "StartupOther." + guid;
                string secondRoot = AppRuntimeOptions.IsolatedKeyPrefix + secondInstance;
                string secondEnv = secondRoot + @"\Environment";
                string secondDir = Path.Combine(isoTempRoot, "StartupOtherDir-" + guid);
                createdKeys.Add(secondRoot);
                createdDirs.Add(secondDir);
                Directory.CreateDirectory(secondDir);
                var otherOpt = AppRuntimeOptions.Resolve(secondDir, secondEnv);
                Check(otherOpt.ConfigurationError == null, "second instance options valid");
                var other = new StartupRegistration(otherOpt, fakeExeA);
                Check(!other.ReadEnabled(), "other instance defaults off and unaffected");
                using (var k = Registry.CurrentUser.OpenSubKey(secondRoot + @"\Run", false))
                    Check(k == null, "other instance Run subkey not created by first instance write");

                var nestedOpt = AppRuntimeOptions.Resolve(nestedDataDir, nestedEnvKey);
                Check(nestedOpt.ConfigurationError == null, "nested env subkey options still valid per Resolve");
                var nested = new StartupRegistration(nestedOpt, fakeExeA);
                nested.SetEnabled(true);
                using (var nr = Registry.CurrentUser.OpenSubKey(nestedRunKey, false)!)
                    Check(Equals(nr.GetValue(ValueName), expectedCmdA), "derived under instance root, sibling of nested env data");
                using (var nk = Registry.CurrentUser.OpenSubKey(nestedEnvKey, false))
                    Check(nk == null, "nested EnvSubKey itself never created or written by startup registration");
            });

            Run("7. Invalid isolation options lock every write with zero registry I/O", () =>
            {
                AppRuntimeOptions[] invalidOptions =
                [
                    AppRuntimeOptions.Resolve(dataDir, null),
                    AppRuntimeOptions.Resolve(null, envSubKey),
                    AppRuntimeOptions.Resolve(dataDir, "Environment"),
                    AppRuntimeOptions.Resolve(dataDir, @"Software\Other\Nope"),
                    new AppRuntimeOptions(dataDir, "Environment", true, null),
                    new AppRuntimeOptions(dataDir, envSubKey, false, null),
                    new AppRuntimeOptions(dataDir, envSubKey, false, "forced error"),
                    new AppRuntimeOptions(dataDir, rootSubKey + @"\Run", true, null) // would overlap derived Run key
                ];
                string[] runBeforeInvalid = SnapshotKey(runSubKey);
                foreach (var bad in invalidOptions)
                {
                    foreach (string? exe in new string?[] { fakeExeA, Environment.ProcessPath })
                    {
                        var reg = new StartupRegistration(bad, exe);
                        Check(!reg.ReadEnabled(), "invalid options ReadEnabled returns false without touching registry");
                        ExpectCleanRefusal(() => reg.SetEnabled(true), "invalid options enable refused", LeakSentinel);
                        ExpectCleanRefusal(() => reg.SetEnabled(false), "invalid options disable refused", LeakSentinel);
                    }
                }
                Check(SnapshotKey(runSubKey).SequenceEqual(runBeforeInvalid), "invalid options left isolated Run key untouched");
                using var invalidEnv = Registry.CurrentUser.OpenSubKey(AppRuntimeOptions.IsolatedKeyPrefix + @"InvalidConfig\Environment", false);
                Check(invalidEnv == null, "InvalidConfig registry Environment key never created");
            });

            Run("8. Bad/quote-injection/relative/host exe paths refused without writes", () =>
            {
                string hostDir = Environment.GetFolderPath(Environment.SpecialFolder.System);
                string?[] badPaths =
                [
                    null, "", "   ", "ProxyEnv2.exe", @"C:relative.exe", @"relative\fake.exe",
                    @"C:\FakeFolder\", @"C:\FakeFolder\script.bat", @"C:\FakeFolder\proxy.dll", ".exe",
                    @"C:\" + LeakSentinel + @"\evil.exe"" --startup & calc.exe",
                    @"C:\" + LeakSentinel + @"\evil""quoted.exe",
                    @"C:\" + LeakSentinel + "\newline\r\n.exe",
                    @"C:\" + LeakSentinel + @"\wild*card.exe",
                    Path.Combine(hostDir, "dotnet.exe"),
                    Path.Combine(hostDir, "testhost.exe"),
                    Path.Combine(hostDir, "vstest.console.exe"),
                    Path.Combine(hostDir, "powershell.exe")
                ];

                // Isolated target: both true and false writes must be refused and baseline preserved.
                string[] isolatedRunBefore = SnapshotKey(runSubKey);
                foreach (string? badPath in badPaths)
                {
                    var reg = new StartupRegistration(options, badPath);
                    reg.ReadEnabled(); // read-only even when exe path invalid
                    ExpectCleanRefusal(() => reg.SetEnabled(true), "bad isolated enable refused: " + DescribeInput(badPath), LeakSentinel);
                    ExpectCleanRefusal(() => reg.SetEnabled(false), "bad isolated disable refused: " + DescribeInput(badPath), LeakSentinel);
                    Check(SnapshotKey(runSubKey).SequenceEqual(isolatedRunBefore), "refused isolated write left Run key unchanged");
                }

                // Production options with fake/non-current exe or test host must never write real Run.
                var prodFake = new StartupRegistration(prodOptions, fakeExeA);
                prodFake.ReadEnabled(); // strictly read-only on real Run
                ExpectCleanRefusal(() => prodFake.SetEnabled(true), "production refuses non-current fake exe enable", LeakSentinel);
                ExpectCleanRefusal(() => prodFake.SetEnabled(false), "production refuses non-current fake exe disable", LeakSentinel);
                AssertRealSnapshotsUnchanged(realRunBefore, realEnvBefore, "after production fake exe refusals");

                string actualHost = Path.Combine(hostDir, "dotnet.exe");
                var prodHost = new StartupRegistration(prodOptions, actualHost);
                ExpectCleanRefusal(() => prodHost.SetEnabled(true), "production refuses dotnet.exe host enable", hostDir);
                ExpectCleanRefusal(() => prodHost.SetEnabled(false), "production refuses dotnet.exe host disable", hostDir);

                // Never call SetEnabled on production with a real non-host ProcessPath: self-check must not write real Run.
                string? processPath = Environment.ProcessPath;
                if (processPath != null && Path.GetFileName(processPath).Equals("dotnet.exe", StringComparison.OrdinalIgnoreCase))
                {
                    var currentTestHost = new StartupRegistration(prodOptions, processPath);
                    ExpectCleanRefusal(() => currentTestHost.SetEnabled(true), "current dotnet test host cannot enable real Run", hostDir);
                    ExpectCleanRefusal(() => currentTestHost.SetEnabled(false), "current dotnet test host cannot disable real Run", hostDir);
                }
            });

            Run("9. Windows 260-char Run limit: 260 ok, 261 enable zero-write, disable still cleans", () =>
            {
                string exe260 = MakeExeForCommandLength(260, "Limit260");
                string exe261 = MakeExeForCommandLength(261, "Limit261" + LeakSentinel);
                string cmd260 = "\"" + exe260 + "\" --startup";
                string cmd261 = "\"" + exe261 + "\" --startup";
                Check(cmd260.Length == 260 && cmd261.Length == 261 &&
                      Path.GetFullPath(exe260) == exe260 && Path.GetFullPath(exe261) == exe261,
                    "boundary fixtures produce exact 260 and 261 command lengths");
                Check(!File.Exists(exe260) && !File.Exists(exe261), "fake exe paths need not exist on disk");

                new StartupRegistration(options, fakeExeA).SetEnabled(false);
                string[] othersOnlyBefore = SnapshotKey(runSubKey); // ProxyEnv2 absent here

                var atLimit = new StartupRegistration(options, exe260);
                Check(!atLimit.ReadEnabled(), "off before 260-char boundary enable");
                atLimit.SetEnabled(true);
                Check(atLimit.ReadEnabled(), "exact 260-char command allowed and reads enabled");
                using (var r = Registry.CurrentUser.OpenSubKey(runSubKey, false)!)
                {
                    Check(Equals(r.GetValue(ValueName, null, RegistryValueOptions.DoNotExpandEnvironmentNames), cmd260),
                        "stored 260-char command exact");
                    Check(r.GetValueKind(ValueName) == RegistryValueKind.String, "260-char command stored as REG_SZ");
                }

                var overLimit = new StartupRegistration(options, exe261);
                Check(overLimit.ReadEnabled(), "read still allowed while current exe path is over limit");
                string[] beforeOver = SnapshotKey(runSubKey);
                ExpectCleanRefusal(() => overLimit.SetEnabled(true), "261-char enable refused with zero write", LeakSentinel, "260");
                Check(SnapshotKey(runSubKey).SequenceEqual(beforeOver),
                    "over-limit enable left existing 260-char entry and all other values untouched");

                overLimit.SetEnabled(false);
                Check(!overLimit.ReadEnabled(), "over-limit current exe can still explicitly disable");
                Check(SnapshotKey(runSubKey).SequenceEqual(othersOnlyBefore),
                    "disable removed only ProxyEnv2 and preserved legacy/other values");

                // Simulate a >260 entry left by an older build: enable must not overwrite it, disable must clean it.
                using (var w = Registry.CurrentUser.OpenSubKey(runSubKey, true)!)
                    w.SetValue(ValueName, cmd261, RegistryValueKind.String);
                Check(overLimit.ReadEnabled(), "pre-existing over-length entry reads enabled before cleanup");
                ExpectCleanRefusal(() => overLimit.SetEnabled(true), "re-enable over-length path refused", LeakSentinel, "260");
                using (var r = Registry.CurrentUser.OpenSubKey(runSubKey, false)!)
                    Check(Equals(r.GetValue(ValueName), cmd261), "refused over-limit re-enable did not touch existing entry");
                overLimit.SetEnabled(false);
                Check(SnapshotKey(runSubKey).SequenceEqual(othersOnlyBefore),
                    "explicit disable cleaned pre-existing over-length entry");

                // Length relaxation on disable never relaxes other path/host restrictions.
                string longHost = MakeExeForCommandLength(270, "Host" + LeakSentinel, "dotnet.exe");
                var longHostReg = new StartupRegistration(options, longHost);
                ExpectCleanRefusal(() => longHostReg.SetEnabled(true), "long dotnet host enable refused", LeakSentinel);
                ExpectCleanRefusal(() => longHostReg.SetEnabled(false), "long dotnet host disable still refused", LeakSentinel);
                Check(SnapshotKey(runSubKey).SequenceEqual(othersOnlyBefore), "long invalid host attempts caused zero Run writes");
            });

            AssertRealSnapshotsUnchanged(realRunBefore, realEnvBefore, "before fixture cleanup");
        }
        finally
        {
            foreach (string keyPath in createdKeys)
            {
                try { Registry.CurrentUser.DeleteSubKeyTree(keyPath, false); } catch { }
            }
            foreach (string dir in createdDirs)
            {
                try
                {
                    string full = Path.GetFullPath(dir);
                    if (full.StartsWith(Path.GetFullPath(isoTempRoot) + Path.DirectorySeparatorChar, StringComparison.OrdinalIgnoreCase) &&
                        Directory.Exists(full))
                        Directory.Delete(full, true);
                }
                catch { }
            }
        }

        Run("10. Cleanup complete and real HKCU Run / Environment unchanged", () =>
        {
            foreach (string keyPath in createdKeys)
                using (var k = Registry.CurrentUser.OpenSubKey(keyPath, false))
                    Check(k == null, "isolated fixture key removed: " + keyPath);
            foreach (string dir in createdDirs)
                Check(!Directory.Exists(dir), "isolated fixture temp dir removed: " + Path.GetFileName(dir));
            AssertRealSnapshotsUnchanged(realRunBefore, realEnvBefore, "final real HKCU check");
        });

        Console.WriteLine($"All {passed} StartupRegistration checks passed; real HKCU\\Run and HKCU\\Environment unchanged.");
        return 0;
    }

    private static string MakeExeForCommandLength(int commandLength, string marker, string fileName = "ProxyEnv2.exe")
    {
        string root = Path.GetTempPath(); // ends with '\'
        string segmentPrefix = marker + "-";
        // exe length = root + segmentPrefix + filler + '\' + fileName; command adds '"', '"', space, "--startup" (= 12 chars).
        int fillerCount = commandLength - 12 - root.Length - segmentPrefix.Length - 1 - fileName.Length;
        if (fillerCount < 1) throw new ArgumentOutOfRangeException(nameof(commandLength));
        return root + segmentPrefix + new string('a', fillerCount) + "\\" + fileName;
    }

    private static string DescribeInput(string? value) =>
        value == null ? "<null>" : value.Length == 0 ? "<empty>" : $"len={value.Length}";

    private static void AssertRealSnapshotsUnchanged(string[] runBefore, string[] envBefore, string context)
    {
        Check(SnapshotKey(ProductionRunKey).SequenceEqual(runBefore), context + ": real HKCU Run values/kinds unchanged (incl legacy ProxyEnv)");
        Check(SnapshotKey("Environment").SequenceEqual(envBefore), context + ": real HKCU Environment unchanged");
    }

    private static void Run(string name, Action test)
    {
        test();
        passed++;
        Console.WriteLine("[PASS] " + name);
    }

    private static void Check(bool condition, string scenario)
    {
        if (!condition) throw new Exception("Assertion failed: " + scenario);
    }

    private static void ExpectCleanRefusal(Action action, string scenario, string forbiddenToken, string? requiredText = null)
    {
        try
        {
            action();
        }
        catch (InvalidOperationException ex)
        {
            Check(!string.IsNullOrWhiteSpace(ex.Message), scenario + ": non-empty friendly message");
            if (requiredText != null)
                Check(ex.Message.Contains(requiredText, StringComparison.Ordinal), scenario + ": message includes actionable detail");
            Check(!ex.Message.Contains(forbiddenToken, StringComparison.Ordinal), scenario + ": message omits sensitive/path input");
            Check(!ex.Message.Contains("ProxyEnv2.IsolatedTests", StringComparison.Ordinal) &&
                  !ex.Message.Contains("HKEY_", StringComparison.OrdinalIgnoreCase) &&
                  !ex.Message.Contains("UnauthorizedAccessException", StringComparison.OrdinalIgnoreCase) &&
                  !ex.Message.Contains("System.", StringComparison.Ordinal),
                scenario + ": message contains no raw exception or registry detail");
            return;
        }
        throw new Exception("Assertion failed (expected InvalidOperationException): " + scenario);
    }

    private static string[] SnapshotKey(string subKeyPath)
    {
        using var key = Registry.CurrentUser.OpenSubKey(subKeyPath, false);
        if (key == null) return ["<MISSING>"];
        var items = new List<string>();
        foreach (string name in key.GetValueNames())
        {
            RegistryValueKind kind = key.GetValueKind(name);
            object sentinel = new();
            object? value = key.GetValue(name, sentinel, RegistryValueOptions.DoNotExpandEnvironmentNames);
            string raw = ReferenceEquals(value, sentinel) || value == null ? "<null>" : value switch
            {
                string s => s,
                byte[] b => Convert.ToHexString(b),
                string[] arr => string.Join("\u001f", arr),
                IFormattable f => f.ToString(null, CultureInfo.InvariantCulture),
                _ => value.ToString() ?? ""
            };
            items.Add(name + "\0" + (int)kind + "\0" + raw);
        }
        items.Sort(StringComparer.Ordinal);
        return items.ToArray();
    }
}
