//! Cross-language C# <-> Rust end-to-end compatibility tests (real DPAPI, real PhysicalFileStore,
//! real RegistryEnvironmentStore on an isolated HKCU subkey and isolated TEMP data directory).
//! Uses a temporary C# oracle program in `<TEMP>\ProxyEnv2.IsolatedTests\csharp-oracle-<unique>\Oracle.cs`
//! invoked via `dotnet run --file <abs> -- <mode> ...` with hidden windows, timeouts, process-tree kill,
//! and RAII cleanup that touches ONLY its own instance subtree. Never `#[ignore]`.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use proxyenv_core::{
    AppRuntimeOptions, ApplyStatus, ConflictItem, ConflictMode, ConflictToken, DpapiProtector, Endpoint,
    EngineOptions, EnvironmentStore, EnvValue, EnvValueKind, FileStore, LockedEnvironmentStore,
    NullEnvironmentBroadcaster, PhysicalFileStore, Protector, ProxyConfig, ProxyEngine,
    RegistryEnvironmentStore,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use std::io;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegEnumValueW, RegOpenKeyExW, RegQueryValueExW,
    RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE,
    REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const ORACLE_CS_TEMPLATE: &str = r#"#!/usr/bin/env dotnet
#:property TargetFramework=net10.0-windows10.0.19041.0
#:include __INCLUDE_PROXYCONFIG__
#:include __INCLUDE_ENVPRIMITIVES__
#:include __INCLUDE_PLATFORMADAPTERS__
#:include __INCLUDE_PROXYENGINE__
using Microsoft.Win32;
using ProxyEnv;
using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Text;
using System.Text.Json;
using System.Text.Json.Nodes;
using System.Threading;

Console.OutputEncoding = new UTF8Encoding(false);

static int Int(JsonObject o, string k, int def = 0) =>
    o[k] is JsonValue v && v.TryGetValue<int>(out var x) ? x : def;
static bool Bool(JsonObject o, string k, bool def = false) =>
    o[k] is JsonValue v && v.TryGetValue<bool>(out var x) ? x : def;
static string Str(JsonObject o, string k) =>
    o[k] is JsonValue v && v.TryGetValue<string>(out var x) ? x : "";
static string? OptStr(JsonObject o, string k) =>
    o[k] is JsonValue v && v.TryGetValue<string>(out var x) ? x : null;

static ProxyConfig BuildConfig(JsonObject c) => new(
    Bool(c, "enabled"),
    Bool(c, "http"),
    new Endpoint(Str(c, "httpHost"), Str(c, "httpPort")),
    Bool(c, "socks"),
    Str(c, "scheme"),
    Bool(c, "reuse"),
    new Endpoint(Str(c, "socksHost"), Str(c, "socksPort")),
    Str(c, "bypass"),
    Bool(c, "auth"),
    Str(c, "username"),
    Str(c, "password"),
    Str(c, "theme"));

static JsonObject ConfigJson(ProxyConfig c) => new()
{
    ["enabled"] = c.Enabled,
    ["http"] = c.Http,
    ["httpHost"] = c.HttpAddress.Host,
    ["httpPort"] = c.HttpAddress.Port,
    ["socks"] = c.Socks,
    ["scheme"] = c.Scheme,
    ["reuse"] = c.Reuse,
    ["socksHost"] = c.SocksAddress.Host,
    ["socksPort"] = c.SocksAddress.Port,
    ["bypass"] = c.Bypass,
    ["auth"] = c.Auth,
    ["username"] = c.Username,
    ["password"] = c.Password,
    ["theme"] = c.Theme,
};

static JsonObject TokenJson(ConflictToken? t)
{
    var arr = new JsonArray();
    if (t != null)
    {
        foreach (var i in t.Items)
        {
            arr.Add(new JsonObject
            {
                ["name"] = i.Name,
                ["exists"] = i.ExpectedCurrent.Exists,
                ["value"] = i.ExpectedCurrent.Value,
                ["kind"] = (int)i.ExpectedCurrent.Kind,
                ["otherKind"] = i.ExpectedCurrent.OtherKind,
            });
        }
    }
    return new JsonObject { ["items"] = arr };
}

static ConflictToken? ParseToken(JsonNode? n)
{
    if (n is not JsonObject o || o["items"] is not JsonArray arr) return null;
    var items = new List<ConflictItem>();
    foreach (var el in arr)
    {
        if (el is not JsonObject io) continue;
        items.Add(new ConflictItem(
            Str(io, "name"),
            new EnvValue(Bool(io, "exists"), Str(io, "value"), (EnvValueKind)Int(io, "kind"), OptStr(io, "otherKind"))));
    }
    return new ConflictToken(items);
}

static ProxyEngine MakeEngine(string dataDir, string envSubKey, long? lockTimeoutMs)
{
    EngineOptions? opts = lockTimeoutMs.HasValue
        ? new EngineOptions(TimeSpan.FromMilliseconds(lockTimeoutMs.Value))
        : null;
    return new ProxyEngine(
        new RegistryEnvironmentStore(envSubKey),
        new NullEnvironmentBroadcaster(),
        new DpapiProtector(),
        new PhysicalFileStore(),
        dataDir,
        envSubKey,
        opts);
}

try
{
    string mode = args.Length > 0 ? args[0] : "";

    if (mode == "warmup")
    {
        Console.WriteLine("{\"ok\":true}");
        return 0;
    }

    if (mode == "hold_mutex")
    {
        // args: mutexName holdMs readyFile doneFile
        string mutexName = args[1];
        int holdMs = int.Parse(args[2], System.Globalization.CultureInfo.InvariantCulture);
        string readyFile = args[3];
        string doneFile = args[4];
        using var m = new Mutex(false, mutexName);
        m.WaitOne();
        try
        {
            File.WriteAllText(readyFile, "ready");
            Thread.Sleep(holdMs);
        }
        finally
        {
            m.ReleaseMutex();
        }
        File.WriteAllText(doneFile, "done");
        Console.WriteLine("{\"ok\":true}");
        return 0;
    }

    string jobPath = args[1];
    var job = JsonNode.Parse(File.ReadAllText(jobPath, Encoding.UTF8))!.AsObject();
    string dataDir = Str(job, "dataDir");
    string envSubKey = Str(job, "envSubKey");
    long? lockTimeout = job["lockTimeoutMs"] is JsonValue lt && lt.TryGetValue<long>(out var ltv) ? ltv : null;

    if (mode == "run_seq")
    {
        var seqEnv = new SeqEnvStore(envSubKey);
        using var seqEngine = new ProxyEngine(
            seqEnv, new NullEnvironmentBroadcaster(), new DetProtector(), new PhysicalFileStore(),
            dataDir, envSubKey);
        var directEnv = new RegistryEnvironmentStore(envSubKey);
        var results = new JsonArray();
        foreach (var node in job["ops"]!.AsArray())
        {
            var op = (JsonObject)node!;
            string kind = Str(op, "op");
            seqEnv.FailWriteName = null;
            seqEnv.FailDeleteName = null;

            string? statusName = null;
            string? message = null;
            int envMut = 0;
            bool rolledBack = false;
            var varsArr = new JsonArray();
            bool? viewOwned = null;
            bool? viewStateCorrupted = null;
            bool? viewConfigCorrupted = null;

            if (kind == "apply")
            {
                var cfg = BuildConfig(op["config"]!.AsObject());
                var cm = Str(op, "conflictMode") switch
                {
                    "Overwrite" => ConflictMode.Overwrite,
                    "KeepExternal" => ConflictMode.KeepExternal,
                    _ => ConflictMode.Fail,
                };
                ApplyResult r;
                if (Bool(op, "confirmByFail"))
                {
                    var p = seqEngine.Apply(cfg, ConflictMode.Fail, false, false, null);
                    seqEnv.FailWriteName = OptStr(op, "failWrite");
                    seqEnv.FailDeleteName = OptStr(op, "failDelete");
                    r = seqEngine.Apply(cfg, cm, false, false, p.Token);
                }
                else
                {
                    seqEnv.FailWriteName = OptStr(op, "failWrite");
                    seqEnv.FailDeleteName = OptStr(op, "failDelete");
                    r = seqEngine.Apply(cfg, cm, false, false, null);
                }
                seqEnv.FailWriteName = null;
                seqEnv.FailDeleteName = null;
                statusName = r.Status.ToString();
                message = r.Message;
                envMut = r.EnvMutations;
                rolledBack = r.RolledBack;
                foreach (var v in r.Variables) varsArr.Add(JsonValue.Create(v));
            }
            else if (kind == "recover")
            {
                seqEnv.FailWriteName = OptStr(op, "failWrite");
                seqEnv.FailDeleteName = OptStr(op, "failDelete");
                var r = seqEngine.RecoverPending();
                seqEnv.FailWriteName = null;
                seqEnv.FailDeleteName = null;
                statusName = r.Status.ToString();
                message = r.Message;
                envMut = r.EnvMutations;
                rolledBack = r.RolledBack;
                foreach (var v in r.Variables) varsArr.Add(JsonValue.Create(v));
            }
            else if (kind == "seedEnv")
            {
                string name = Str(op, "name");
                if (Str(op, "action") == "del") directEnv.Delete(name);
                else directEnv.Write(name, Str(op, "value"), Int(op, "expand") == 1 ? EnvValueKind.ExpandString : EnvValueKind.String);
            }
            else if (kind == "refresh")
            {
                ProxyConfig? d = op["config"] is JsonObject cd ? BuildConfig(cd) : null;
                var v = seqEngine.Refresh(d);
                viewOwned = v.Owned;
                viewStateCorrupted = v.StateCorrupted;
                viewConfigCorrupted = v.ConfigCorrupted;
            }

            string cp = Path.Combine(dataDir, "config.json");
            string sp = Path.Combine(dataDir, "state.json");
            var envObj = new JsonObject();
            foreach (string n in new[] { "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY" })
            {
                var ev = directEnv.Read(n);
                envObj[n] = new JsonObject
                {
                    ["exists"] = ev.Exists,
                    ["value"] = ev.Value,
                    ["kind"] = (int)ev.Kind,
                    ["otherKind"] = ev.OtherKind,
                };
            }

            results.Add(new JsonObject
            {
                ["configB64"] = File.Exists(cp) ? Convert.ToBase64String(File.ReadAllBytes(cp)) : null,
                ["stateB64"] = File.Exists(sp) ? Convert.ToBase64String(File.ReadAllBytes(sp)) : null,
                ["status"] = statusName,
                ["message"] = message,
                ["envMutations"] = envMut,
                ["rolledBack"] = rolledBack,
                ["variables"] = varsArr,
                ["viewOwned"] = viewOwned.HasValue ? (JsonNode?)JsonValue.Create(viewOwned.Value) : null,
                ["viewStateCorrupted"] = viewStateCorrupted.HasValue ? (JsonNode?)JsonValue.Create(viewStateCorrupted.Value) : null,
                ["viewConfigCorrupted"] = viewConfigCorrupted.HasValue ? (JsonNode?)JsonValue.Create(viewConfigCorrupted.Value) : null,
                ["env"] = envObj,
            });
        }
        Console.WriteLine(new JsonObject { ["steps"] = results }.ToJsonString());
        return 0;
    }

    if (mode == "json_matrix")
    {
        string workDir = job["workDir"]!.GetValue<string>();
        string stDir = Path.Combine(workDir, "st");
        string cfgDir = Path.Combine(workDir, "cfg");
        Directory.CreateDirectory(stDir);
        Directory.CreateDirectory(cfgDir);
        var dp = new DpapiProtector();
        var res = new JsonArray();
        foreach (var n in job["samples"]!.AsArray())
        {
            var s = (JsonObject)n!;
            string kind = Str(s, "kind");
            string json = Str(s, "json");
            if (kind == "state")
            {
                File.WriteAllText(Path.Combine(stDir, "state.json"), json, new UTF8Encoding(false));
                using var e = new ProxyEngine(new LockedEnvironmentStore(), new NullEnvironmentBroadcaster(), dp, new PhysicalFileStore(), stDir);
                var v = e.Refresh();
                res.Add(new JsonObject { ["corrupted"] = v.StateCorrupted, ["revision"] = v.Revision });
            }
            else if (kind == "config")
            {
                File.WriteAllText(Path.Combine(cfgDir, "config.json"), json, new UTF8Encoding(false));
                using var e = new ProxyEngine(new LockedEnvironmentStore(), new NullEnvironmentBroadcaster(), dp, new PhysicalFileStore(), cfgDir);
                var v = e.Refresh();
                res.Add(new JsonObject
                {
                    ["corrupted"] = v.ConfigCorrupted,
                    ["hasSavedConfig"] = v.HasSavedConfig,
                    ["hostUtf16Len"] = v.SavedConfig.HttpAddress.Host.Length,
                });
            }
            else
            {
                long qrev = 0;
                try
                {
                    using var doc = JsonDocument.Parse(json);
                    if (doc.RootElement.TryGetProperty("revision", out var el) && el.TryGetInt64(out long rev) && rev >= 0)
                        qrev = rev;
                }
                catch { qrev = 0; }
                res.Add(new JsonObject { ["revision"] = qrev });
            }
        }
        Console.WriteLine(new JsonObject { ["results"] = res }.ToJsonString());
        return 0;
    }

    if (mode == "crash_before_move_exit")
    {
        // Job field foreignBakContent supplies the foreign .bak payload written right before Exit(43).
        string foreignBakContent = job["foreignBakContent"]!.GetValue<string>();
        var cfg = BuildConfig(job["config"]!.AsObject());
        using var crashEngine = new ProxyEngine(
            new RegistryEnvironmentStore(envSubKey),
            new NullEnvironmentBroadcaster(),
            new DpapiProtector(),
            new CrashBeforeMoveFileStore(dataDir, foreignBakContent),
            dataDir,
            envSubKey);
        var r = crashEngine.Apply(cfg, ConflictMode.Fail, true, false, null);
        Console.WriteLine(new JsonObject { ["status"] = r.Status.ToString() }.ToJsonString());
        return 0;
    }

    if (mode == "crash_apply")
    {
        var cfg = BuildConfig(job["config"]!.AsObject());
        using var crashEngine = new ProxyEngine(
            new RegistryEnvironmentStore(envSubKey),
            new NullEnvironmentBroadcaster(),
            new DpapiProtector(),
            new CrashExitFileStore(),
            dataDir,
            envSubKey);
        var r = crashEngine.Apply(cfg, ConflictMode.Fail, true, false, null);
        Console.WriteLine(new JsonObject { ["status"] = r.Status.ToString() }.ToJsonString());
        return 0;
    }

    if (mode == "recover")
    {
        using var recEngine = MakeEngine(dataDir, envSubKey, null);
        var r = recEngine.RecoverPending();
        var v = recEngine.ReloadSaved();
        bool restoredOk = true;
        if (job["expectedOriginalConfig"] is JsonValue oc && oc.TryGetValue<string>(out var expStr))
        {
            string cp = Path.Combine(dataDir, "config.json");
            restoredOk = File.Exists(cp) && File.ReadAllText(cp, Encoding.UTF8) == expStr;
        }
        Console.WriteLine(new JsonObject
        {
            ["status"] = r.Status.ToString(),
            ["message"] = r.Message,
            ["envMutations"] = r.EnvMutations,
            ["rolledBack"] = r.RolledBack,
            ["stateCorrupted"] = v.StateCorrupted,
            ["configCorrupted"] = v.ConfigCorrupted,
            ["needsRecovery"] = v.NeedsRecovery,
            ["revision"] = v.Revision,
            ["configRestoredOriginal"] = restoredOk,
        }.ToJsonString());
        return 0;
    }

    using var engine = MakeEngine(dataDir, envSubKey, lockTimeout);

    if (mode == "apply")
    {
        var cfg = BuildConfig(job["config"]!.AsObject());
        var cm = Str(job, "conflictMode") switch
        {
            "Overwrite" => ConflictMode.Overwrite,
            "KeepExternal" => ConflictMode.KeepExternal,
            _ => ConflictMode.Fail,
        };
        var token = ParseToken(job["confirmedConflict"]);
        var r = engine.Apply(cfg, cm, Bool(job, "confirmConfigBackup"), Bool(job, "allowConcurrentOverwrite"), token);
        var vars = new JsonArray();
        foreach (var v in r.Variables) vars.Add(JsonValue.Create(v));
        var output = new JsonObject
        {
            ["status"] = r.Status.ToString(),
            ["message"] = r.Message,
            ["variables"] = vars,
            ["envMutations"] = r.EnvMutations,
            ["rolledBack"] = r.RolledBack,
            ["token"] = r.Token == null ? null : TokenJson(r.Token),
            ["mutexName"] = engine.MutexName,
        };
        Console.WriteLine(output.ToJsonString());
        return 0;
    }

    if (mode == "reload")
    {
        var view = engine.ReloadSaved();
        bool configMatchesExpected = true;
        if (job["expectedConfig"] is JsonObject expNode)
        {
            configMatchesExpected = view.SavedConfig == BuildConfig(expNode);
        }

        string cp = Path.Combine(dataDir, "config.json");
        bool configBytesMatch = false;
        int configDiffIndex = -1;
        int configSerLen = -1;
        int configDiffRawChar = -1;
        int configDiffSerChar = -1;
        int configRawLen = -1;
        bool configExists = File.Exists(cp);
        if (configExists)
        {
            try
            {
                string raw = File.ReadAllText(cp);
                var dto = JsonSerializer.Deserialize(raw, AppJsonContext.Default.ConfigDto);
                string ser = dto != null ? JsonSerializer.Serialize(dto, AppJsonContext.Default.ConfigDto) : "";
                configSerLen = ser.Length;
                configRawLen = raw.Length;
                configBytesMatch = ser == raw;
                if (!configBytesMatch) { int n = Math.Min(ser.Length, raw.Length); for (int k = 0; k < n; k++) { if (ser[k] != raw[k]) { configDiffIndex = k; break; } } if (configDiffIndex < 0) configDiffIndex = n; if (configDiffIndex < raw.Length) configDiffRawChar = raw[configDiffIndex]; if (configDiffIndex < ser.Length) configDiffSerChar = ser[configDiffIndex]; }
            }
            catch { }
        }

        string sp = Path.Combine(dataDir, "state.json");
        bool stateBytesMatch = false;
        int stateDiffIndex = -1;
        int stateSerLen = -1;
        bool stateExists = File.Exists(sp);
        if (stateExists)
        {
            try
            {
                string raw = File.ReadAllText(sp);
                var dto = JsonSerializer.Deserialize(raw, AppJsonContext.Default.JournalDto);
                string ser = dto != null ? JsonSerializer.Serialize(dto, AppJsonContext.Default.JournalDto) : "";
                stateSerLen = ser.Length;
                stateBytesMatch = ser == raw;
                if (!stateBytesMatch) { int n = Math.Min(ser.Length, raw.Length); for (int k = 0; k < n; k++) { if (ser[k] != raw[k]) { stateDiffIndex = k; break; } } if (stateDiffIndex < 0) stateDiffIndex = n; }
            }
            catch { }
        }

        var outObj = new JsonObject
        {
            ["hasSavedConfig"] = view.HasSavedConfig,
            ["configCorrupted"] = view.ConfigCorrupted,
            ["stateCorrupted"] = view.StateCorrupted,
            ["needsRecovery"] = view.NeedsRecovery,
            ["owned"] = view.Owned,
            ["revision"] = view.Revision,
            ["mutexName"] = engine.MutexName,
            ["savedConfig"] = ConfigJson(view.SavedConfig),
            ["configMatchesExpected"] = configMatchesExpected,
            ["configFileExists"] = configExists,
            ["stateFileExists"] = stateExists,
            ["configBytesMatch"] = configBytesMatch,
            ["configDiffIndex"] = configDiffIndex,
            ["configSerLen"] = configSerLen,
            ["configRawLen"] = configRawLen,
            ["configDiffRawChar"] = configDiffRawChar,
            ["configDiffSerChar"] = configDiffSerChar,
            ["stateBytesMatch"] = stateBytesMatch,
            ["stateDiffIndex"] = stateDiffIndex,
            ["stateSerLen"] = stateSerLen,
        };
        Console.WriteLine(outObj.ToJsonString());
        return 0;
    }

    Console.Error.WriteLine("ORACLE_UNKNOWN_MODE");
    return 3;
}
catch (Exception ex)
{
    // Print only exception type name — never ex.Message which may include file contents or values.
    Console.Error.WriteLine("ORACLE_ERROR: " + ex.GetType().FullName + Environment.NewLine + ex.StackTrace);
    return 2;
}

sealed class DetProtector : IProtector
{
    public string Protect(string plaintext)
    {
        byte[] u = Encoding.UTF8.GetBytes(plaintext);
        byte[] raw = new byte[u.Length + 4];
        raw[0] = (byte)'D'; raw[1] = (byte)'T'; raw[2] = (byte)'P'; raw[3] = (byte)'1';
        for (int i = 0; i < u.Length; i++) raw[i + 4] = (byte)(u[i] ^ (byte)(0x37 + (i % 61)));
        return Convert.ToBase64String(raw);
    }
    public string Unprotect(string ciphertextBase64)
    {
        byte[] raw = Convert.FromBase64String(ciphertextBase64);
        if (raw.Length < 4 || raw[0] != (byte)'D' || raw[1] != (byte)'T' || raw[2] != (byte)'P' || raw[3] != (byte)'1')
            throw new System.Security.Cryptography.CryptographicException("bad header");
        byte[] u = new byte[raw.Length - 4];
        for (int i = 0; i < u.Length; i++) u[i] = (byte)(raw[i + 4] ^ (byte)(0x37 + (i % 61)));
        return Encoding.UTF8.GetString(u);
    }
}

sealed class SeqEnvStore : IEnvironmentStore
{
    private readonly RegistryEnvironmentStore inner;
    public string? FailWriteName;
    public string? FailDeleteName;
    public SeqEnvStore(string subKey) { inner = new RegistryEnvironmentStore(subKey); }
    public EnvValue Read(string name) => inner.Read(name);
    public void Write(string name, string value, EnvValueKind kind)
    {
        if (FailWriteName != null && string.Equals(FailWriteName, name, StringComparison.OrdinalIgnoreCase))
            throw new IOException("simulated step write failure");
        inner.Write(name, value, kind);
    }
    public void Delete(string name)
    {
        if (FailDeleteName != null && string.Equals(FailDeleteName, name, StringComparison.OrdinalIgnoreCase))
            throw new IOException("simulated step delete failure");
        inner.Delete(name);
    }
}

sealed class CrashExitFileStore : IFileStore
{
    private readonly PhysicalFileStore inner = new PhysicalFileStore();
    public bool Exists(string path) => inner.Exists(path);
    public string ReadAllText(string path) => inner.ReadAllText(path);
    public void Delete(string path) => inner.Delete(path);
    public void Move(string sourcePath, string destPath) => inner.Move(sourcePath, destPath);
    public void WriteAtomic(string path, string content)
    {
        if (path.EndsWith("state.json", StringComparison.OrdinalIgnoreCase) && content.Contains("\"pending\": null"))
        {
            // Simulate abrupt process crash right before final commit (no C# catch/finally runs).
            Console.Out.Flush();
            Console.Error.Flush();
            Environment.Exit(42);
        }
        inner.WriteAtomic(path, content);
    }
}

sealed class CrashBeforeMoveFileStore : IFileStore
{
    private readonly PhysicalFileStore inner = new PhysicalFileStore();
    private readonly string dataDir;
    private readonly string foreignBakContent;
    public CrashBeforeMoveFileStore(string dataDir, string foreignBakContent)
    {
        this.dataDir = dataDir;
        this.foreignBakContent = foreignBakContent;
    }
    public bool Exists(string path) => inner.Exists(path);
    public string ReadAllText(string path) => inner.ReadAllText(path);
    public void Delete(string path) => inner.Delete(path);
    public void Move(string sourcePath, string destPath) => inner.Move(sourcePath, destPath);
    public void WriteAtomic(string path, string content)
    {
        inner.WriteAtomic(path, content);
        // Pure config-only apply has Phase A as the last state.json write before files.Move:
        // once Phase A pending journal is durable on disk, plant foreign .bak and hard-exit before Move.
        if (path.EndsWith("state.json", StringComparison.OrdinalIgnoreCase) && content.Contains("\"pending\": {"))
        {
            string? backupName = null;
            using (var doc = JsonDocument.Parse(content))
            {
                if (doc.RootElement.TryGetProperty("pending", out var p) && p.ValueKind == JsonValueKind.Object &&
                    p.TryGetProperty("backupName", out var bn) && bn.ValueKind == JsonValueKind.String)
                {
                    backupName = bn.GetString();
                }
            }
            if (backupName != null)
            {
                string bakFull = Path.Combine(dataDir, backupName);
                File.WriteAllText(bakFull, foreignBakContent, new UTF8Encoding(false));
                Console.Out.Flush();
                Console.Error.Flush();
                Environment.Exit(43);
            }
        }
    }
}
"#;

fn repo_root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn include_path(rel: &str) -> String {
    let p = repo_root().join(rel);
    p.to_string_lossy().replace('\\', "/")
}

fn oracle_source() -> String {
    ORACLE_CS_TEMPLATE
        .replace("__INCLUDE_PROXYCONFIG__", &include_path("src/ProxyEnv.App/ProxyConfig.cs"))
        .replace("__INCLUDE_ENVPRIMITIVES__", &include_path("src/ProxyEnv.App/Core/EnvPrimitives.cs"))
        .replace("__INCLUDE_PLATFORMADAPTERS__", &include_path("src/ProxyEnv.App/Core/PlatformAdapters.cs"))
        .replace("__INCLUDE_PROXYENGINE__", &include_path("src/ProxyEnv.App/Core/ProxyEngine.cs"))
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_tag() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let c = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{:x}{:x}{:x}", std::process::id(), nanos & 0xffffffff, c)
}

fn base_command() -> Command {
    let mut c = Command::new("dotnet");
    c.env("DOTNET_CLI_TELEMETRY_OPTOUT", "1")
        .env("DOTNET_NOLOGO", "1");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c.stdout(Stdio::piped()).stderr(Stdio::piped());
    c
}

fn kill_tree(pid: u32) {
    let mut c = Command::new("taskkill");
    c.args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    let _ = c.status();
}

struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn spawn(mut cmd: Command) -> Self {
        let child = cmd.spawn().expect("spawn oracle child failed");
        Self { child: Some(child) }
    }

    fn wait_with_timeout(mut self, timeout: Duration) -> std::process::Output {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(c) = self.child.as_mut() {
                match c.try_wait() {
                    Ok(Some(_)) => {
                        let child = self.child.take().unwrap();
                        return child.wait_with_output().expect("wait_with_output failed");
                    }
                    Ok(None) => {
                        if Instant::now() >= deadline {
                            let pid = c.id();
                            kill_tree(pid);
                            let mut child = self.child.take().unwrap();
                            let _ = child.wait();
                            panic!("oracle child timed out after {:?} (pid {pid})", timeout);
                        }
                        std::thread::sleep(Duration::from_millis(30));
                    }
                    Err(e) => panic!("try_wait failed: {e}"),
                }
            }
        }
    }

}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            if matches!(c.try_wait(), Ok(None)) {
                kill_tree(c.id());
            }
            let _ = c.wait();
        }
    }
}

struct OracleRunner {
    dir: PathBuf,
    cs_path: PathBuf,
    job_counter: AtomicU64,
}

impl OracleRunner {
    fn new() -> Self {
        let root = std::env::temp_dir().join("ProxyEnv2.IsolatedTests");
        std::fs::create_dir_all(&root).expect("create isolated root");
        let dir = root.join(format!("csharp-oracle-{}-{}", std::process::id(), unique_tag()));
        std::fs::create_dir_all(&dir).expect("create oracle dir");
        let cs_path = dir.join("Oracle.cs");
        std::fs::write(&cs_path, oracle_source().as_bytes()).expect("write Oracle.cs");
        let runner = Self { dir, cs_path, job_counter: AtomicU64::new(0) };
        runner.warmup();
        runner
    }

    fn warmup(&self) {
        let mut cmd = base_command();
        cmd.arg("run").arg("--file").arg(&self.cs_path).arg("--").arg("warmup");
        let out = ChildGuard::spawn(cmd).wait_with_timeout(Duration::from_secs(240));
        assert!(
            out.status.success(),
            "oracle warmup failed (exit {:?}):\n{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn run_json(&self, mode: &str, job: &serde_json::Value) -> serde_json::Value {
        let n = self.job_counter.fetch_add(1, Ordering::SeqCst);
        let job_path = self.dir.join(format!("job-{n}.json"));
        std::fs::write(&job_path, serde_json::to_vec(job).unwrap()).expect("write job file");

        let mut cmd = base_command();
        cmd.arg("run")
            .arg("--file")
            .arg(&self.cs_path)
            .arg("--")
            .arg(mode)
            .arg(&job_path);
        let out = ChildGuard::spawn(cmd).wait_with_timeout(Duration::from_secs(90));
        let _ = std::fs::remove_file(&job_path);
        assert!(
            out.status.success(),
            "oracle {mode} failed (exit {:?}): stderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let line = stdout.lines().rev().find(|l| l.trim_start().starts_with('{')).unwrap_or_else(|| {
            panic!("oracle {mode} produced no JSON line on stdout (len={})", stdout.len())
        });
        serde_json::from_str(line).unwrap_or_else(|_| panic!("oracle {mode} JSON parse failed (len={})", line.len()))
    }

    fn spawn_hold_mutex(&self, mutex_name: &str, hold_ms: u64) -> (ChildGuard, PathBuf, PathBuf) {
        let tag = unique_tag();
        let ready = self.dir.join(format!("ready-{tag}.txt"));
        let done = self.dir.join(format!("done-{tag}.txt"));
        let mut cmd = base_command();
        cmd.arg("run")
            .arg("--file")
            .arg(&self.cs_path)
            .arg("--")
            .arg("hold_mutex")
            .arg(mutex_name)
            .arg(hold_ms.to_string())
            .arg(&ready)
            .arg(&done);
        (ChildGuard::spawn(cmd), ready, done)
    }
}

impl Drop for OracleRunner {
    fn drop(&mut self) {
        for _ in 0..3 {
            match std::fs::remove_dir_all(&self.dir) {
                Ok(()) => break,
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Win32 registry helpers + isolation guards + real environment snapshots
// ---------------------------------------------------------------------------

struct RegKey(HKEY);
impl Drop for RegKey {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn open_key(subkey: &str, access: windows::Win32::System::Registry::REG_SAM_FLAGS, create: bool) -> Option<RegKey> {
    let w = wide(subkey);
    let mut h = HKEY(std::ptr::null_mut());
    unsafe {
        let err = if create {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(w.as_ptr()),
                None,
                None,
                REG_OPTION_NON_VOLATILE,
                access,
                None,
                &mut h,
                None,
            )
        } else {
            RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(w.as_ptr()), None, access, &mut h)
        };
        if err != ERROR_SUCCESS {
            return None;
        }
    }
    Some(RegKey(h))
}

fn set_reg_string(subkey: &str, name: &str, value: &str, expand: bool) {
    let key = open_key(subkey, KEY_WRITE, true).expect("open/create isolated key");
    let name_w = wide(name);
    let val_w = wide(value);
    let bytes: &[u8] = unsafe { std::slice::from_raw_parts(val_w.as_ptr() as *const u8, val_w.len() * 2) };
    let kind = if expand { REG_EXPAND_SZ } else { REG_SZ };
    let err = unsafe { RegSetValueExW(key.0, PCWSTR(name_w.as_ptr()), None, kind, Some(bytes)) };
    assert_eq!(err, ERROR_SUCCESS);
}

fn query_reg_raw(subkey: &str, name: &str) -> Option<(u32, Vec<u8>)> {
    let key = open_key(subkey, KEY_READ, false)?;
    let nw = wide(name);
    let mut vtype = REG_VALUE_TYPE(0);
    let mut data = vec![0u8; 32768];
    let mut len = data.len() as u32;
    let err = unsafe {
        RegQueryValueExW(
            key.0,
            PCWSTR(nw.as_ptr()),
            None,
            Some(&mut vtype),
            Some(data.as_mut_ptr()),
            Some(&mut len),
        )
    };
    if err != ERROR_SUCCESS {
        return None;
    }
    data.truncate(len as usize);
    Some((vtype.0, data))
}

fn reg_string_exact(subkey: &str, name: &str) -> Option<(u32, String)> {
    let (t, raw) = query_reg_raw(subkey, name)?;
    let mut units: Vec<u16> = raw
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    while units.last() == Some(&0) {
        units.pop();
    }
    Some((t, String::from_utf16(&units).ok()?))
}

fn snapshot_key_raw(subkey: &str) -> Vec<(String, u32, Vec<u8>)> {
    let Some(key) = open_key(subkey, KEY_READ, false) else { return Vec::new() };
    let mut out = Vec::new();
    for index in 0..10000u32 {
        let mut name_buf = vec![0u16; 1024];
        let mut name_len = name_buf.len() as u32;
        let mut vtype: u32 = 0;
        let mut data = vec![0u8; 65536];
        let mut data_len = data.len() as u32;
        let err = unsafe {
            RegEnumValueW(
                key.0,
                index,
                Some(PWSTR(name_buf.as_mut_ptr())),
                &mut name_len,
                None,
                Some(&mut vtype),
                Some(data.as_mut_ptr()),
                Some(&mut data_len),
            )
        };
        if err == ERROR_NO_MORE_ITEMS {
            break;
        }
        if err != ERROR_SUCCESS {
            continue;
        }
        data.truncate(data_len as usize);
        out.push((
            String::from_utf16_lossy(&name_buf[..name_len as usize]).to_uppercase(),
            vtype,
            data,
        ));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    out
}

fn real_fingerprint() -> (Vec<(String, u32, Vec<u8>)>, Vec<(String, u32, Vec<u8>)>) {
    (
        snapshot_key_raw("Environment"),
        snapshot_key_raw("Software\\Microsoft\\Windows\\CurrentVersion\\Run"),
    )
}

struct IsoGuard {
    root_subkey: String,
    env_subkey: String,
    data_dir: PathBuf,
    real_before: (Vec<(String, u32, Vec<u8>)>, Vec<(String, u32, Vec<u8>)>),
}

impl IsoGuard {
    fn new(label: &str) -> Self {
        let instance_id = format!("t2cmp-{label}-{}-{}", std::process::id(), unique_tag());
        Self::new_with_leaf(&instance_id, &instance_id)
    }

    fn new_with_leaf(key_id: &str, leaf_dir_name: &str) -> Self {
        assert!(!key_id.contains('\\') && !key_id.contains('/'));
        assert!(!leaf_dir_name.contains('\\') && !leaf_dir_name.contains('/') && !leaf_dir_name.contains(':'));
        let root_subkey = format!("Software\\ProxyEnv2.IsolatedTests\\{key_id}");
        let env_subkey = format!("{root_subkey}\\Environment");
        let iso_root = std::env::temp_dir().join("ProxyEnv2.IsolatedTests");
        std::fs::create_dir_all(&iso_root).unwrap();
        let data_dir = iso_root.join(leaf_dir_name);
        assert!(data_dir.parent().unwrap() == iso_root.as_path(), "data_dir must be single-level child of isoRoot");
        let guard = Self {
            root_subkey,
            env_subkey,
            data_dir,
            real_before: real_fingerprint(),
        };
        // Construct guard before IO so panics during setup still clean up partial state.
        std::fs::create_dir_all(&guard.data_dir).unwrap();
        drop(open_key(&guard.env_subkey, KEY_WRITE, true).expect("create isolated env subkey"));
        guard
    }

    fn rust_engine(&self, lock_timeout_ms: Option<u64>) -> ProxyEngine {
        ProxyEngine::new(
            Box::new(RegistryEnvironmentStore::new(&self.env_subkey).expect("valid isolated subkey")),
            Box::new(NullEnvironmentBroadcaster),
            Box::new(DpapiProtector::new()),
            Box::new(PhysicalFileStore::new()),
            self.data_dir.clone(),
            &self.env_subkey,
            EngineOptions { lock_timeout_ms },
        )
    }

    fn base_job(&self) -> serde_json::Value {
        serde_json::json!({
            "dataDir": self.data_dir.to_string_lossy(),
            "envSubKey": self.env_subkey,
        })
    }

    fn verify_real_untouched(&self) {
        let after = real_fingerprint();
        assert!(self.real_before.0 == after.0, "real HKCU\\Environment changed!");
        assert!(self.real_before.1 == after.1, "real HKCU Run key changed!");
    }
}

impl Drop for IsoGuard {
    fn drop(&mut self) {
        let w = wide(&self.root_subkey);
        unsafe {
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(w.as_ptr()));
        }
        for _ in 0..3 {
            if std::fs::remove_dir_all(&self.data_dir).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if !std::thread::panicking() {
            let after = real_fingerprint();
            assert!(self.real_before.0 == after.0, "real HKCU\\Environment changed (Drop)");
            assert!(self.real_before.1 == after.1, "real HKCU Run key changed (Drop)");
        }
    }
}

// ---------------------------------------------------------------------------
// JSON conversion helpers for configs and conflict tokens (never logged with secrets)
// ---------------------------------------------------------------------------

fn config_to_json(c: &ProxyConfig) -> serde_json::Value {
    serde_json::json!({
        "enabled": c.enabled,
        "http": c.http,
        "httpHost": c.http_address.host,
        "httpPort": c.http_address.port,
        "socks": c.socks,
        "scheme": c.scheme,
        "reuse": c.reuse,
        "socksHost": c.socks_address.host,
        "socksPort": c.socks_address.port,
        "bypass": c.bypass,
        "auth": c.auth,
        "username": c.username,
        "password": c.password,
        "theme": c.theme,
    })
}

fn config_from_json(v: &serde_json::Value) -> ProxyConfig {
    ProxyConfig {
        enabled: v["enabled"].as_bool().unwrap(),
        http: v["http"].as_bool().unwrap(),
        http_address: Endpoint::new(
            v["httpHost"].as_str().unwrap(),
            v["httpPort"].as_str().unwrap(),
        ),
        socks: v["socks"].as_bool().unwrap(),
        scheme: v["scheme"].as_str().unwrap().to_string(),
        reuse: v["reuse"].as_bool().unwrap(),
        socks_address: Endpoint::new(
            v["socksHost"].as_str().unwrap(),
            v["socksPort"].as_str().unwrap(),
        ),
        bypass: v["bypass"].as_str().unwrap().to_string(),
        auth: v["auth"].as_bool().unwrap(),
        username: v["username"].as_str().unwrap().to_string(),
        password: v["password"].as_str().unwrap().to_string(),
        theme: v["theme"].as_str().unwrap().to_string(),
    }
}

fn kind_to_int(k: EnvValueKind) -> i32 {
    match k {
        EnvValueKind::String => 0,
        EnvValueKind::ExpandString => 1,
        EnvValueKind::Other => 2,
    }
}

fn token_to_json(t: &ConflictToken) -> serde_json::Value {
    let items: Vec<serde_json::Value> = t
        .items
        .iter()
        .map(|it| {
            serde_json::json!({
                "name": it.name,
                "exists": it.expected_current.exists,
                "value": it.expected_current.value,
                "kind": kind_to_int(it.expected_current.kind),
                "otherKind": it.expected_current.other_kind,
            })
        })
        .collect();
    serde_json::json!({ "items": items })
}

fn token_from_json(v: &serde_json::Value) -> ConflictToken {
    let items = v["items"]
        .as_array()
        .expect("token items array")
        .iter()
        .map(|it| {
            let kind = match it["kind"].as_i64().unwrap() {
                1 => EnvValueKind::ExpandString,
                2 => EnvValueKind::Other,
                _ => EnvValueKind::String,
            };
            ConflictItem {
                name: it["name"].as_str().unwrap().to_string(),
                expected_current: EnvValue {
                    exists: it["exists"].as_bool().unwrap(),
                    value: it["value"].as_str().unwrap().to_string(),
                    kind,
                    other_kind: it["otherKind"].as_str().map(str::to_string),
                },
            }
        })
        .collect();
    ConflictToken { items }
}

fn csharp_apply(
    oracle: &OracleRunner,
    g: &IsoGuard,
    cfg: &ProxyConfig,
    mode: ConflictMode,
    token: Option<&ConflictToken>,
) -> (serde_json::Value, String) {
    let mut job = g.base_job();
    job["config"] = config_to_json(cfg);
    job["conflictMode"] = serde_json::Value::String(
        match mode {
            ConflictMode::Fail => "Fail",
            ConflictMode::Overwrite => "Overwrite",
            ConflictMode::KeepExternal => "KeepExternal",
        }
        .to_string(),
    );
    job["confirmConfigBackup"] = serde_json::json!(false);
    job["allowConcurrentOverwrite"] = serde_json::json!(false);
    job["confirmedConflict"] = token.map(token_to_json).unwrap_or(serde_json::Value::Null);
    let v = oracle.run_json("apply", &job);
    assert_eq!(v["status"], serde_json::Value::String("Success".into()), "C# apply failed status: {}", v["status"]);
    let mutex_name = v["mutexName"].as_str().unwrap().to_string();
    (v, mutex_name)
}

fn assert_cs_reload_matches(
    oracle: &OracleRunner,
    g: &IsoGuard,
    expected: &ProxyConfig,
    expected_owned: bool,
) -> serde_json::Value {
    let mut job = g.base_job();
    job["expectedConfig"] = config_to_json(expected);
    let v = oracle.run_json("reload", &job);
    assert_eq!(v["stateCorrupted"], serde_json::json!(false), "C# stateCorrupted true");
    assert_eq!(v["configCorrupted"], serde_json::json!(false), "C# configCorrupted true");
    assert_eq!(v["hasSavedConfig"], serde_json::json!(true), "C# hasSavedConfig false");
    assert_eq!(v["owned"], serde_json::json!(expected_owned), "C# owned mismatch");
    assert_eq!(v["configMatchesExpected"], serde_json::json!(true), "C# config mismatch (incl. decrypted credentials)");
    let parsed = config_from_json(&v["savedConfig"]);
    assert!(parsed == *expected, "C# returned SavedConfig differs from Rust ProxyConfig");
    v
}

// ---------------------------------------------------------------------------
// Interop tests
// ---------------------------------------------------------------------------

/// Scenarios 1 and 2: bidirectional config.json/state.json/DPAPI/Registry roundtrip and byte parity.
#[test]
fn csharp_rust_config_state_roundtrip() {
    let oracle = OracleRunner::new();

    // ---------------- Scenario 1: C# writes -> Rust reads/disables -> C# verifies ----------------
    {
        let g = IsoGuard::new("s1");
        set_reg_string(&g.env_subkey, "NO_PROXY", "orig.bypass", false);
        set_reg_string(&g.env_subkey, "PATH", "C:\\KeepSentinel", false);

        let c1 = ProxyConfig {
            enabled: true,
            http: true,
            http_address: Endpoint::new("proxy.example.com", "8080"),
            socks: true,
            scheme: "socks5".to_string(),
            reuse: false,
            socks_address: Endpoint::new("socks.example.com", "1080"),
            bypass: "localhost,10.0.0.1".to_string(),
            auth: true,
            username: "用户_AΩ".to_string(),
            password: "密碼:{{SECRET_s3uhhq3i}}&=+%$#中文".to_string(),
            theme: "dark".to_string(),
        };

        let (_, cs_mutex_name) = csharp_apply(&oracle, &g, &c1, ConflictMode::Fail, None);

        let rust = g.rust_engine(None);
        assert_eq!(rust.mutex_name(), cs_mutex_name, "C# and Rust MutexName must match byte-for-byte");

        let view = rust.reload_saved(None);
        assert!(!view.config_corrupted && !view.state_corrupted, "Rust sees clean files from C#");
        assert!(view.has_saved_config && view.owned);
        assert_eq!(view.revision, 1);
        assert!(view.saved_config == c1, "Rust reload_saved must match C# written ProxyConfig incl. credentials");
        assert_eq!(view.saved_config.password, c1.password);
        assert_eq!(view.saved_config.username, c1.username);

        let expected_http = c1.http_url();
        assert_eq!(reg_string_exact(&g.env_subkey, "HTTP_PROXY"), Some((1, expected_http)), "C# wrote encoded auth URL into isolated env");

        // Byte-level STJ compatibility: C# re-serialization via AppJsonContext equals Rust file bytes.
        let mut job = g.base_job();
        job["expectedConfig"] = config_to_json(&c1);
        let check = oracle.run_json("reload", &job);
        assert_eq!(check["configFileExists"], serde_json::json!(true));
        assert_eq!(check["stateFileExists"], serde_json::json!(true));
        assert_eq!(check["configBytesMatch"], serde_json::json!(true), "config bytes mismatch: diffIndex={} serLen={}", check["configDiffIndex"], check["configSerLen"]);
        assert_eq!(check["stateBytesMatch"], serde_json::json!(true), "state bytes mismatch: diffIndex={} serLen={}", check["stateDiffIndex"], check["stateSerLen"]);

        let mut c1_off = c1.clone();
        c1_off.enabled = false;
        let r_dis = rust.apply(&c1_off, ConflictMode::Fail, false, false, None);
        assert!(r_dis.is_success(), "Rust disable failed: {}", r_dis.message);
        assert_eq!(reg_string_exact(&g.env_subkey, "HTTP_PROXY"), None, "originally missing HTTP_PROXY deleted by Rust disable");
        assert_eq!(reg_string_exact(&g.env_subkey, "NO_PROXY"), Some((1, "orig.bypass".to_string())));
        assert_eq!(reg_string_exact(&g.env_subkey, "PATH"), Some((1, "C:\\KeepSentinel".to_string())));

        assert_cs_reload_matches(&oracle, &g, &c1_off, false);
        // C# no-op apply on Rust-written config/state: must succeed and not report corruption.
        csharp_apply(&oracle, &g, &c1_off, ConflictMode::Fail, None);
        let raw_state = std::fs::read_to_string(g.data_dir.join("state.json")).unwrap();
        let sj: serde_json::Value = serde_json::from_str(&raw_state).unwrap();
        assert_eq!(sj["version"], serde_json::json!(1));
        assert_eq!(sj["owned"], serde_json::json!(false));
        assert!(sj["lastWritten"].as_object().unwrap().is_empty());
        assert!(!raw_state.contains(&c1.password), "password plaintext never in state.json");
        g.verify_real_untouched();
    }

    // ---------------- Scenario 2: Rust writes -> C# reload/apply(disable) -> Rust reload ----------------
    {
        let g = IsoGuard::new("s2");
        set_reg_string(&g.env_subkey, "HTTP_PROXY", "%PROXY_URL_RAW%", true);
        set_reg_string(&g.env_subkey, "ALL_PROXY", "%USERPROFILE%\\proxy", true);
        set_reg_string(&g.env_subkey, "HTTPS_PROXY", "", false);

        let rust = g.rust_engine(None);
        let c2 = ProxyConfig {
            enabled: true,
            http: true,
            http_address: Endpoint::new("127.0.0.1", "7897"),
            socks: true,
            scheme: "socks5".to_string(),
            reuse: false,
            socks_address: Endpoint::new("socks.local", "10808"),
            bypass: "localhost,10.0.0.0/8".to_string(),
            auth: true,
            username: "rUser_中文".to_string(),
            password: "rPass+@:/?=中文#".to_string(),
            theme: "light".to_string(),
        };
        let r = rust.apply(&c2, ConflictMode::Fail, false, false, None);
        assert!(r.is_success(), "Rust enable failed: {}", r.message);
        assert_eq!(r.env_mutations, 4);

        let v_cs = assert_cs_reload_matches(&oracle, &g, &c2, true);
        assert_eq!(v_cs["revision"].as_i64().unwrap(), rust.refresh(None).revision, "C# and Rust agree on revision");
        assert_eq!(v_cs["configBytesMatch"], serde_json::json!(true), "Rust-written config.json bytes != C# AppJsonContext bytes");
        assert_eq!(v_cs["stateBytesMatch"], serde_json::json!(true));

        let mut c2_off = c2.clone();
        c2_off.enabled = false;
        // C# Apply(enabled=false) using C#-owned state/config written by Rust (C# reload inside Apply validates baseline itself
        // — create a fresh C# engine instance after reload by using explicit allowConcurrentOverwrite=false on fresh process:
        // each oracle call constructs a NEW C# ProxyEngine whose constructor loads expectedRevision from state.json!).
        csharp_apply(&oracle, &g, &c2_off, ConflictMode::Fail, None);

        let rv = rust.reload_saved(None);
        assert!(!rv.state_corrupted && !rv.config_corrupted && !rv.owned && !rv.needs_recovery);
        assert!(!rv.saved_config.enabled && rv.saved_config.theme == "light");
        assert!(rv.saved_config.username == c2.username && rv.saved_config.password == c2.password);

        assert_eq!(reg_string_exact(&g.env_subkey, "HTTP_PROXY"), Some((2, "%PROXY_URL_RAW%".to_string())), "REG_EXPAND_SZ raw restored by C#");
        assert_eq!(reg_string_exact(&g.env_subkey, "ALL_PROXY"), Some((2, "%USERPROFILE%\\proxy".to_string())), "REG_EXPAND_SZ kind/raw restored by C#");
        assert_eq!(reg_string_exact(&g.env_subkey, "HTTPS_PROXY"), Some((1, String::new())), "empty REG_SZ restored by C#");
        assert_eq!(reg_string_exact(&g.env_subkey, "NO_PROXY"), None, "originally missing NO_PROXY deleted");
        g.verify_real_untouched();
    }
}

/// Scenarios 3, 4, 5: conflicts + stale token binding, cross-language mutex Busy, multi-instance baseline, cleanup.
#[test]
fn csharp_rust_conflicts_mutex_and_baseline() {
    let oracle = OracleRunner::new();

    // ---------------- Scenario 3: conflict + expired token + new token + C# cross-check ----------------
    {
        let g = IsoGuard::new("s3");
        set_reg_string(&g.env_subkey, "HTTPS_PROXY", "http://orig.https:111", false);
        set_reg_string(&g.env_subkey, "NO_PROXY", "orig.bypass", false);

        let rust = g.rust_engine(None);
        let base_cfg = ProxyConfig::initial();
        assert!(rust.apply(&base_cfg, ConflictMode::Fail, false, false, None).is_success());

        let draft_next = ProxyConfig {
            http_address: Endpoint::new("127.0.0.1", "7891"),
            ..base_cfg.clone()
        };

        // External direct write to isolated registry changes HTTPS_PROXY.
        set_reg_string(&g.env_subkey, "HTTPS_PROXY", "http://ext.one:1001", false);

        let fail = rust.apply(&draft_next, ConflictMode::Fail, false, false, None);
        assert_eq!(fail.status, ApplyStatus::Conflict, "Rust Fail must return Conflict");
        assert_eq!(fail.env_mutations, 0);
        assert_eq!(
            fail.message,
            "以下变量在本应用接管后被外部修改：HTTPS_PROXY。请选择保留外部值、覆盖外部修改或取消。"
        );
        let old_token = fail.token.clone().expect("token present");

        // C# also returns Conflict; its token (rebuilt from JSON) equals Rust's token in items.
        let mut c_job = g.base_job();
        c_job["config"] = config_to_json(&draft_next);
        c_job["conflictMode"] = serde_json::json!("Fail");
        let c_fail = oracle.run_json("apply", &c_job);
        assert_eq!(c_fail["status"], serde_json::json!("Conflict"));
        assert_eq!(c_fail["message"].as_str().unwrap(), fail.message);
        let cs_token = token_from_json(&c_fail["token"]);
        assert!(cs_token.items == old_token.items, "C# ConflictToken items equal Rust ConflictToken items");

        // External writer changes same variable again -> token expires.
        set_reg_string(&g.env_subkey, "HTTPS_PROXY", "http://ext.two:1002", false);

        let stale = rust.apply(
            &draft_next,
            ConflictMode::Overwrite,
            false,
            false,
            Some(&old_token),
        );
        assert_eq!(stale.status, ApplyStatus::Conflict, "stale token Overwrite must return Conflict");
        assert!(stale.message.contains("已变化"), "stale token message must contain 已变化: {}", stale.message);
        assert_eq!(
            stale.message,
            "等待确认期间外部冲突的变量集合或数值已变化，未执行写入、未覆盖任何未确认值。最新涉及变量：HTTPS_PROXY。"
        );
        let new_token = stale.token.clone().expect("new token issued");
        assert_eq!(reg_string_exact(&g.env_subkey, "HTTPS_PROXY").unwrap().1, "http://ext.two:1002", "stale Overwrite never wrote external value");

        // KeepExternal with fresh token succeeds; C# reload confirms journal not corrupted.
        let keep = rust.apply(
            &draft_next,
            ConflictMode::KeepExternal,
            false,
            false,
            Some(&new_token),
        );
        assert!(keep.is_success(), "KeepExternal with fresh token succeeded: {}", keep.message);
        assert_eq!(reg_string_exact(&g.env_subkey, "HTTPS_PROXY").unwrap().1, "http://ext.two:1002");
        assert_eq!(reg_string_exact(&g.env_subkey, "HTTP_PROXY").unwrap().1, "http://127.0.0.1:7891");
        assert_cs_reload_matches(&oracle, &g, &draft_next, true);

        // Pass a C#-generated token into Rust Overwrite (token crosses C# -> Rust boundary).
        set_reg_string(&g.env_subkey, "HTTP_PROXY", "http://ext.http:2001", false);
        let mut c_job2 = g.base_job();
        c_job2["config"] = config_to_json(&draft_next);
        c_job2["conflictMode"] = serde_json::json!("Fail");
        let c_prompt = oracle.run_json("apply", &c_job2);
        assert_eq!(c_prompt["status"], serde_json::json!("Conflict"));
        let cs_issued_token = token_from_json(&c_prompt["token"]);
        let over_with_cs_token = rust.apply(
            &draft_next,
            ConflictMode::Overwrite,
            false,
            false,
            Some(&cs_issued_token),
        );
        // Per C# ComputePlan line 647, a relinquished var on an owned session whose value still diverges
        // from the pre-enable snapshot is an external modification again, so C#'s prompt token covers
        // BOTH HTTP_PROXY and HTTPS_PROXY; Overwrite with that token writes both.
        assert_eq!(cs_issued_token.items.len(), 2, "C# token lists both HTTP_PROXY and HTTPS_PROXY under owned-session rule");
        assert!(over_with_cs_token.is_success(), "C#-issued token accepted by Rust Overwrite: {}", over_with_cs_token.message);
        assert_eq!(reg_string_exact(&g.env_subkey, "HTTP_PROXY").unwrap().1, "http://127.0.0.1:7891");
        assert_eq!(reg_string_exact(&g.env_subkey, "HTTPS_PROXY").unwrap().1, "http://127.0.0.1:7891");
        assert_cs_reload_matches(&oracle, &g, &draft_next, true);

        // Also exercise Rust Overwrite with a fresh Rust-issued conflict token.
        set_reg_string(&g.env_subkey, "ALL_PROXY", "socks5h://ext.socks:9999", false);
        let prompt_o = rust.apply(&draft_next, ConflictMode::Fail, false, false, None);
        assert_eq!(prompt_o.status, ApplyStatus::Conflict);
        let over_tok = prompt_o.token.clone().unwrap();
        let over_ok = rust.apply(&draft_next, ConflictMode::Overwrite, false, false, Some(&over_tok));
        assert!(over_ok.is_success(), "Overwrite with fresh Rust token succeeds: {}", over_ok.message);
        assert_eq!(reg_string_exact(&g.env_subkey, "ALL_PROXY").unwrap().1, draft_next.socks_url());
        assert_cs_reload_matches(&oracle, &g, &draft_next, true);
        g.verify_real_untouched();
    }

    // ---------------- Scenario 4: cross-language Mutex mutual exclusion + 2-instance revision baseline ----------------
    {
        let g = IsoGuard::new("s4");
        let engine_fast = g.rust_engine(Some(100));

        // Verify C# computes the exact same named mutex before holding it.
        let cs_view = oracle.run_json("reload", &g.base_job());
        assert_eq!(cs_view["mutexName"].as_str().unwrap(), engine_fast.mutex_name());

        // C# holds named Mutex for 3500ms.
        let (holder, ready, _done) = oracle.spawn_hold_mutex(engine_fast.mutex_name(), 3500);
        let ready_deadline = Instant::now() + Duration::from_secs(60);
        while !ready.exists() {
            assert!(Instant::now() < ready_deadline, "timed out waiting for C# mutex holder ready file");
            std::thread::sleep(Duration::from_millis(25));
        }

        let draft = ProxyConfig::initial();
        let t0 = Instant::now();
        let busy = engine_fast.apply(&draft, ConflictMode::Fail, false, false, None);
        let elapsed = t0.elapsed();
        assert_eq!(busy.status, ApplyStatus::Busy, "Rust apply must return Busy while C# holds named mutex");
        assert_eq!(busy.env_mutations, 0);
        assert_eq!(busy.message, "另一个应用实例正在修改环境变量或状态，本次未执行写入。请稍后重试。");
        assert!(elapsed < Duration::from_secs(5), "Busy did not block until C# release (elapsed {:?})", elapsed);
        assert_eq!(reg_string_exact(&g.env_subkey, "HTTP_PROXY"), None, "Busy made zero environment writes");
        assert!(!g.data_dir.join("state.json").exists(), "Busy wrote no state.json");
        assert!(!g.data_dir.join("config.json").exists(), "Busy wrote no config.json");

        // Read-only Refresh while named mutex held still returns a preview (C# ViewUnderLock locked=false branch).
        let preview = engine_fast.refresh(None);
        assert!(!preview.has_saved_config && preview.revision == 0);

        // Wait for C# to release mutex and exit cleanly (kills process tree on timeout).
        let out = holder.wait_with_timeout(Duration::from_secs(30));
        assert!(out.status.success(), "C# mutex holder exited non-zero");

        let after_release = engine_fast.apply(&draft, ConflictMode::Fail, false, false, None);
        assert!(after_release.is_success(), "Rust apply succeeds after C# releases mutex: {}", after_release.message);
        assert!(reg_string_exact(&g.env_subkey, "HTTP_PROXY").is_some());

        // Two Rust ProxyEngine instances sharing dataDir/envSubKey: revision baseline race.
        let a = g.rust_engine(None);
        let b = g.rust_engine(None);
        a.reload_saved(None);
        let rev_before = a.refresh(None).revision;
        let draft_b = ProxyConfig {
            http_address: Endpoint::new("127.0.0.1", "7123"),
            ..draft.clone()
        };
        let rb = b.apply(&draft_b, ConflictMode::Fail, false, false, None);
        assert!(rb.is_success(), "instance B apply succeeds");
        assert_eq!(b.refresh(None).revision, rev_before + 1, "instance B advanced revision");

        // Instance A refreshes view (must NOT adopt baseline) and applies without reload -> ConcurrentModified.
        let view_a = a.refresh(None);
        assert_eq!(view_a.revision, rev_before + 1, "A view sees newer revision from disk");
        let before_a_reject_ops = query_reg_raw(&g.env_subkey, "HTTP_PROXY");
        let draft_a = ProxyConfig {
            http_address: Endpoint::new("127.0.0.1", "7456"),
            ..draft.clone()
        };
        let rejected = a.apply(&draft_a, ConflictMode::Fail, false, false, None);
        assert_eq!(rejected.status, ApplyStatus::ConcurrentModified, "unreloaded instance A must get ConcurrentModified");
        assert_eq!(rejected.env_mutations, 0);
        assert_eq!(query_reg_raw(&g.env_subkey, "HTTP_PROXY"), before_a_reject_ops, "rejected A apply changed zero env values");

        // C# also rejects stale instance? Each oracle process is fresh so its baseline starts at current revision.
        // Explicit reload on A adopts B's baseline and lets A apply.
        a.reload_saved(None);
        let ok_a = a.apply(&draft_a, ConflictMode::Fail, false, false, None);
        assert!(ok_a.is_success(), "A succeeds after explicit reload_saved: {}", ok_a.message);
        assert_eq!(reg_string_exact(&g.env_subkey, "HTTP_PROXY").unwrap().1, "http://127.0.0.1:7456");

        // C# reads final Rust state cleanly.
        assert_cs_reload_matches(&oracle, &g, &draft_a, true);
        g.verify_real_untouched();
    }
}

// ---------------------------------------------------------------------------
// Review item 1 (cross-process non-ASCII mutex) & item 8 (independent raw-byte parity)
// ---------------------------------------------------------------------------

#[test]
fn review_01_cross_process_non_ascii_sharp_s_and_dotless_i_mutex_busy() {
    let oracle = OracleRunner::new();
    // Leaf directory name under <TEMP>\ProxyEnv2.IsolatedTests containing 'ß' and 'ı' (legal NTFS & AppRuntimeOptions).
    let leaf = format!("t2uni-{}-ß-ı", unique_tag());
    let reg_id = format!("t2cmp-uni-{}-{}", std::process::id(), unique_tag());
    let g = IsoGuard::new_with_leaf(&reg_id, &leaf);

    // Prove AppRuntimeOptions accepts this exact isolated directory path (single-level child of isoRoot).
    let resolved = AppRuntimeOptions::resolve(
        Some(&g.data_dir.to_string_lossy()),
        Some(&g.env_subkey),
    );
    assert!(resolved.configuration_error.is_none(), "non-ASCII isolated dir must be valid per AppRuntimeOptions");

    let rust_engine = ProxyEngine::new(
        Box::new(RegistryEnvironmentStore::new(&g.env_subkey).unwrap()),
        Box::new(NullEnvironmentBroadcaster),
        Box::new(DpapiProtector::new()),
        Box::new(PhysicalFileStore::new()),
        g.data_dir.clone(),
        &g.env_subkey,
        EngineOptions { lock_timeout_ms: Some(100) },
    );

    // C# computes exact same MutexName on dataDir containing 'ß' and 'ı' (ToUpperInvariant keeps 'ß' and 'ı').
    let cs_view = oracle.run_json("reload", &g.base_job());
    assert_eq!(
        rust_engine.mutex_name(),
        cs_view["mutexName"].as_str().unwrap(),
        "cross-language MutexName must match for dataDir with ß and ı"
    );

    let (holder, ready, _done) = oracle.spawn_hold_mutex(rust_engine.mutex_name(), 3000);
    let deadline = Instant::now() + Duration::from_secs(60);
    while !ready.exists() {
        assert!(Instant::now() < deadline, "timed out waiting for non-ASCII mutex holder");
        std::thread::sleep(Duration::from_millis(25));
    }

    let draft = ProxyConfig::initial();
    let busy = rust_engine.apply(&draft, ConflictMode::Fail, false, false, None);
    assert_eq!(busy.status, ApplyStatus::Busy, "non-ASCII MutexName cross-process lock must yield Busy");
    assert_eq!(busy.env_mutations, 0);
    assert!(!g.data_dir.join("state.json").exists() && !g.data_dir.join("config.json").exists());
    assert_eq!(reg_string_exact(&g.env_subkey, "HTTP_PROXY"), None);

    let out = holder.wait_with_timeout(Duration::from_secs(30));
    assert!(out.status.success());
    let ok = rust_engine.apply(&draft, ConflictMode::Fail, false, false, None);
    assert!(ok.is_success(), "apply succeeds after cross-process non-ASCII mutex released: {}", ok.message);
    assert_cs_reload_matches(&oracle, &g, &draft, true);
    g.verify_real_untouched();
}

struct DetProtector;

impl Protector for DetProtector {
    fn protect(&self, plaintext: &str) -> io::Result<String> {
        let p = plaintext.as_bytes();
        let mut raw = Vec::with_capacity(p.len() + 4);
        raw.extend_from_slice(b"DTP1");
        for (i, b) in p.iter().enumerate() {
            raw.push(*b ^ ((0x37 + (i % 61)) as u8));
        }
        Ok(B64.encode(raw))
    }
    fn unprotect(&self, ciphertext_base64: &str) -> io::Result<String> {
        let raw = B64
            .decode(ciphertext_base64)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad base64"))?;
        if raw.len() < 4 || &raw[..4] != b"DTP1" {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad header"));
        }
        let u: Vec<u8> = raw[4..]
            .iter()
            .enumerate()
            .map(|(i, b)| *b ^ ((0x37 + (i % 61)) as u8))
            .collect();
        String::from_utf8(u).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad utf8"))
    }
}

#[derive(Clone)]
struct SeqFailEnvStore {
    inner: std::sync::Arc<RegistryEnvironmentStore>,
    fail: std::sync::Arc<std::sync::Mutex<(Option<String>, Option<String>)>>,
}

impl SeqFailEnvStore {
    fn set_fail(&self, w: Option<String>, d: Option<String>) {
        *self.fail.lock().unwrap_or_else(|e| e.into_inner()) = (w, d);
    }
}

impl EnvironmentStore for SeqFailEnvStore {
    fn read(&self, name: &str) -> io::Result<EnvValue> {
        self.inner.read(name)
    }
    fn write(&self, name: &str, value: &str, kind: EnvValueKind) -> io::Result<()> {
        {
            let f = self.fail.lock().unwrap_or_else(|e| e.into_inner());
            if f.0.as_ref().is_some_and(|fw| fw.eq_ignore_ascii_case(name)) {
                return Err(io::Error::other("simulated step write failure"));
            }
        }
        self.inner.write(name, value, kind)
    }
    fn delete(&self, name: &str) -> io::Result<()> {
        {
            let f = self.fail.lock().unwrap_or_else(|e| e.into_inner());
            if f.1.as_ref().is_some_and(|fd| fd.eq_ignore_ascii_case(name)) {
                return Err(io::Error::other("simulated step delete failure"));
            }
        }
        self.inner.delete(name)
    }
}

fn apply_status_csharp_name(s: ApplyStatus) -> &'static str {
    match s {
        ApplyStatus::Success => "Success",
        ApplyStatus::InvalidConfig => "InvalidConfig",
        ApplyStatus::Conflict => "Conflict",
        ApplyStatus::ConcurrentModified => "ConcurrentModified",
        ApplyStatus::Busy => "Busy",
        ApplyStatus::CorruptedConfig => "CorruptedConfig",
        ApplyStatus::CorruptedState => "CorruptedState",
        ApplyStatus::RecoveryRequired => "RecoveryRequired",
        ApplyStatus::UnsupportedType => "UnsupportedType",
        ApplyStatus::Failed => "Failed",
        ApplyStatus::RollbackFailed => "RollbackFailed",
    }
}

fn env_value_from_seq_json(v: &serde_json::Value) -> EnvValue {
    EnvValue {
        exists: v["exists"].as_bool().unwrap(),
        value: v["value"].as_str().unwrap().to_string(),
        kind: match v["kind"].as_i64().unwrap() {
            1 => EnvValueKind::ExpandString,
            2 => EnvValueKind::Other,
            _ => EnvValueKind::String,
        },
        other_kind: v["otherKind"].as_str().map(str::to_string),
    }
}

fn first_diff_offset(a: &[u8], b: &[u8]) -> Option<usize> {
    let n = a.len().min(b.len());
    (0..n).find(|&i| a[i] != b[i]).or_else(|| if a.len() != b.len() { Some(n) } else { None })
}

#[test]
fn review_08_independent_csharp_rust_raw_byte_parity_det_protector() {
    let oracle = OracleRunner::new();
    let g_cs = IsoGuard::new("byte-cs");
    let g_rs = IsoGuard::new("byte-rs");

    let seq_cfg = |enabled: bool, http: bool, socks: bool, bypass: &str, port: &str| -> serde_json::Value {
        serde_json::json!({
            "enabled": enabled, "http": http, "httpHost": "127.0.0.1", "httpPort": port,
            "socks": socks, "scheme": "socks5", "reuse": false,
            "socksHost": "s1.example.com", "socksPort": "1081",
            "bypass": bypass, "auth": false, "username": "", "password": "", "theme": "system"
        })
    };
    let mut auth_cfg = seq_cfg(true, true, true, "localhost,127.0.0.1", "7890");
    auth_cfg["auth"] = serde_json::json!(true);
    auth_cfg["username"] = serde_json::json!("SeqUser_中文");
    auth_cfg["password"] = serde_json::json!("SeqPass+{{非ASCII}}:@");
    let draft2_cfg = seq_cfg(true, true, true, "localhost,127.0.0.1", "7891");

    let ops = serde_json::json!([
        // 0: Socks-only + blank bypass -> LastWritten = [ALL_PROXY].
        { "op": "apply", "config": seq_cfg(true, false, true, "  ", "7890"), "conflictMode": "Fail" },
        // 1: Add HTTP while ALL_PROXY already managed -> LastWritten order [ALL_PROXY, HTTP_PROXY, HTTPS_PROXY] (non-PROXY_NAMES).
        { "op": "apply", "config": seq_cfg(true, true, true, "localhost", "7890"), "conflictMode": "Fail" },
        // 2: Idempotent no-op -> zero file writes.
        { "op": "apply", "config": seq_cfg(true, true, true, "localhost", "7890"), "conflictMode": "Fail" },
        // 3: Auth config change -> deterministic authProtected bytes and auth message note.
        { "op": "apply", "config": auth_cfg, "conflictMode": "Fail" },
        // 4: External change HTTPS_PROXY -> conflict, no writes.
        { "op": "seedEnv", "name": "HTTPS_PROXY", "action": "set", "value": "http://external-https:4444", "expand": 0 },
        { "op": "apply", "config": draft2_cfg, "conflictMode": "Fail" },
        // 5: KeepExternal confirmed by Fail prompt -> Remove from LastWritten (free slot), config updated.
        { "op": "apply", "config": draft2_cfg, "conflictMode": "KeepExternal", "confirmByFail": true },
        // 6: External change HTTP_PROXY + HTTPS_PROXY -> Overwrite -> workingLast indexer insert reuses LIFO free slot!
        { "op": "seedEnv", "name": "HTTP_PROXY", "action": "set", "value": "http://external-http:5555", "expand": 0 },
        { "op": "apply", "config": draft2_cfg, "conflictMode": "Overwrite", "confirmByFail": true },
        // 7: Partial disable (socks=false) -> Remove ALL_PROXY from workingLast.
        { "op": "apply", "config": seq_cfg(true, true, false, "localhost,127.0.0.1", "7891"), "conflictMode": "Fail" },
        // 8: Re-enable socks with sync rollback of unattempted/clean failure (write fault on ALL_PROXY -> clean rollback).
        { "op": "apply", "config": draft2_cfg, "conflictMode": "Fail", "failWrite": "ALL_PROXY" },
        // Partial rollback failure (ALL_PROXY was originally missing -> rollback Delete fails while NO_PROXY write fails) -> durable Pending with previousConfig DTO.
        { "op": "apply", "config": seq_cfg(true, true, true, "bypass.example,localhost", "7892"), "conflictMode": "Fail", "failWrite": "NO_PROXY", "failDelete": "ALL_PROXY" },
        // 10: RecoverPending with faults cleared -> clean journal.
        { "op": "recover" },
        // 11: Read-only refresh with draft override.
        { "op": "refresh", "config": seq_cfg(true, true, false, "localhost", "9999") },
        // 12: Full disable -> restore originals.
        { "op": "apply", "config": seq_cfg(false, true, false, "localhost", "7892"), "conflictMode": "Fail" }
    ]);

    // Run entire sequence in C# first on its own isolated key/dataDir.
    let c_job = serde_json::json!({
        "dataDir": g_cs.data_dir.to_string_lossy(),
        "envSubKey": g_cs.env_subkey,
        "ops": ops,
    });
    let c_out = oracle.run_json("run_seq", &c_job);
    let c_steps = c_out["steps"].as_array().expect("C# run_seq steps array");

    // Run exact same sequence in Rust on Rust's isolated key/dataDir.
    let seq_env = SeqFailEnvStore {
        inner: std::sync::Arc::new(RegistryEnvironmentStore::new(&g_rs.env_subkey).unwrap()),
        fail: std::sync::Arc::new(std::sync::Mutex::new((None, None))),
    };
    let direct_rs = RegistryEnvironmentStore::new(&g_rs.env_subkey).unwrap();
    let rust_engine = ProxyEngine::new(
        Box::new(seq_env.clone()),
        Box::new(NullEnvironmentBroadcaster),
        Box::new(DetProtector),
        Box::new(PhysicalFileStore::new()),
        g_rs.data_dir.clone(),
        &g_rs.env_subkey,
        EngineOptions::default(),
    );

    let op_arr = ops.as_array().unwrap();
    assert_eq!(c_steps.len(), op_arr.len(), "C# executed all sequence steps");
    let mut saw_noncanonical_last_written = false;
    let mut saw_rollback_failed_pending = false;

    for (i, op) in op_arr.iter().enumerate() {
        let kind = op["op"].as_str().unwrap();
        seq_env.set_fail(None, None);

        let mut rs_status: Option<String> = None;
        let mut rs_msg: Option<String> = None;
        let mut rs_env_mut = 0i32;
        let mut rs_rb = false;
        let mut rs_vars: Vec<String> = Vec::new();
        let mut rs_view: Option<(bool, bool, bool)> = None;

        match kind {
            "apply" => {
                let cfg = config_from_json(&op["config"]);
                let cm = match op["conflictMode"].as_str().unwrap_or("Fail") {
                    "Overwrite" => ConflictMode::Overwrite,
                    "KeepExternal" => ConflictMode::KeepExternal,
                    _ => ConflictMode::Fail,
                };
                let confirm_by_fail = op["confirmByFail"].as_bool().unwrap_or(false);
                let r = if confirm_by_fail {
                    let p = rust_engine.apply(&cfg, ConflictMode::Fail, false, false, None);
                    seq_env.set_fail(
                        op["failWrite"].as_str().map(str::to_string),
                        op["failDelete"].as_str().map(str::to_string),
                    );
                    rust_engine.apply(&cfg, cm, false, false, p.token.as_ref())
                } else {
                    seq_env.set_fail(
                        op["failWrite"].as_str().map(str::to_string),
                        op["failDelete"].as_str().map(str::to_string),
                    );
                    rust_engine.apply(&cfg, cm, false, false, None)
                };
                seq_env.set_fail(None, None);
                rs_status = Some(apply_status_csharp_name(r.status).to_string());
                rs_msg = Some(r.message);
                rs_env_mut = r.env_mutations;
                rs_rb = r.rolled_back;
                rs_vars = r.variables;
            }
            "recover" => {
                seq_env.set_fail(None, None);
                let r = rust_engine.recover_pending();
                rs_status = Some(apply_status_csharp_name(r.status).to_string());
                rs_msg = Some(r.message);
                rs_env_mut = r.env_mutations;
                rs_rb = r.rolled_back;
                rs_vars = r.variables;
            }
            "seedEnv" => {
                let name = op["name"].as_str().unwrap();
                if op["action"].as_str().unwrap() == "del" {
                    direct_rs.delete(name).unwrap();
                } else {
                    let kind = if op["expand"].as_i64().unwrap_or(0) == 1 {
                        EnvValueKind::ExpandString
                    } else {
                        EnvValueKind::String
                    };
                    direct_rs
                        .write(name, op["value"].as_str().unwrap(), kind)
                        .unwrap();
                }
            }
            "refresh" => {
                let draft = op.get("config").map(config_from_json);
                let v = rust_engine.refresh(draft.as_ref());
                rs_view = Some((v.owned, v.state_corrupted, v.config_corrupted));
            }
            _ => unreachable!(),
        }
        seq_env.set_fail(None, None);

        let c_step = &c_steps[i];
        let op_label = format!("step {i} ({kind})");

        // Raw byte comparisons of config.json and state.json (None when absent).
        let r_cfg_bytes = std::fs::read(g_rs.data_dir.join("config.json")).ok();
        let c_cfg_bytes = c_step["configB64"].as_str().map(|s| B64.decode(s).unwrap());
        assert!(
            r_cfg_bytes == c_cfg_bytes,
            "{op_label} config.json raw bytes differ: diffAt={:?}",
            match (&r_cfg_bytes, &c_cfg_bytes) {
                (Some(a), Some(b)) => first_diff_offset(a, b),
                _ => None,
            }
        );
        let r_st_bytes = std::fs::read(g_rs.data_dir.join("state.json")).ok();
        let c_st_bytes = c_step["stateB64"].as_str().map(|s| B64.decode(s).unwrap());
        assert!(
            r_st_bytes == c_st_bytes,
            "{op_label} state.json raw bytes differ: diffAt={:?}",
            match (&r_st_bytes, &c_st_bytes) {
                (Some(a), Some(b)) => first_diff_offset(a, b),
                _ => None,
            }
        );

        assert_eq!(c_step["status"].as_str().map(str::to_string), rs_status, "{op_label} status differs");
        assert_eq!(c_step["message"].as_str().map(str::to_string), rs_msg, "{op_label} message differs");
        assert_eq!(c_step["envMutations"].as_i64().unwrap() as i32, rs_env_mut, "{op_label} envMutations differs");
        assert_eq!(c_step["rolledBack"].as_bool().unwrap(), rs_rb, "{op_label} rolledBack differs");
        let c_vars: Vec<String> = c_step["variables"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(c_vars, rs_vars, "{op_label} variables differ");

        if let Some((own, sc, cc)) = rs_view {
            assert_eq!(c_step["viewOwned"].as_bool().unwrap(), own, "{op_label} viewOwned");
            assert_eq!(c_step["viewStateCorrupted"].as_bool().unwrap(), sc, "{op_label} viewStateCorrupted");
            assert_eq!(c_step["viewConfigCorrupted"].as_bool().unwrap(), cc, "{op_label} viewConfigCorrupted");
        }

        for n in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"] {
            let r_ev = direct_rs.read(n).unwrap();
            let c_ev = env_value_from_seq_json(&c_step["env"][n]);
            assert!(r_ev == c_ev, "{op_label} isolated env value mismatch on {n} (kind={:?} exists={})", r_ev.kind, r_ev.exists);
        }

        // Collect witness facts after loop so every step's byte equality check always runs first.
        if i == 1 {
            if let Some(st_b) = &r_st_bytes {
                let st_text = std::str::from_utf8(st_b).unwrap();
                let lw_pos = st_text.find("\"lastWritten\"").unwrap();
                let lw_slice = &st_text[lw_pos..];
                let p_all = lw_slice.find("\"ALL_PROXY\"").unwrap();
                let p_http = lw_slice.find("\"HTTP_PROXY\"").unwrap();
                assert!(p_all < p_http, "step 1 must produce non-canonical ALL_PROXY-before-HTTP_PROXY order in lastWritten");
                saw_noncanonical_last_written = true;
            }
        }
        if c_step["status"].as_str() == Some("RollbackFailed") {
            if let Some(st_b) = &r_st_bytes {
                let st_text = std::str::from_utf8(st_b).unwrap();
                assert!(st_text.contains("\"pending\": {") || st_text.contains("\"pending\":{"), "durable pending present");
                assert!(st_text.contains("\"previousConfig\": {") || st_text.contains("\"previousConfig\":{"), "previousConfig DTO persisted");
                saw_rollback_failed_pending = true;
            }
        }
    }

    assert!(saw_noncanonical_last_written, "verified non-canonical Dictionary order byte parity");
    assert!(saw_rollback_failed_pending, "verified durable pending + previousConfig raw byte parity");
    g_cs.verify_real_untouched();
    g_rs.verify_real_untouched();
}

// ---------------------------------------------------------------------------
// Round-3 items 1 (real C# process crash -> cross-language recovery) and 3/4 (>=60 live C# matrix)
// ---------------------------------------------------------------------------

struct CrashCommitPanicFileStore {
    inner: PhysicalFileStore,
}

impl FileStore for CrashCommitPanicFileStore {
    fn exists(&self, path: &std::path::Path) -> bool { self.inner.exists(path) }
    fn read_to_string(&self, path: &std::path::Path) -> io::Result<String> { self.inner.read_to_string(path) }
    fn write_atomic(&self, path: &std::path::Path, content: &str) -> io::Result<()> {
        if path.file_name().is_some_and(|n| n == "state.json") && content.contains("\"pending\": null") {
            panic!("RUST_SIMULATED_CRASH_AT_FINAL_COMMIT");
        }
        self.inner.write_atomic(path, content)
    }
    fn delete(&self, path: &std::path::Path) -> io::Result<()> { self.inner.delete(path) }
    fn move_file(&self, source: &std::path::Path, dest: &std::path::Path) -> io::Result<()> {
        self.inner.move_file(source, dest)
    }
}

fn read_four_env_values(subkey: &str) -> Vec<EnvValue> {
    let store = RegistryEnvironmentStore::new(subkey).unwrap();
    ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"]
        .iter()
        .map(|n| store.read(n).unwrap())
        .collect()
}

#[test]
fn review_r3_01_csharp_real_process_crash_rust_and_csharp_recover_identically() {
    let oracle = OracleRunner::new();
    let g_cs = IsoGuard::new("crash-cs");
    let g_rs = IsoGuard::new("crash-rs");

    for sub in [&g_cs.env_subkey, &g_rs.env_subkey] {
        set_reg_string(sub, "HTTP_PROXY", "http://orig.http:555", false);
        set_reg_string(sub, "NO_PROXY", "orig.no.proxy", false);
    }
    let orig_garbage_str = "{ CROSS_LANG_CRASH_ORIGINAL_CORRUPT_CONFIG_271828 }";
    let orig_garbage_bytes = orig_garbage_str.as_bytes().to_vec();
    std::fs::write(g_cs.data_dir.join("config.json"), &orig_garbage_bytes).unwrap();
    std::fs::write(g_rs.data_dir.join("config.json"), &orig_garbage_bytes).unwrap();

    let draft = ProxyConfig::initial();

    // 1) C# child process applies and hard-exits (Environment.Exit(42)) at final state.json commit.
    let mut c_job = g_cs.base_job();
    c_job["config"] = config_to_json(&draft);
    let job_path = oracle.dir.join(format!("crash-job-{}.json", unique_tag()));
    std::fs::write(&job_path, serde_json::to_vec(&c_job).unwrap()).unwrap();
    let mut cmd = base_command();
    cmd.arg("run").arg("--file").arg(&oracle.cs_path).arg("--").arg("crash_apply").arg(&job_path);
    let out = ChildGuard::spawn(cmd).wait_with_timeout(Duration::from_secs(90));
    let _ = std::fs::remove_file(&job_path);
    assert_eq!(out.status.code(), Some(42), "C# crash child must exit with injected crash code 42 (before rollback)");

    // 2) Rust simulates hard crash at the exact same final commit via catch_unwind unwinding past Apply.
    let rs_dir_c = g_rs.data_dir.clone();
    let rs_sub_c = g_rs.env_subkey.clone();
    let rs_draft_c = draft.clone();
    let crashed_rs = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let e = ProxyEngine::new(
            Box::new(RegistryEnvironmentStore::new(&rs_sub_c).unwrap()),
            Box::new(NullEnvironmentBroadcaster),
            Box::new(DpapiProtector::new()),
            Box::new(CrashCommitPanicFileStore { inner: PhysicalFileStore::new() }),
            rs_dir_c,
            &rs_sub_c,
            EngineOptions::default(),
        );
        let _ = e.apply(&rs_draft_c, ConflictMode::Fail, true, false, None);
    }));
    assert!(crashed_rs.is_err(), "Rust crash simulation unwound past Apply rollback");

    // Crashed layouts must agree: new config.json bytes, isolated env values, journal revision=1 with Pending.
    assert_eq!(
        std::fs::read(g_cs.data_dir.join("config.json")).unwrap(),
        std::fs::read(g_rs.data_dir.join("config.json")).unwrap(),
        "crashed config.json identical between C# and Rust crashes"
    );
    assert_ne!(std::fs::read(g_cs.data_dir.join("config.json")).unwrap(), orig_garbage_bytes);
    assert_eq!(read_four_env_values(&g_cs.env_subkey), read_four_env_values(&g_rs.env_subkey));
    assert_eq!(read_four_env_values(&g_rs.env_subkey)[0].value, "http://127.0.0.1:7890");

    // 3) Recover independently on restart: C# child RecoverPending vs Rust new ProxyEngine recover_pending.
    let mut c_rec_job = g_cs.base_job();
    c_rec_job["expectedOriginalConfig"] = serde_json::Value::String(orig_garbage_str.to_string());
    let c_rec = oracle.run_json("recover", &c_rec_job);
    assert_eq!(c_rec["configRestoredOriginal"], serde_json::json!(true), "C# crash recovery restored original config");
    assert_eq!(c_rec["status"], serde_json::json!("Success"), "C# RecoverPending must succeed on crash window");

    let rs_restart = ProxyEngine::new(
        Box::new(RegistryEnvironmentStore::new(&g_rs.env_subkey).unwrap()),
        Box::new(NullEnvironmentBroadcaster),
        Box::new(DpapiProtector::new()),
        Box::new(PhysicalFileStore::new()),
        g_rs.data_dir.clone(),
        &g_rs.env_subkey,
        EngineOptions::default(),
    );
    let rv_before = rs_restart.refresh(None);
    assert!(rv_before.needs_recovery && !rv_before.state_corrupted);
    let r_rec = rs_restart.recover_pending();

    assert_eq!(apply_status_csharp_name(r_rec.status), c_rec["status"].as_str().unwrap(), "Rust and C# RecoverPending status match");
    assert_eq!(r_rec.message, c_rec["message"].as_str().unwrap(), "Rust and C# RecoverPending message identical");
    assert_eq!(r_rec.env_mutations as i64, c_rec["envMutations"].as_i64().unwrap(), "envMutations match");
    assert_eq!(r_rec.rolled_back, c_rec["rolledBack"].as_bool().unwrap(), "rolledBack matches");

    assert_eq!(std::fs::read(g_rs.data_dir.join("config.json")).unwrap(), orig_garbage_bytes);
    let rv_after = rs_restart.reload_saved(None);
    assert_eq!(rv_after.needs_recovery, c_rec["needsRecovery"].as_bool().unwrap());
    assert_eq!(rv_after.state_corrupted, c_rec["stateCorrupted"].as_bool().unwrap());
    assert_eq!(rv_after.config_corrupted, c_rec["configCorrupted"].as_bool().unwrap());
    assert_eq!(rv_after.revision, c_rec["revision"].as_i64().unwrap());
    assert!(!rv_after.needs_recovery && !rv_after.state_corrupted && rv_after.config_corrupted);

    // Isolated environment variables restored identically on both sides to pre-transaction originals.
    let env_cs_after = read_four_env_values(&g_cs.env_subkey);
    let env_rs_after = read_four_env_values(&g_rs.env_subkey);
    assert_eq!(env_cs_after, env_rs_after, "post-recovery env identical across languages");
    assert_eq!(env_rs_after[0].value, "http://orig.http:555");
    assert_eq!(env_rs_after[3].value, "orig.no.proxy");
    assert!(!env_rs_after[1].exists && !env_rs_after[2].exists);

    g_cs.verify_real_untouched();
    g_rs.verify_real_untouched();
}

fn st_wrap(extra_member: &str) -> String {
    let mut s = String::from("{\"version\":1,\"revision\":7,\"owned\":false,\"lastWritten\":{}");
    if !extra_member.is_empty() {
        s.push(',');
        s.push_str(extra_member);
    }
    s.push('}');
    s
}

fn cfg_wrap(extra_member: &str) -> String {
    let mut s = String::from("{\"version\":2");
    if !extra_member.is_empty() {
        s.push(',');
        s.push_str(extra_member);
    }
    s.push('}');
    s
}

fn add_st(samples: &mut Vec<(&'static str, String)>, extra: &str) {
    samples.push(("state", st_wrap(extra)));
}
fn add_cfg(samples: &mut Vec<(&'static str, String)>, extra: &str) {
    samples.push(("config", cfg_wrap(extra)));
}
fn add_q(samples: &mut Vec<(&'static str, String)>, json: &str) {
    samples.push(("quiet", json.to_string()));
}
fn run_quiet_baseline_match(rs_quiet_root: &std::path::Path, index: usize, sample_json: &str, csharp_rev: i64) -> bool {
    let dir = rs_quiet_root.join(format!("q{index}"));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("state.json"), sample_json.as_bytes()).unwrap();

    // Discover mutex name for this dir + "Environment".
    let mname = {
        let probe = ProxyEngine::new(
            Box::new(LockedEnvironmentStore),
            Box::new(NullEnvironmentBroadcaster),
            Box::new(DpapiProtector::new()),
            Box::new(PhysicalFileStore::new()),
            dir.clone(),
            "Environment",
            EngineOptions { lock_timeout_ms: Some(5) },
        );
        probe.mutex_name().to_string()
    };

    let mut wn: Vec<u16> = mname.encode_utf16().collect();
    wn.push(0);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let h = unsafe { CreateMutexW(None, false, PCWSTR(wn.as_ptr())) }.unwrap();
        let r = unsafe { WaitForSingleObject(h, 5000) };
        assert!(r == WAIT_OBJECT_0 || r == WAIT_ABANDONED);
        entered_tx.send(()).unwrap();
        let _ = release_rx.recv_timeout(Duration::from_secs(5));
        unsafe {
            let _ = ReleaseMutex(h);
            let _ = CloseHandle(h);
        }
    });
    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    let e = ProxyEngine::new(
        Box::new(LockedEnvironmentStore),
        Box::new(NullEnvironmentBroadcaster),
        Box::new(DpapiProtector::new()),
        Box::new(PhysicalFileStore::new()),
        dir.clone(),
        "Environment",
        EngineOptions { lock_timeout_ms: Some(30) },
    );
    release_tx.send(()).unwrap();
    holder.join().unwrap();

    // Write clean valid journal at C#'s quiet revision; Apply hits revision check: succeeds (or non-Concurrent)
    // iff Rust's quiet expectedRevision equals csharp_rev.
    let clean = serde_json::json!({
        "version": 1, "revision": csharp_rev, "owned": false, "lastWritten": {}
    })
    .to_string();
    std::fs::write(dir.join("state.json"), clean.as_bytes()).unwrap();
    let draft = ProxyConfig { enabled: false, ..ProxyConfig::initial() };
    let r = e.apply(&draft, ConflictMode::Fail, false, false, None);
    r.status != ApplyStatus::ConcurrentModified
}

#[test]
fn review_r3_03_lazy_surrogate_json_differential_matrix() {
    let oracle = OracleRunner::new();
    let g_cs = IsoGuard::new("matrix-cs");
    let g_rs = IsoGuard::new("matrix-rs");

    let mut samples: Vec<(&str, String)> = Vec::new();


    // A. Unknown field string values containing surrogates (must be skipped lexically, accepted if rest valid).
    for esc in [
        r"\uD800", r"\uDC00", r"\uD800\u0041", r"\uD800\uD800", r"\uDC00\uD800",
        r"\ud800", r"\udc00", r"\uD83D\uDE00", r"\uDC00abc", r"x\uD800y",
    ] {
        add_st(&mut samples, &format!("\"future\":\"{esc}\""));
        add_cfg(&mut samples, &format!("\"future\":\"{esc}\""));
    }
    add_st(&mut samples, r#""future":{"sub":"\uD800","inner":["\uDC00",{"k":"\uD800\u0041"}]}"#);
    add_st(&mut samples, r#""future":"\uD800","ignoredNum":1e400"#);
    add_st(&mut samples, r#""future":{"a":"\uDC00"},"other":{"b":"\uD800\uD83D\uDE00\uD800"}"#);

    // B. Property names with escapes and surrogates (compared against live C# results).
    add_st(&mut samples, r#""bad\uD800key":1"#);
    add_st(&mut samples, r#""\uDC00key":2"#);
    add_st(&mut samples, r#""\uD800key":"\uD800""#);
    add_cfg(&mut samples, r#""bad\uD800key":123"#);
    add_cfg(&mut samples, r#""\uD83D\uDE00key":456"#);
    add_st(&mut samples, r#""\u0076ersion":1"#); // escaped key "version"
    add_st(&mut samples, r#""\u0072evision":8"#); // escaped key "revision"
    add_st(&mut samples, r#""last\u0057ritten":{}"#); // escaped key "lastWritten" (W)
    add_cfg(&mut samples, r#""htt\u0070Host":"escaped-key.example""#); // escaped key "httpHost"
    add_st(&mut samples, r#""\u0061":99"#); // decodable unknown escaped key "a"
    add_st(&mut samples, r#""pending":{"preBatch":{},"planned":{},"attemptedItems":[],"bad\uD800inner":1}"#);

    // C. Known string values: strict surrogate check on materialized values.
    add_cfg(&mut samples, r#""httpHost":"\uD800""#);
    add_cfg(&mut samples, r#""httpHost":"\uDC00""#);
    add_cfg(&mut samples, r#""httpHost":"\uD800\u0041""#);
    add_cfg(&mut samples, r#""httpHost":"\uD83D\uDE00""#); // valid surrogate pair emoji host
    add_cfg(&mut samples, r#""httpHost":"\ud83d\ude00x""#); // lowercase hex surrogate pair + x
    add_cfg(&mut samples, r#""bypass":"pre\uD83D\uDE00post""#); // valid emoji in bypass
    add_cfg(&mut samples, r#""bypass":"\uD83D\uDE00\uD800""#); // valid pair then trailing lone high
    add_st(&mut samples, r#""pending":{"preBatch":{},"planned":{},"attemptedItems":[],"backupName":"\uD800"}"#);
    add_st(&mut samples, r#""pending":{"preBatch":{},"planned":{},"attemptedItems":["\uD800"]}"#);

    // Known StoredValueDto fields and unknown fields inside map entry objects:
    add_st(&mut samples, r#""lastWritten":{"HTTP_PROXY":{"kind":1,"exists":false,"note":"\uD800"}},"owned":false"#); // entry fails allowMissing false anyway
    add_st(&mut samples, r#""lastWritten":{"HTTP_PROXY":{"kind":1,"protectedValue":"\uD800","exists":true}}"#); // protectedValue unpaired surrogate -> ciphertext unprotect fails -> corrupted
    add_st(&mut samples, r#""lastWritten":{"HTTP_PROXY":{"kind":1,"exists":false},"\uD800bad":null}"#); // lone surrogate in map key

    // D. DPAPI authProtected credentials JSON unknown vs known fields with surrogates (real DPAPI cross-language).
    let dp = DpapiProtector::new();
    let make_cfg_with_auth = |cred_plain: &str| -> String {
        let ap = dp.protect(cred_plain).unwrap();
        let ap_json = serde_json::to_string(&ap).unwrap();
        "{\"version\":2,\"httpHost\":\"127.0.0.1\",\"httpPort\":\"7890\",\"socksHost\":\"localhost\",\"socksPort\":\"1080\",\"bypass\":\"\",\"scheme\":\"socks5h\",\"theme\":\"system\"".to_string()
            + ",\"authProtected\":" + &ap_json + "}"
    };
    samples.push(("config", make_cfg_with_auth(r#"{"u":"user1","p":"pass1","future":"\uD800","nested":{"s":"\uDC00"}}"#)));
    samples.push(("config", make_cfg_with_auth(r#"{"u":"\uD800","p":"x"}"#)));
    samples.push(("config", make_cfg_with_auth(r#"{"u":"\uD83D\uDE00","p":"p中文"}"#)));
    samples.push(("config", make_cfg_with_auth(r#"{"u":"ok","p":"ok","bad\uD800key":1}"#)));
    // pending.previousConfig authProtected validation with unknown surrogate value vs known bad value:
    let pc_ap_ok = serde_json::to_string(&dp.protect(r#"{"u":"pu","p":"pp","extra":"\uD800"}"#).unwrap()).unwrap();
    add_st(&mut samples, &format!("\"pending\":{{\"preBatch\":{{}},\"planned\":{{}},\"attemptedItems\":[],\"previousConfig\":{{\"httpHost\":\"h\",\"httpPort\":\"1\",\"socksHost\":\"s\",\"socksPort\":\"2\",\"scheme\":\"socks5h\",\"bypass\":\"\",\"theme\":\"system\",\"authProtected\":{pc_ap_ok}}}}}}}"));

    // E. Lexical invalid escapes / raw control chars / trailing commas / bad syntax (must reject both sides).
    add_st(&mut samples, r#""future":"\q""#);
    add_st(&mut samples, r#""future":"\x41""#);
    add_st(&mut samples, r#""future":"\u12""#);
    add_st(&mut samples, r#""future":"\uZZZZ""#);
    add_st(&mut samples, r#""future":"\U0041""#);
    add_cfg(&mut samples, r#""httpHost":"\q""#);
    add_st(&mut samples, &("{\"version\":1,\"revision\":7,\"owned\":false,\"lastWritten\":{},\"future\":\"raw".to_string() + "\n" + "newline\"}"));
    add_st(&mut samples, &("{\"version\":1,\"revision\":7,\"owned\":false,\"lastWritten\":{},\"future\":\"raw".to_string() + "\t" + "tab\"}"));
    samples.push(("state", "{\"version\":1,\"revision\":7,\"owned\":false,\"lastWritten\":{},\"bad\\qkey\":1}".to_string()));
    samples.push(("state", "{\"version\":1,\"revision\":7,\"owned\":false,\"lastWritten\":{},}".to_string()));
    add_st(&mut samples, r#""future":"unclosed"#);
    samples.push(("config", "{\"version\":2,'httpHost':'single-quote'}".to_string()));
    let bad_cred_ap = serde_json::to_string(&dp.protect(r#"{"u":"a\q","p":"b"}"#).unwrap()).unwrap();
    add_cfg(&mut samples, &format!("\"authProtected\":{bad_cred_ap}"));

    // F. Quiet JsonDocument samples (lone surrogates in unknown values/keys skipped, escaped revision key, depth).

    add_q(&mut samples, r#"{"revision":3,"future":"\uD800"}"#);
    add_q(&mut samples, r#"{"revision":4,"future":"\uDC00"}"#);
    add_q(&mut samples, r#"{"\u0072evision":5}"#);
    add_q(&mut samples, r#"{"bad\uD800key":"\uD800","revision":9}"#);
    add_q(&mut samples, r#"{"bad\uD800key":123,"revision":11}"#);
    add_q(&mut samples, r#"{"revision":-0,"future":"\uD800"}"#);
    add_q(&mut samples, r#"{"revision":1e2,"future":"\uD800"}"#);
    add_q(&mut samples, r#"{"revision":"7","future":"\uD800"}"#);
    add_q(&mut samples, r#"{"revision":3,"revision":12,"future":"\uD800"}"#);
    add_q(&mut samples, r#"{"revision":12,"revision":3}"#);
    add_q(&mut samples, r#"{"revision":15,"future":{"deep":["\uD800","\uDC00",1e400]}}"#);
    add_q(&mut samples, r#"{"Revision":6}"#);
    add_q(&mut samples, r#"{"revision":-3}"#);
    add_q(&mut samples, r#"{"revision":9223372036854775807}"#);
    add_q(&mut samples, &("{\"revision\":21,\"extra\":".to_string() + &"[".repeat(63) + &"]".repeat(63) + "}"));
    add_q(&mut samples, &("{\"revision\":22,\"extra\":".to_string() + &"[".repeat(64) + &"]".repeat(64) + "}"));

    // G. Map entry duplicates & case-distinct map keys (item 4 live C# checks).
    let sv_miss = "{\"exists\":false,\"kind\":1,\"protectedValue\":null}";
    let entry_http = format!("\"HTTP_PROXY\":{sv_miss}");
    let pre_null_then = "\"HTTP_PROXY\":null,".to_string() + &entry_http;
    let mk_pend_map = |pre: &str, plan: &str| -> String {
        "{\"version\":1,\"revision\":4,\"owned\":false,\"lastWritten\":{},\"pending\":{\"preBatch\":{"
            .to_string() + pre + "},\"planned\":{" + plan + "},\"attemptedItems\":[]}}"
    };
    samples.push(("state", mk_pend_map(&pre_null_then, &entry_http)));
    samples.push(("state", mk_pend_map(&entry_http, &pre_null_then)));
    samples.push(("state", mk_pend_map(&(entry_http.clone() + ",\"HTTP_PROXY\":null"), &entry_http)));
    samples.push(("state", mk_pend_map(&("\"http_proxy\":null,".to_string() + &entry_http), &entry_http)));
    samples.push(("state", mk_pend_map(&entry_http, &("\"http_proxy\":null,".to_string() + &entry_http))));
    // Escaped map key "HTTP_PROXY" via \u005F
    samples.push(("state", mk_pend_map("\"HTTP\\u005FPROXY\":null,\"HTTP_PROXY\":{\"exists\":false,\"kind\":1,\"protectedValue\":null}", &entry_http)));
    samples.push(("state", mk_pend_map("\"HTTP\\u005FPROXY\":{\"exists\":false,\"kind\":1,\"protectedValue\":null}", &entry_http)));
    // lastWritten exact duplicate with owned=true and valid 4-key snapshot, exists=true protected value
    let prot_val = dp.protect("http://matrix:1").unwrap();
    let sv_ex = format!("{{\"exists\":true,\"kind\":1,\"protectedValue\":\"{prot_val}\"}}");
    let snap4 = format!("\"HTTP_PROXY\":{sv_miss},\"HTTPS_PROXY\":{sv_miss},\"ALL_PROXY\":{sv_miss},\"NO_PROXY\":{sv_miss}");
    samples.push(("state", "{\"version\":1,\"owned\":true,\"lastWritten\":{\"HTTP_PROXY\":null,\"HTTP_PROXY\":".to_string() + &sv_ex + "},\"snapshot\":{" + &snap4 + "}}"));
    samples.push(("state", "{\"version\":1,\"owned\":true,\"lastWritten\":{\"HTTP_PROXY\":".to_string() + &sv_ex + ",\"HTTP_PROXY\":null},\"snapshot\":{" + &snap4 + "}}"));
    // snapshot exact duplicate null-then-valid and valid-then-null (clean concatenation)
    let snap4_dup_first = format!("\"HTTP_PROXY\":null,{snap4}");
    samples.push(("state", "{\"version\":1,\"owned\":true,\"lastWritten\":{},\"snapshot\":{".to_string() + &snap4_dup_first + "}}"));
    let snap_first_obj = format!("\"HTTP_PROXY\":{sv_miss}");
    let snap4_dup_last = format!("{snap_first_obj},\"HTTP_PROXY\":null,\"HTTPS_PROXY\":{sv_miss},\"ALL_PROXY\":{sv_miss},\"NO_PROXY\":{sv_miss}");
    samples.push(("state", "{\"version\":1,\"owned\":true,\"lastWritten\":{},\"snapshot\":{".to_string() + &snap4_dup_last + "}}"));

    assert!(samples.len() >= 60, "matrix needs at least 60 samples, got {}", samples.len());
    println!("MATRIX_SAMPLE_COUNT={}", samples.len());

    let samples_json: Vec<serde_json::Value> = samples
        .iter()
        .map(|(k, j)| serde_json::json!({ "kind": k, "json": j }))
        .collect();
    let c_job = serde_json::json!({ "workDir": g_cs.data_dir.to_string_lossy(), "samples": samples_json });
    let c_out = oracle.run_json("json_matrix", &c_job);
    let c_results = c_out["results"].as_array().expect("matrix results array");
    assert_eq!(c_results.len(), samples.len());

    // Run Rust equivalents on real PhysicalFileStore + real DpapiProtector in isolated temp dirs.
    let rs_st = g_rs.data_dir.join("st");
    let rs_cfg = g_rs.data_dir.join("cfg");
    std::fs::create_dir_all(&rs_st).unwrap();
    std::fs::create_dir_all(&rs_cfg).unwrap();

    for (i, ((kind, json_str), c_res)) in samples.iter().zip(c_results.iter()).enumerate() {
        match *kind {
            "state" => {
                std::fs::write(rs_st.join("state.json"), json_str.as_bytes()).unwrap();
                let e = ProxyEngine::new(
                    Box::new(LockedEnvironmentStore),
                    Box::new(NullEnvironmentBroadcaster),
                    Box::new(DpapiProtector::new()),
                    Box::new(PhysicalFileStore::new()),
                    rs_st.clone(),
                    "Environment",
                    EngineOptions::default(),
                );
                let v = e.refresh(None);
                assert_eq!(v.state_corrupted, c_res["corrupted"].as_bool().unwrap(), "matrix #{i} state_corrupted mismatch");
                if !v.state_corrupted {
                    assert_eq!(v.revision, c_res["revision"].as_i64().unwrap(), "matrix #{i} state revision mismatch");
                }
            }
            "config" => {
                std::fs::write(rs_cfg.join("config.json"), json_str.as_bytes()).unwrap();
                let e = ProxyEngine::new(
                    Box::new(LockedEnvironmentStore),
                    Box::new(NullEnvironmentBroadcaster),
                    Box::new(DpapiProtector::new()),
                    Box::new(PhysicalFileStore::new()),
                    rs_cfg.clone(),
                    "Environment",
                    EngineOptions::default(),
                );
                let v = e.refresh(None);
                assert_eq!(v.config_corrupted, c_res["corrupted"].as_bool().unwrap(), "matrix #{i} config_corrupted mismatch");
                assert_eq!(v.has_saved_config, c_res["hasSavedConfig"].as_bool().unwrap(), "matrix #{i} has_saved_config mismatch");
                assert_eq!(
                    v.saved_config.http_address.host.encode_utf16().count() as i64,
                    c_res["hostUtf16Len"].as_i64().unwrap(),
                    "matrix #{i} host UTF-16 length mismatch"
                );
            }
            "quiet" => {
                let csharp_rev = c_res["revision"].as_i64().unwrap();
                let ok = run_quiet_baseline_match(&g_rs.data_dir.join("quiet"), i, json_str, csharp_rev);
                assert!(ok, "matrix #{i} quiet revision mismatch vs C# quiet revision value");
            }
            _ => unreachable!(),
        }
    }
    g_cs.verify_real_untouched();
    g_rs.verify_real_untouched();
}

// ---------------------------------------------------------------------------
// Round-4 review items 1 (Exit(43) pre-Move crash with foreign .bak) and 2 (NameEquals quiet matrix)
// ---------------------------------------------------------------------------

#[test]
fn review_r4_01_csharp_exit43_before_move_foreign_bak_rust_recovery_safe() {
    let oracle = OracleRunner::new();
    let g = IsoGuard::new("exit43");

    // Original config.json on real disk is CORRUPTED (so Apply creates backupName and moves it to .bak).
    let orig_corrupt_bytes = b"{ ORIGINAL_CORRUPT_BEFORE_MOVE_314159 }";
    std::fs::write(g.data_dir.join("config.json"), orig_corrupt_bytes).unwrap();

    // Pure config-only disable draft: preBatch/planned empty so Phase A pending journal write is the
    // last state.json write right before files.Move(configPath, backupFullPath).
    let dis_draft = ProxyConfig { enabled: false, ..ProxyConfig::initial() };
    const FOREIGN_BAK: &str = "FOREIGN_PREEXISTING_BAK_PAYLOAD_NOT_USER_CONFIG_888";

    let mut job = g.base_job();
    job["config"] = config_to_json(&dis_draft);
    job["foreignBakContent"] = serde_json::Value::String(FOREIGN_BAK.to_string());
    let job_path = oracle.dir.join(format!("exit43-job-{}.json", unique_tag()));
    std::fs::write(&job_path, serde_json::to_vec(&job).unwrap()).unwrap();
    let mut cmd = base_command();
    cmd.arg("run")
        .arg("--file")
        .arg(&oracle.cs_path)
        .arg("--")
        .arg("crash_before_move_exit")
        .arg(&job_path);
    let out = ChildGuard::spawn(cmd).wait_with_timeout(Duration::from_secs(90));
    let _ = std::fs::remove_file(&job_path);
    assert_eq!(out.status.code(), Some(43), "C# child must hard-exit with 43 after Phase A and foreign .bak, before Move");

    // Verify real disk crash-before-Move layout: original config.json still at configPath, foreign .bak present.
    assert_eq!(
        std::fs::read(g.data_dir.join("config.json")).unwrap(),
        orig_corrupt_bytes,
        "Move never happened: original config.json still byte-identical at configPath"
    );
    let st_before: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(g.data_dir.join("state.json")).unwrap()).unwrap();
    assert!(st_before["pending"].is_object(), "durable Phase A pending persisted on real disk");
    let bak_name = st_before["pending"]["backupName"].as_str().unwrap().to_string();
    let bak_path = g.data_dir.join(&bak_name);
    assert!(bak_path.exists(), "foreign .bak planted at exact pending.backupName path");
    assert_eq!(std::fs::read(&bak_path).unwrap(), FOREIGN_BAK.as_bytes());

    // Rust loads the crashed disk state and runs recover_pending(): must succeed, keep original bytes,
    // and never move foreign .bak into config.json.
    let rust_e = ProxyEngine::new(
        Box::new(RegistryEnvironmentStore::new(&g.env_subkey).unwrap()),
        Box::new(NullEnvironmentBroadcaster),
        Box::new(DpapiProtector::new()),
        Box::new(PhysicalFileStore::new()),
        g.data_dir.clone(),
        &g.env_subkey,
        EngineOptions::default(),
    );
    let v0 = rust_e.refresh(None);
    assert!(v0.needs_recovery && !v0.state_corrupted);

    let rec = rust_e.recover_pending();
    assert!(rec.is_success(), "Rust RecoverPending must return Success: {}", rec.message);
    assert!(!rec.rolled_back);
    assert_eq!(
        std::fs::read(g.data_dir.join("config.json")).unwrap(),
        orig_corrupt_bytes,
        "original config.json bytes identical to pre-crash original"
    );
    assert!(bak_path.exists(), "foreign .bak left untouched on disk (not moved/deleted)");
    assert_eq!(std::fs::read(&bak_path).unwrap(), FOREIGN_BAK.as_bytes());
    let v1 = rust_e.reload_saved(None);
    assert!(!v1.needs_recovery && !v1.state_corrupted, "pending cleared, state.json valid and readable");

    // Idempotent second recover when pending is already cleared.
    let rec2 = rust_e.recover_pending();
    assert!(rec2.is_success() && rec2.message == "当前没有需要恢复的环境更改。");
    assert_eq!(std::fs::read(g.data_dir.join("config.json")).unwrap(), orig_corrupt_bytes);
    assert_eq!(std::fs::read(&bak_path).unwrap(), FOREIGN_BAK.as_bytes());
    g.verify_real_untouched();
}

#[test]
fn review_r4_02_quiet_nameequals_live_csharp_matrix() {
    let oracle = OracleRunner::new();
    let g_rs = IsoGuard::new("nameequals-rs");

    // Raw inner JSON key strings (escape sequences kept literally via raw strings r#"..."#).
    let keys = [
        r"\uD800", r"\uD800x", r"\uD800xx", r"\uD800xxx", r"\uD800xxxx", r"\uD800xxxxx", r"\uD800xxxxxx",
        r"rev\uD800x", r"rev\uD800xx", r"rev\uD800xxx", r"rev\uD800xxxx",
        r"xyz\uD800xxxx", r"revisio\uD800", r"revision\uD800", r"revisio\uD800n", r"revision\uD800x",
        r"rev\uDC00xxxx", r"r\uD800vision", r"r\uD800", r"revis\uD800ion", r"revisX\uD800ion",
        r"\u0072evision", r"\u0072\u0065vision", r"rev\u0069sion", r"\u0072evisio\u006E", r"revisio\u006E",
        "Revision", "REVISION", r"\u0052evision",
        "revision", "revisionx", "revisio", "revisiom", "RevisioN",
        r#"a\"b\uD800"#, r"a\\b\uD800", r"\/", r"\/revision", r"\u002Frevision",
        r"\u0061bcdefg", "1234567", "123456", "12345678",
        "évision", "évisio", r"\u00E9vision", r"revisi\u00F6n",
        r"\uD83D\uDE00x", r"re\uD83D\uDE00", r"abcdef\uD83D\uDE00",
        "éérevision", // multi-byte UTF-8 raw key
    ];

    let mut docs: Vec<String> = Vec::new();
    for key in keys {
        // Bad/different key AFTER valid numeric revision: value can be number or false to probe TryGetInt64 path.
        docs.push("{\"revision\":7,\"".to_string() + key + "\":false}");
        docs.push("{\"revision\":7,\"".to_string() + key + "\":33}");
        // Bad/different key BEFORE valid revision: revision is visited first in reverse -> must return 7 unless revision itself key.
        docs.push("{\"".to_string() + key + "\":false,\"revision\":7}");
    }

    // Escaped keys that decode exactly to "revision" -> must match target and read their value!
    for ek in [r"\u0072evision", r"\u0072\u0065vision", r"rev\u0069sion", r"revisio\u006E", r"\u0072evisio\u006E"] {
        docs.push("{\"".to_string() + ek + "\":19}");
        docs.push("{\"revision\":7,\"".to_string() + ek + "\":23}"); // later matching key wins -> 23
        docs.push("{\"".to_string() + ek + "\":false}"); // matches key but value non-number -> TryGetInt64 throws -> 0
    }

    // Matched "revision" value token kinds: TryGetInt64 semantics (non-number throws -> catch 0; non-int number -> false -> 0).
    for val in ["false", "true", "null", "\"7\"", "7.0", "1e2", "1.5", "-0", "-9", "0", "9223372036854775807", "9223372036854775808"] {
        docs.push("{\"revision\":".to_string() + val + "}");
    }
    // Duplicate exact "revision" properties: last property wins before evaluation.
    docs.push("{\"revision\":3,\"revision\":9}".to_string());
    docs.push("{\"revision\":9,\"revision\":3}".to_string());
    docs.push("{\"revision\":9,\"revision\":\"bad\"}".to_string()); // last value bad -> 0, not fallback to 9!
    // Root not a JSON object -> TryGetProperty throws InvalidOperationException -> outer catch returns 0.
    for root in ["[]", "123", "\"abc\"", "null", "true", "{\"a\":[1,2,{\"b\":\"\\uD800\"}]}"] {
        docs.push(root.to_string());
    }

    let samples: Vec<serde_json::Value> = docs
        .iter()
        .map(|d| serde_json::json!({ "kind": "quiet", "json": d }))
        .collect();
    println!("NAMEEQUALS_CASE_COUNT={}", docs.len());
    let c_job = serde_json::json!({ "workDir": g_rs.data_dir.to_string_lossy(), "samples": samples });
    let c_out = oracle.run_json("json_matrix", &c_job);
    let c_results = c_out["results"].as_array().expect("quiet matrix results");
    assert_eq!(c_results.len(), docs.len());

    for (i, (doc, c_res)) in docs.iter().zip(c_results.iter()).enumerate() {
        let csharp_rev = c_res["revision"].as_i64().unwrap();
        assert!(
            run_quiet_baseline_match(&g_rs.data_dir.join("quiet"), i, doc, csharp_rev),
            "NameEquals quiet mismatch at case #{i} (C# quiet rev = {csharp_rev})"
        );
    }
    g_rs.verify_real_untouched();
}
