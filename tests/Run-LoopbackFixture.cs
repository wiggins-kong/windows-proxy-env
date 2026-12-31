#!/usr/bin/env dotnet
#:property TargetFramework=net10.0-windows10.0.19041.0
#:include ../tests/LoopbackFixture.cs
using ProxyEnv.Testing;
using System.Security.Cryptography.X509Certificates;
using System.Collections.Generic;
using System;
using System.IO;
using System.Text;
using System.Text.Json;
using System.Threading;

if (args.Length < 2) { Console.Error.WriteLine("Usage: Run-LoopbackFixture <fixtureDir> <loopbackConfigPath>"); return 2; }
string fixtureDir = Path.GetFullPath(args[0]);
string loopbackCfg = Path.GetFullPath(args[1]);
string tempRoot = Path.GetFullPath(Path.GetTempPath());
if (!fixtureDir.StartsWith(tempRoot, StringComparison.OrdinalIgnoreCase) ||
    !loopbackCfg.StartsWith(tempRoot, StringComparison.OrdinalIgnoreCase))
{
    Console.Error.WriteLine("Fixture paths must be under TEMP."); return 3;
}

Directory.CreateDirectory(fixtureDir);
string? cfgParent = Path.GetDirectoryName(loopbackCfg);
if (!string.IsNullOrEmpty(cfgParent)) Directory.CreateDirectory(cfgParent);

using var fixture = new LoopbackFixture();
string caPath = Path.Combine(fixtureDir, "ca.cer");
File.WriteAllBytes(caPath, fixture.PublicCaCert.Export(X509ContentType.Cert));

File.WriteAllText(loopbackCfg,
    "{\"targetUrl\":\"https://localhost:" + fixture.TargetPort + "/generate_204\",\"caCertPath\":\"" +
    caPath.Replace("\\", "\\\\") + "\",\"expectedStatus\":204,\"timeoutMs\":6000}");

File.WriteAllText(Path.Combine(fixtureDir, "creds.json"),
    "{\"u\":\"" + fixture.ExpectedUsername + "\",\"p\":\"" + fixture.ExpectedPassword + "\"}");

WriteAtomic(Path.Combine(fixtureDir, "ready.json"),
    "{\"targetPort\":" + fixture.TargetPort +
    ",\"untrustedTargetPort\":" + fixture.UntrustedTargetPort +
    ",\"httpProxyPort\":" + fixture.HttpProxyPort +
    ",\"socksProxyPort\":" + fixture.SocksProxyPort + "}");

string statsPath = Path.Combine(fixtureDir, "stats.json");
string controlPath = Path.Combine(fixtureDir, "control.json");
string stopPath = Path.Combine(fixtureDir, "stop.signal");
DateTime lastControlWrite = DateTime.MinValue;
var sw = System.Diagnostics.Stopwatch.StartNew();

while (!File.Exists(stopPath))
{
    try
    {
        if (File.Exists(controlPath))
        {
            var wt = File.GetLastWriteTimeUtc(controlPath);
            if (wt > lastControlWrite)
            {
                lastControlWrite = wt;
                ApplyControl(fixture, File.ReadAllText(controlPath, Encoding.UTF8));
            }
        }
        if (sw.ElapsedMilliseconds >= 150)
        {
            sw.Restart();
            WriteAtomic(statsPath, fixture.GetStatsJson());
        }
    }
    catch { }
    Thread.Sleep(50);
}

WriteAtomic(statsPath, fixture.GetStatsJson());
return 0;

static void ApplyControl(LoopbackFixture f, string json)
{
    using var doc = JsonDocument.Parse(json);
    var r = doc.RootElement;
    if (r.TryGetProperty("httpRequireAuth", out var v1) && v1.ValueKind is JsonValueKind.True or JsonValueKind.False) f.HttpRequireAuth = v1.GetBoolean();
    if (r.TryGetProperty("httpRejectAuth", out var v2) && v2.ValueKind is JsonValueKind.True or JsonValueKind.False) f.HttpRejectAuth = v2.GetBoolean();
    if (r.TryGetProperty("httpStatusOverride", out var v3) && v3.ValueKind == JsonValueKind.Number) f.HttpStatusOverride = v3.GetInt32();
    if (r.TryGetProperty("httpDelayMs", out var v4) && v4.ValueKind == JsonValueKind.Number) f.HttpDelayMs = v4.GetInt32();
    if (r.TryGetProperty("socksAuthMode", out var v5) && v5.ValueKind == JsonValueKind.String &&
        Enum.TryParse<LoopbackSocksAuthMode>(v5.GetString(), true, out var am)) f.SocksAuthMode = am;
    if (r.TryGetProperty("socksReplyCodeOverride", out var v6) && v6.ValueKind == JsonValueKind.Number) f.SocksReplyCodeOverride = v6.GetInt32();
    if (r.TryGetProperty("socksDelayMs", out var v7) && v7.ValueKind == JsonValueKind.Number) f.SocksDelayMs = v7.GetInt32();
    if (r.TryGetProperty("socksBadVersion", out var v8) && v8.ValueKind is JsonValueKind.True or JsonValueKind.False) f.SocksBadVersion = v8.GetBoolean();
    if (r.TryGetProperty("targetMode", out var v9) && v9.ValueKind == JsonValueKind.String &&
        Enum.TryParse<LoopbackTargetMode>(v9.GetString(), true, out var tm)) f.TargetMode = tm;
    if (r.TryGetProperty("targetStatusCode", out var v10) && v10.ValueKind == JsonValueKind.Number) f.TargetStatusCode = v10.GetInt32();
}

static void WriteAtomic(string path, string content)
{
    string tmp = path + "." + Guid.NewGuid().ToString("N") + ".tmp";
    try
    {
        File.WriteAllText(tmp, content, new UTF8Encoding(false));
        File.Move(tmp, path, true);
    }
    catch { try { if (File.Exists(tmp)) File.Delete(tmp); } catch { } }
}
