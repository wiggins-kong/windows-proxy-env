#!/usr/bin/env dotnet
#:property TargetFramework=net10.0-windows10.0.19041.0
#:include ../src/ProxyEnv.App/ProxyConfig.cs
#:include ../src/ProxyEnv.App/Core/EnvPrimitives.cs
#:include ../src/ProxyEnv.App/Core/PlatformAdapters.cs
#:include ../src/ProxyEnv.App/Core/ProxyEngine.cs
#:include ../src/ProxyEnv.App/Core/ProxyTester.cs
#:include ../tests/LoopbackFixture.cs
using ProxyEnv;
using ProxyEnv.Testing;
using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Net;
using System.Net.NetworkInformation;
using System.Net.Sockets;
using System.Security.Cryptography;
using System.Security.Cryptography.X509Certificates;
using System.Text;
using System.Text.Json;
using System.Threading;
using System.Threading.Tasks;

return await TesterTests.RunAllAsync();

internal static class TesterTests
{
    private static int passed;
    private static readonly ProxyTester Tester = new();

    public static async Task<int> RunAllAsync()
    {
        Console.OutputEncoding = Encoding.UTF8;
        var realEnvBefore = RealHkcuFingerprint();

        await Run("1. HTTP CONNECT + HTTPS target works with draft auth, only enabled channels tested", HttpConnectHappyAndOnlyEnabled);
        await Run("2. HTTP proxy auth failure 407 / wrong password / no default creds / no secrets leaked", HttpAuthFailures);
        await Run("3. HTTP connect failure / 502 / timeout / cancel / no direct fallback / redirect & status rules", HttpFailureTimeoutCancelRedirect);
        await Run("4. Platform TLS strict by default; CustomRootTrust real chain check; policy guards block public custom CA", TlsPolicyAndGuards);
        await Run("5. SOCKS5 local vs SOCKS5h proxy DNS (ATYP 1 vs ATYP 3) and TLS hostname verification", SocksDnsSemantics);
        await Run("6. SOCKS5 RFC1929 auth success (incl UTF-8) / failure / method mismatch without leaks", SocksAuthModes);
        await Run("7. SOCKS connect failures / protocol errors / timeout / cancel / channel independence", SocksFailuresAndIndependence);
        await Run("8. Reads draft snapshot only; engine startup/apply/test never write env/config or auto-test", NoSideEffectsAndDraftOnly);
        await Run("9. Target resolver: production fixed, isolated loopback-only fail-closed, path containment", TargetResolverPolicy);
        await Run("10. SOCKS strict method negotiation (no creds when Auth=false, no unauth when Auth=true, RFC1929 version)", SocksStrictMethodNegotiation);
        await Run("11. Loopback fixture mode blocks non-loopback proxy endpoints before network, other channels continue", LoopbackProxyHostEnforcement);
        await Run("12. SOCKS tunnel HTTP response requires complete headers + valid HTTP/1.x status line", SocksHttpResponseSyntax);

        var realEnvAfter = RealHkcuFingerprint();
        Check(realEnvBefore.SequenceEqual(realEnvAfter), "real HKCU\\Environment unchanged after all connection tests");
        Console.WriteLine($"Real HKCU\\Environment unchanged: True (value count {realEnvBefore.Length}).");
        Console.WriteLine($"All {passed} ProxyTester checks passed.");
        return 0;
    }

    private static async Task Run(string name, Func<Task> test)
    {
        await test();
        passed++;
        Console.WriteLine("[PASS] " + name);
    }

    private static void Check(bool condition, string scenario)
    {
        if (!condition) throw new Exception("Assertion failed: " + scenario);
    }

    private static string[] RealHkcuFingerprint()
    {
        using var key = Microsoft.Win32.Registry.CurrentUser.OpenSubKey("Environment", false);
        if (key == null) return [];
        var list = new List<string>();
        foreach (var n in key.GetValueNames().OrderBy(x => x, StringComparer.Ordinal))
        {
            var kind = key.GetValueKind(n);
            string s = (kind == Microsoft.Win32.RegistryValueKind.String || kind == Microsoft.Win32.RegistryValueKind.ExpandString)
                ? key.GetValue(n, "", Microsoft.Win32.RegistryValueOptions.DoNotExpandEnvironmentNames) as string ?? "" : "nonstring";
            list.Add(n + ":" + Convert.ToHexString(SHA256.HashData(Encoding.UTF8.GetBytes(((int)kind) + s))));
        }
        return list.ToArray();
    }

    private static int IntStat(LoopbackFixture f, string name)
    {
        using var doc = JsonDocument.Parse(f.GetStatsJson());
        return doc.RootElement.GetProperty(name).GetInt32();
    }

    private static string[] StringArrayStat(LoopbackFixture f, string name)
    {
        using var doc = JsonDocument.Parse(f.GetStatsJson());
        return doc.RootElement.GetProperty(name).EnumerateArray().Select(x => x.GetString()!).ToArray();
    }

    private static int IntArrayLast(LoopbackFixture f, string name)
    {
        using var doc = JsonDocument.Parse(f.GetStatsJson());
        var arr = doc.RootElement.GetProperty(name).EnumerateArray().ToArray();
        return arr.Length == 0 ? -1 : arr[^1].GetInt32();
    }

    private static int ClosedLoopbackPort()
    {
        var l = new TcpListener(IPAddress.Loopback, 0);
        l.Start();
        int p = ((IPEndPoint)l.LocalEndpoint).Port;
        l.Stop();
        return p;
    }

    private static ProxyTestTarget LoopbackTarget(LoopbackFixture f, string host = "127.0.0.1", int? port = null, int? timeoutMs = null) =>
        new(new Uri($"https://{host}:{port ?? f.TargetPort}/generate_204"), HttpStatusCode.NoContent,
            f.PublicCaCert, true, TimeSpan.FromMilliseconds(timeoutMs ?? 8000));

    private static ProxyConfig HttpOnlyDraft(LoopbackFixture f) =>
        new(true, true, new Endpoint("127.0.0.1", f.HttpProxyPort.ToString()), false, "socks5h", true,
            new Endpoint("localhost", "7890"), "localhost", true, f.ExpectedUsername, f.ExpectedPassword);

    private static ProxyConfig SocksOnlyDraft(LoopbackFixture f, string scheme = "socks5h") =>
        new(true, false, new Endpoint("127.0.0.1", "7890"), true, scheme, false,
            new Endpoint("127.0.0.1", f.SocksProxyPort.ToString()), "localhost", false, "", "");

    private static async Task HttpConnectHappyAndOnlyEnabled()
    {
        using var f = new LoopbackFixture();
        var draft = HttpOnlyDraft(f);
        Check(ProxyTester.CanRunTest(draft), "HTTP draft can run test");

        var results = await Tester.RunAsync(draft, LoopbackTarget(f), CancellationToken.None);
        Check(results.Count == 1 && results[0].Channel == ProxyTestChannel.Http, "only enabled HTTP channel tested");
        Check(results[0].Success && results[0].FailureKind == null, "HTTP CONNECT to HTTPS target succeeded: " + results[0].Summary);
        Check(results[0].Summary.Contains("通过") && results[0].Summary.Contains("ms"), "success summary has latency ms");
        Check(IntStat(f, "httpTunnels") == 1, "one HTTP tunnel opened");
        Check(IntStat(f, "httpAuthRejected") >= 1, "server issued 407 challenge before Basic retry");
        Check(IntStat(f, "socksAccepted") == 0, "disabled SOCKS proxy untouched");
        Check(IntStat(f, "targetRequests") == 1, "target got exactly one HTTPS request");
        Check(IntStat(f, "targetSawProxyAuth") == 0, "proxy credentials not leaked inside TLS to target");
        Check(!results[0].ToString().Contains(f.ExpectedPassword), "result ToString leaks no password");
    }

    private static async Task HttpAuthFailures()
    {
        using var f = new LoopbackFixture();
        var wrong = HttpOnlyDraft(f) with { Password = "WrongPass_99" };
        var r1 = (await Tester.RunAsync(wrong, LoopbackTarget(f), CancellationToken.None))[0];
        Check(!r1.Success && r1.FailureKind == ProxyTestFailureKind.AuthFailed, "wrong password classified AuthFailed");
        Check(r1.Summary.Contains("407") && r1.Summary.Contains("认证失败"), "407 auth failure summary clear");
        Check(!r1.Summary.Contains("WrongPass_99") && !r1.Summary.Contains(f.ExpectedUsername), "auth failure summary has no credentials");
        Check(IntStat(f, "httpTunnels") == 0 && IntStat(f, "targetRequests") == 0, "wrong password never opens tunnel or reaches target");

        var noAuth = HttpOnlyDraft(f) with { Auth = false, Username = "", Password = "" };
        var r2 = (await Tester.RunAsync(noAuth, LoopbackTarget(f), CancellationToken.None))[0];
        Check(r2.FailureKind == ProxyTestFailureKind.AuthFailed, "proxy requiring auth without creds fails AuthFailed (no default Windows creds sent)");

        f.HttpRejectAuth = true;
        var r3 = (await Tester.RunAsync(HttpOnlyDraft(f), LoopbackTarget(f), CancellationToken.None))[0];
        Check(r3.FailureKind == ProxyTestFailureKind.AuthFailed, "server always rejecting auth returns AuthFailed");
    }

    private static async Task HttpFailureTimeoutCancelRedirect()
    {
        // Closed proxy port -> ConnectFailed and NO direct fallback to target.
        using (var f = new LoopbackFixture())
        {
            int closed = ClosedLoopbackPort();
            var d = HttpOnlyDraft(f) with { HttpAddress = new Endpoint("127.0.0.1", closed.ToString()), Auth = false };
            var r = (await Tester.RunAsync(d, LoopbackTarget(f), CancellationToken.None))[0];
            Check(r.FailureKind == ProxyTestFailureKind.ConnectFailed && !r.Success, "closed proxy port classified ConnectFailed");
            Check(r.Summary.StartsWith("连接失败"), "connect failure summary labeled 连接失败");
            Check(IntStat(f, "targetRequests") == 0, "target never contacted directly on proxy failure (no fallback)");
        }

        // Proxy CONNECT 502 -> ConnectFailed (tunnel refused), not target result.
        using (var f = new LoopbackFixture())
        {
            f.HttpRequireAuth = false;
            f.HttpStatusOverride = 502;
            var r = (await Tester.RunAsync(HttpOnlyDraft(f) with { Auth = false }, LoopbackTarget(f), CancellationToken.None))[0];
            Check(r.FailureKind == ProxyTestFailureKind.ConnectFailed, "HTTP 502 CONNECT rejection classified ConnectFailed");
            Check(IntStat(f, "targetRequests") == 0, "no direct target contact on 502 proxy failure");
        }

        // Timeout vs user cancel.
        using (var f = new LoopbackFixture())
        {
            f.HttpRequireAuth = false;
            f.HttpDelayMs = 10000;
            var sw = System.Diagnostics.Stopwatch.StartNew();
            var rTimeout = (await Tester.RunAsync(HttpOnlyDraft(f) with { Auth = false }, LoopbackTarget(f, timeoutMs: 600), CancellationToken.None))[0];
            sw.Stop();
            Check(rTimeout.FailureKind == ProxyTestFailureKind.Timeout && rTimeout.Summary.Contains("超时"), "delay beyond total timeout classified Timeout");
            Check(sw.ElapsedMilliseconds < 5000, "timeout honored promptly");

            using var userCts = new CancellationTokenSource(TimeSpan.FromMilliseconds(150));
            var rCancel = (await Tester.RunAsync(HttpOnlyDraft(f) with { Auth = false }, LoopbackTarget(f, timeoutMs: 8000), userCts.Token))[0];
            Check(rCancel.FailureKind == ProxyTestFailureKind.Cancelled && rCancel.Summary == "已取消", "user cancellation classified Cancelled distinct from Timeout");

            int acceptedBefore = IntStat(f, "httpAccepted");
            using var preCanceled = new CancellationTokenSource();
            preCanceled.Cancel();
            var rPre = await Tester.RunAsync(HttpOnlyDraft(f), LoopbackTarget(f), preCanceled.Token);
            Check(rPre.Count == 0 && IntStat(f, "httpAccepted") == acceptedBefore, "already-canceled token performs zero network connections");
        }

        // Redirect 302 not followed; target non-204 distinguished from auth; close mid-target distinguished.
        using (var f = new LoopbackFixture())
        {
            f.HttpRequireAuth = false;
            f.TargetMode = LoopbackTargetMode.Redirect;
            var rRedir = (await Tester.RunAsync(HttpOnlyDraft(f) with { Auth = false }, LoopbackTarget(f), CancellationToken.None))[0];
            Check(!rRedir.Success && rRedir.FailureKind == ProxyTestFailureKind.TargetFailed, "302 redirect not counted as success");
            Check(rRedir.Summary.Contains("302") && rRedir.Summary.Contains("未跟随"), "redirect failure summary explicit");
            Check(IntStat(f, "targetEscapes") == 0 && IntStat(f, "targetRequests") == 1, "redirect escape endpoint never requested (stays at fixed endpoint)");

            f.TargetMode = LoopbackTargetMode.CustomStatus;
            f.TargetStatusCode = 403;
            var r403 = (await Tester.RunAsync(HttpOnlyDraft(f) with { Auth = false }, LoopbackTarget(f), CancellationToken.None))[0];
            Check(r403.FailureKind == ProxyTestFailureKind.TargetFailed && r403.Summary.Contains("403"), "origin 403 classified TargetFailed not proxy AuthFailed");

            f.TargetMode = LoopbackTargetMode.CloseImmediately;
            var rClose = (await Tester.RunAsync(HttpOnlyDraft(f) with { Auth = false }, LoopbackTarget(f), CancellationToken.None))[0];
            Check(rClose.FailureKind == ProxyTestFailureKind.TargetFailed, "target close after tunnel classified TargetFailed");
        }
    }

    private static async Task TlsPolicyAndGuards()
    {
        using var f = new LoopbackFixture();
        f.HttpRequireAuth = false;

        // A. Platform default OS validation (TestOnlyRootCa = null, IsLoopbackFixture = false) MUST reject test CA.
        var prodTlsTarget = new ProxyTestTarget(new Uri($"https://127.0.0.1:{f.TargetPort}/generate_204"),
            HttpStatusCode.NoContent, null, false, TimeSpan.FromSeconds(5));
        var rDefaultTls = (await Tester.RunAsync(HttpOnlyDraft(f) with { Auth = false }, prodTlsTarget, CancellationToken.None))[0];
        Check(!rDefaultTls.Success && rDefaultTls.FailureKind == ProxyTestFailureKind.TlsFailed,
            "default platform TLS validation rejects untrusted test CA (production does not skip TLS)");
        Check(rDefaultTls.Summary.Contains("TLS"), "TLS failure summary mentions TLS");
        Check(IntStat(f, "targetRequests") == 0, "HTTP request not sent when TLS validation fails");

        // B. Even CustomRootTrust test mode rejects a different untrusted CA (real chain check, no bypass callback).
        var untrustedPortTarget = new ProxyTestTarget(new Uri($"https://127.0.0.1:{f.UntrustedTargetPort}/generate_204"),
            HttpStatusCode.NoContent, f.PublicCaCert, true, TimeSpan.FromSeconds(5));
        var rWrongCa = (await Tester.RunAsync(HttpOnlyDraft(f) with { Auth = false }, untrustedPortTarget, CancellationToken.None))[0];
        Check(rWrongCa.FailureKind == ProxyTestFailureKind.TlsFailed, "CustomRootTrust rejects server cert signed by another CA -> got " + rWrongCa);

        // C. Policy guard: custom root CA can never be attached to a non-loopback (public) target.
        int httpBefore = IntStat(f, "httpAccepted");
        var publicWithTestCa = new ProxyTestTarget(new Uri("https://www.gstatic.com/generate_204"),
            HttpStatusCode.NoContent, f.PublicCaCert, true, TimeSpan.FromSeconds(5));
        var rGuard = (await Tester.RunAsync(HttpOnlyDraft(f) with { Auth = false }, publicWithTestCa, CancellationToken.None))[0];
        Check(rGuard.FailureKind == ProxyTestFailureKind.InvalidConfig && IntStat(f, "httpAccepted") == httpBefore,
            "custom test CA + public target rejected with zero network attempts");

        var nonFixtureWithCa = new ProxyTestTarget(new Uri($"https://127.0.0.1:{f.TargetPort}/generate_204"),
            HttpStatusCode.NoContent, f.PublicCaCert, false, TimeSpan.FromSeconds(5));
        var rGuard2 = (await Tester.RunAsync(HttpOnlyDraft(f) with { Auth = false }, nonFixtureWithCa, CancellationToken.None))[0];
        Check(rGuard2.FailureKind == ProxyTestFailureKind.InvalidConfig && IntStat(f, "httpAccepted") == httpBefore,
            "non-fixture target with custom CA rejected with zero network");
    }

    private static async Task SocksDnsSemantics()
    {
        // Domain target https://localhost:port/... with SAN DNS localhost -> TLS hostname check verified.
        using (var f = new LoopbackFixture())
        {
            var target = LoopbackTarget(f, host: "localhost");

            // socks5 local resolution: ATYP=1 IPv4 IP sent, domain NOT sent, proxy DNS not used.
            var localDraft = SocksOnlyDraft(f, "socks5");
            var rLocal = await Tester.RunAsync(localDraft, target, CancellationToken.None);
            Check(rLocal.Count == 1 && rLocal[0].Channel == ProxyTestChannel.Socks && rLocal[0].Success, "SOCKS5 channel succeeded: " + rLocal[0].Summary);
            Check(IntArrayLast(f, "socksAtyps") == 1, "socks5 local resolution sends ATYP=1 IPv4 address (not domain)");
            Check(StringArrayStat(f, "socksDomains").Length == 0 && IntStat(f, "socksRemoteDns") == 0,
                "socks5 sent no domain string and proxy did no domain resolution");

            // socks5h remote resolution: ATYP=3 domain sent, proxy resolves domain.
            var remoteDraft = SocksOnlyDraft(f, "socks5h");
            var rRemote = await Tester.RunAsync(remoteDraft, target, CancellationToken.None);
            Check(rRemote[0].Success, "SOCKS5h channel succeeded: " + rRemote[0].Summary);
            Check(IntArrayLast(f, "socksAtyps") == 3, "socks5h sends ATYP=3 domain address");
            Check(StringArrayStat(f, "socksDomains").Contains("localhost") && IntStat(f, "socksRemoteDns") == 1,
                "socks5h sent domain localhost to proxy which resolved it remotely");

            Check(IntStat(f, "httpAccepted") == 0, "HTTP proxy never contacted during SOCKS-only tests");

            // socks5h with IP literal target sends ATYP=1 IP (no hostname to resolve remotely).
            var ipTarget = LoopbackTarget(f, host: "127.0.0.1");
            var rIp = await Tester.RunAsync(SocksOnlyDraft(f, "socks5h"), ipTarget, CancellationToken.None);
            Check(rIp[0].Success && IntArrayLast(f, "socksAtyps") == 1, "socks5h with IP literal target sends IP ATYP=1 directly");
        }

        // Reuse HTTP address for SOCKS: SOCKS endpoint comes from HttpAddress when Reuse=true.
        using (var f2 = new LoopbackFixture())
        {
            var reuseDraft = new ProxyConfig(true, false, new Endpoint("127.0.0.1", f2.SocksProxyPort.ToString()),
                true, "socks5h", true, new Endpoint("127.0.0.1", ClosedLoopbackPort().ToString()), "localhost", false);
            Check(ProxyTester.CanRunTest(reuseDraft), "CanRunTest uses HttpAddress for SOCKS when Reuse=true");
            var rReuse = await Tester.RunAsync(reuseDraft, LoopbackTarget(f2), CancellationToken.None);
            Check(rReuse.Count == 1 && rReuse[0].Success, "SOCKS test with Reuse=true connected via HttpAddress proxy port");
            Check(IntStat(f2, "socksTunnels") == 1, "SOCKS tunnel opened on reused endpoint");
        }
    }

    private static async Task SocksAuthModes()
    {
        using var f = new LoopbackFixture();
        f.SocksAuthMode = LoopbackSocksAuthMode.UserPass;
        f.ExpectedUsername = "测试用户";
        f.ExpectedPassword = "密@码:123";

        var good = SocksOnlyDraft(f, "socks5h") with { Auth = true, Username = f.ExpectedUsername, Password = f.ExpectedPassword };
        var rOk = (await Tester.RunAsync(good, LoopbackTarget(f, "localhost"), CancellationToken.None))[0];
        Check(rOk.Success && IntStat(f, "socksAuthOk") == 1, "SOCKS5 UTF-8 username/password auth succeeded");
        Check(StringArrayStat(f, "socksDomains").Contains("localhost"), "auth + socks5h domain still intact");

        var bad = good with { Password = "Wrong_{{PASSWORD_w2ehomlr}}" };
        var rBad = (await Tester.RunAsync(bad, LoopbackTarget(f, "localhost"), CancellationToken.None))[0];
        Check(rBad.FailureKind == ProxyTestFailureKind.AuthFailed && rBad.Summary.Contains("认证失败"), "wrong SOCKS password classified AuthFailed");
        Check(!rBad.Summary.Contains("Wrong_12345") && !rBad.Summary.Contains("测试用户"), "SOCKS auth failure leaks no credentials");

        var noAuth = good with { Auth = false, Username = "", Password = "" };
        var rNoAuth = (await Tester.RunAsync(noAuth, LoopbackTarget(f, "localhost"), CancellationToken.None))[0];
        Check(rNoAuth.FailureKind == ProxyTestFailureKind.AuthFailed && rNoAuth.Summary.Contains("未启用认证"),
            "server requiring auth while draft auth off classified AuthFailed with clear reason");

        f.SocksAuthMode = LoopbackSocksAuthMode.None;
        var rServerNoAuthOnly = (await Tester.RunAsync(good, LoopbackTarget(f, "localhost"), CancellationToken.None))[0];
        Check(rServerNoAuthOnly.FailureKind == ProxyTestFailureKind.AuthFailed && rServerNoAuthOnly.Summary.Contains("不接受"),
            "draft auth on but server only no-auth returns AuthFailed");
    }

    private static async Task SocksFailuresAndIndependence()
    {
        // Closed proxy -> ConnectFailed, no direct target fallback.
        using (var f = new LoopbackFixture())
        {
            int closed = ClosedLoopbackPort();
            var d = SocksOnlyDraft(f) with { SocksAddress = new Endpoint("127.0.0.1", closed.ToString()) };
            var r = (await Tester.RunAsync(d, LoopbackTarget(f), CancellationToken.None))[0];
            Check(r.FailureKind == ProxyTestFailureKind.ConnectFailed && r.Summary.StartsWith("连接失败"), "closed SOCKS port ConnectFailed");
            Check(IntStat(f, "targetRequests") == 0, "no direct fallback to target on SOCKS failure");
        }

        // Server reply codes & protocol versions.
        using (var f = new LoopbackFixture())
        {
            f.SocksReplyCodeOverride = 5;
            var r5 = (await Tester.RunAsync(SocksOnlyDraft(f), LoopbackTarget(f), CancellationToken.None))[0];
            Check(r5.FailureKind == ProxyTestFailureKind.ConnectFailed && IntStat(f, "socksTunnels") == 0, "SOCKS rep=5 classified ConnectFailed");

            f.SocksReplyCodeOverride = 8;
            var r8 = (await Tester.RunAsync(SocksOnlyDraft(f), LoopbackTarget(f), CancellationToken.None))[0];
            Check(r8.FailureKind == ProxyTestFailureKind.ProtocolFailed, "SOCKS rep=8 ATYP unsupported classified ProtocolFailed");

            f.SocksReplyCodeOverride = -1;
            f.SocksBadVersion = true;
            var rv = (await Tester.RunAsync(SocksOnlyDraft(f), LoopbackTarget(f), CancellationToken.None))[0];
            Check(rv.FailureKind == ProxyTestFailureKind.ProtocolFailed, "bad SOCKS version classified ProtocolFailed");
        }

        // SOCKS timeout and cancel.
        using (var f = new LoopbackFixture())
        {
            f.SocksDelayMs = 10000;
            var rT = (await Tester.RunAsync(SocksOnlyDraft(f), LoopbackTarget(f, timeoutMs: 600), CancellationToken.None))[0];
            Check(rT.FailureKind == ProxyTestFailureKind.Timeout, "SOCKS delay beyond timeout classified Timeout");
            using var cts = new CancellationTokenSource(150);
            var rC = (await Tester.RunAsync(SocksOnlyDraft(f), LoopbackTarget(f), cts.Token))[0];
            Check(rC.FailureKind == ProxyTestFailureKind.Cancelled, "SOCKS user cancel classified Cancelled");
        }

        // Both channels enabled independently: HTTP passes + SOCKS fails -> separate results; HTTP port never used for SOCKS.
        using (var f = new LoopbackFixture())
        {
            f.HttpRequireAuth = true;
            int closedSocks = ClosedLoopbackPort();
            var both = new ProxyConfig(true, true, new Endpoint("127.0.0.1", f.HttpProxyPort.ToString()),
                true, "socks5h", false, new Endpoint("127.0.0.1", closedSocks.ToString()), "localhost", true,
                f.ExpectedUsername, f.ExpectedPassword);
            var results = await Tester.RunAsync(both, LoopbackTarget(f), CancellationToken.None);
            Check(results.Count == 2, "both enabled channels tested");
            var http = results.Single(r => r.Channel == ProxyTestChannel.Http);
            var socks = results.Single(r => r.Channel == ProxyTestChannel.Socks);
            Check(http.Success && !socks.Success && socks.FailureKind == ProxyTestFailureKind.ConnectFailed,
                "HTTP passes while SOCKS fails independently in same run");
            Check(IntStat(f, "socksAccepted") == 0, "SOCKS connection only attempted on its own configured port (never HTTP proxy port)");
        }
    }

    private static async Task NoSideEffectsAndDraftOnly()
    {
        using var f = new LoopbackFixture();
        f.HttpRequireAuth = false;
        using var w = new TempDir();
        string dataDir = Path.Combine(w.Path, "Data");
        var env = new SideEffectEnvStore();
        var bc = new SideEffectBroadcaster();
        using var engine = new ProxyEngine(env, bc, new DpapiProtector(), new PhysicalFileStore(), dataDir);

        // Save/apply config pointing at CLOSED proxy port: engine must never trigger a connection test itself.
        int closed = ClosedLoopbackPort();
        var savedCfg = HttpOnlyDraft(f) with { HttpAddress = new Endpoint("127.0.0.1", closed.ToString()), Auth = false };
        Check(engine.Apply(savedCfg).IsSuccess, "engine apply baseline");
        Thread.Sleep(300);
        Check(IntStat(f, "httpAccepted") == 0 && IntStat(f, "targetRequests") == 0,
            "engine Apply and Refresh never auto-start connection tests");
        int envMutBefore = env.Mutations;
        int bcBefore = bc.Count;
        string cfgHashBefore = Sha256Of(Path.Combine(dataDir, "config.json"));
        string stateHashBefore = Sha256Of(Path.Combine(dataDir, "state.json"));

        // Draft edited to working proxy port WITHOUT applying -> test uses working draft proxy, saved/env untouched.
        var editedDraft = savedCfg with { HttpAddress = new Endpoint("127.0.0.1", f.HttpProxyPort.ToString()) };
        var results = await Tester.RunAsync(editedDraft, LoopbackTarget(f), CancellationToken.None);
        Check(results[0].Success, "test used edited draft proxy port (not saved/env closed port)");
        Check(IntStat(f, "httpTunnels") == 1, "traffic went through draft HTTP proxy port");

        // Reverse: draft edited to closed port while saved/env points to working port -> test fails by draft.
        int fHttpPort = f.HttpProxyPort;
        Check(engine.Apply(HttpOnlyDraft(f) with { Auth = false }).IsSuccess, "save working config");
        cfgHashBefore = Sha256Of(Path.Combine(dataDir, "config.json"));
        stateHashBefore = Sha256Of(Path.Combine(dataDir, "state.json"));
        envMutBefore = env.Mutations;
        bcBefore = bc.Count;
        var badDraft = HttpOnlyDraft(f) with { HttpAddress = new Endpoint("127.0.0.1", closed.ToString()), Auth = false };
        var rBadDraft = (await Tester.RunAsync(badDraft, LoopbackTarget(f), CancellationToken.None))[0];
        Check(rBadDraft.FailureKind == ProxyTestFailureKind.ConnectFailed, "test followed draft closed port rather than saved working config");
        Check(env.Mutations == envMutBefore && bc.Count == bcBefore, "testing caused zero env mutations and zero broadcasts");
        Check(Sha256Of(Path.Combine(dataDir, "config.json")) == cfgHashBefore && Sha256Of(Path.Combine(dataDir, "state.json")) == stateHashBefore,
            "testing caused zero file modifications to config.json or state.json");
        _ = fHttpPort;
    }

    private static async Task TargetResolverPolicy()
    {
        using var w = new TempDir();
        string isoRoot = Path.Combine(w.Path, AppRuntimeOptions.IsolatedRootFolderName);
        string sub = Path.Combine(isoRoot, "AppData");
        Directory.CreateDirectory(sub);
        var prodOptions = new AppRuntimeOptions(Path.Combine(w.Path, "ProdData"), "Environment", false, null);
        var isoOptions = new AppRuntimeOptions(sub, @"Software\ProxyEnv2.IsolatedTests\T\Environment", true, null);

        // Write fixture CA public cert inside isoRoot.
        using var f = new LoopbackFixture();
        string caPath = Path.Combine(sub, "ca.cer");
        File.WriteAllBytes(caPath, f.PublicCaCert.Export(X509ContentType.Cert));

        string WriteLoopbackJson(string fileName, string targetUrl, string caCertPath = "ca.cer")
        {
            string p = Path.Combine(sub, fileName);
            File.WriteAllText(p, $"{{\"targetUrl\":\"{targetUrl}\",\"caCertPath\":\"{caCertPath.Replace("\\", "\\\\")}\",\"expectedStatus\":204,\"timeoutMs\":4000}}");
            return p;
        }

        // 1) Production ignores loopback file env completely.
        string cfg = WriteLoopbackJson("loop.json", $"https://127.0.0.1:{f.TargetPort}/generate_204");
        var (prodTarget, prodErr) = ProxyTestTargetResolver.Resolve(prodOptions, cfg, isoRoot);
        Check(prodErr == null && prodTarget != null && prodTarget.Uri.AbsoluteUri == ProxyTestTarget.FixedPublicTargetUrl &&
            prodTarget.TestOnlyRootCa == null && !prodTarget.IsLoopbackFixture, "production resolver ignores loopback file and returns fixed URL with OS trust");

        // 2) Isolated without file -> blocked (no accidental public request).
        Check(ProxyTestTargetResolver.Resolve(isoOptions, null, isoRoot).Target == null, "isolated without loopback config blocked");
        Check(ProxyTestTargetResolver.Resolve(isoOptions, Path.Combine(sub, "missing.json"), isoRoot).Target == null, "isolated with missing config blocked");

        // 3) Non-loopback target URLs blocked even in isolated mode.
        foreach (string publicUrl in new[] { ProxyTestTarget.FixedPublicTargetUrl, "https://example.com/generate_204" })
        {
            string pubCfg = WriteLoopbackJson("pub.json", publicUrl);
            Check(ProxyTestTargetResolver.Resolve(isoOptions, pubCfg, isoRoot).Target == null, "public target blocked in loopback fixture: " + publicUrl);
        }

        // 4) Config file or CA path outside isolated root blocked.
        string outsideCfg = Path.Combine(w.Path, "outside.json");
        File.WriteAllText(outsideCfg, File.ReadAllText(cfg));
        Check(ProxyTestTargetResolver.Resolve(isoOptions, outsideCfg, isoRoot).Target == null, "loopback config outside isolated root blocked");

        // caPath is inside sub (inside isoRoot) -> valid; now test with external CA path outside isoRoot.
        string externalCa = Path.Combine(w.Path, "external-ca.cer");
        File.Copy(caPath, externalCa, true);
        string outsideCaCfg2 = WriteLoopbackJson("outsideCa2.json", $"https://127.0.0.1:{f.TargetPort}/generate_204", externalCa);
        Check(ProxyTestTargetResolver.Resolve(isoOptions, outsideCaCfg2, isoRoot).Target == null, "CA cert outside isolated root blocked");


        // 5) Valid loopback config loads public CA and works over HTTP proxy.
        var (okTarget, okErr) = ProxyTestTargetResolver.Resolve(isoOptions, cfg, isoRoot);
        Check(okErr == null && okTarget != null && okTarget.IsLoopbackFixture && okTarget.TestOnlyRootCa != null, "valid loopback target resolved");
        var results = await Tester.RunAsync(HttpOnlyDraft(f), okTarget!, CancellationToken.None);
        Check(results[0].Success, "resolved loopback target passes through proxy with CustomRootTrust");
    }

    private static string Sha256Of(string path) => Convert.ToHexString(SHA256.HashData(File.ReadAllBytes(path)));

    private static async Task SocksStrictMethodNegotiation()
    {
        // A. Auth=false with NON-EMPTY retained Username/Password: server replies unoffered 0x02 -> refuse, 0 wire bytes after greeting.
        using (var f = new LoopbackFixture())
        {
            f.SocksGreetingMethodOverride = 2; // malicious/misbehaving server selects username/password which client never offered
            var retainedCredsDraft = SocksOnlyDraft(f, "socks5h") with
            {
                Auth = false,
                Username = "RetainedUser_7788",
                Password = "RetainedSecret_9900"
            };
            var r = (await Tester.RunAsync(retainedCredsDraft, LoopbackTarget(f), CancellationToken.None))[0];
            Check(!r.Success && r.FailureKind == ProxyTestFailureKind.AuthFailed, "Auth=false + server method 0x02 refused as AuthFailed");
            Check(r.Summary.Contains("未提供") || r.Summary.Contains("认证"), "friendly refusal summary without secrets");
            Check(!r.Summary.Contains("RetainedUser_7788") && !r.Summary.Contains("RetainedSecret_9900"), "summary never leaks retained credentials");
            Thread.Sleep(300); // fixture wire-byte observer finishes
            Check(IntStat(f, "socksBytesAfterGreeting") == 0, "ZERO bytes (no username/password packet) sent on wire after greeting");
            Check(IntStat(f, "socksTunnels") == 0 && IntStat(f, "targetRequests") == 0, "no tunnel or target connection opened");
        }

        // B. Auth=true (offered only 0x02): server replies unoffered 0x00 -> refuse, do not proceed unauthenticated.
        using (var f = new LoopbackFixture())
        {
            f.SocksGreetingMethodOverride = 0;
            var d = SocksOnlyDraft(f, "socks5h") with { Auth = true, Username = "u1", Password = "p1" };
            var r = (await Tester.RunAsync(d, LoopbackTarget(f), CancellationToken.None))[0];
            Check(!r.Success && r.FailureKind == ProxyTestFailureKind.AuthFailed, "Auth=true + server method 0x00 refused");
            Thread.Sleep(300);
            Check(IntStat(f, "socksBytesAfterGreeting") == 0 && IntStat(f, "socksTunnels") == 0,
                "client sent no CONNECT or auth bytes after unoffered 0x00");
        }

        // C. RFC 1929 auth reply with invalid version byte (0x05 instead of 0x01) and status 0x00 -> ProtocolFailed, no tunnel.
        using (var f = new LoopbackFixture())
        {
            f.SocksAuthMode = LoopbackSocksAuthMode.UserPass;
            f.SocksAuthReplyVersion = 0x05;
            var d = SocksOnlyDraft(f, "socks5h") with { Auth = true, Username = f.ExpectedUsername, Password = f.ExpectedPassword };
            var r = (await Tester.RunAsync(d, LoopbackTarget(f), CancellationToken.None))[0];
            Check(!r.Success && r.FailureKind == ProxyTestFailureKind.ProtocolFailed, "invalid RFC1929 reply version rejected as ProtocolFailed");
            Check(r.Summary.Contains("版本"), "RFC1929 version failure summary mentions version");
            Check(IntStat(f, "socksTunnels") == 0, "tunnel NOT opened after malformed auth reply");

            // Positive control: same fixture with version restored to 0x01 authenticates and tunnels.
            f.SocksAuthReplyVersion = 0x01;
            var ok = (await Tester.RunAsync(d, LoopbackTarget(f), CancellationToken.None))[0];
            Check(ok.Success, "normal RFC1929 version 0x01 auth succeeds after fix control");
        }
    }

    private static async Task LoopbackProxyHostEnforcement()
    {
        // Bind a real TCP listener on this machine's non-loopback NIC IPv4 address (if present) to prove ZERO packets reach it.
        IPAddress? nonLoopIp = NetworkInterface.GetAllNetworkInterfaces()
            .Where(n => n.OperationalStatus == OperationalStatus.Up && n.NetworkInterfaceType != NetworkInterfaceType.Loopback)
            .SelectMany(n => n.GetIPProperties().UnicastAddresses)
            .Select(a => a.Address)
            .FirstOrDefault(a => a.AddressFamily == AddressFamily.InterNetwork && !IPAddress.IsLoopback(a));

        TcpListener? nonLoopListener = null;
        int nonLoopAccepted = 0;
        CancellationTokenSource? acceptCts = null;
        if (nonLoopIp != null)
        {
            nonLoopListener = new TcpListener(nonLoopIp, 0);
            nonLoopListener.Start();
            acceptCts = new CancellationTokenSource();
            _ = Task.Run(async () =>
            {
                while (!acceptCts.IsCancellationRequested)
                {
                    try
                    {
                        using var c = await nonLoopListener.AcceptTcpClientAsync(acceptCts.Token);
                        Interlocked.Increment(ref nonLoopAccepted);
                    }
                    catch { break; }
                }
            });
        }

        try
        {
            int listenerPort = nonLoopListener != null ? ((IPEndPoint)nonLoopListener.LocalEndpoint).Port : 9;
            string badProxyHost = nonLoopIp?.ToString() ?? "192.0.2.1"; // reserved non-loopback TEST-NET-1 fallback if no NIC

            // A. HTTP proxy non-loopback blocked (zero network to it), SOCKS loopback channel still succeeds.
            using (var f = new LoopbackFixture())
            {
                f.HttpRequireAuth = false;
                var draft = new ProxyConfig(true, true, new Endpoint(badProxyHost, listenerPort.ToString()),
                    true, "socks5h", false, new Endpoint("127.0.0.1", f.SocksProxyPort.ToString()), "localhost", false);
                var results = await Tester.RunAsync(draft, LoopbackTarget(f), CancellationToken.None);
                Check(results.Count == 2, "both channels produced independent results");
                var http = results.Single(r => r.Channel == ProxyTestChannel.Http);
                var socks = results.Single(r => r.Channel == ProxyTestChannel.Socks);
                Check(!http.Success && http.FailureKind == ProxyTestFailureKind.InvalidConfig &&
                    http.Summary.Contains("回环代理") && http.Summary.Contains("已阻止"),
                    "non-loopback HTTP proxy blocked with friendly loopback message");
                Check(socks.Success, "valid loopback SOCKS channel still tested and passed despite HTTP proxy blocked");
                Thread.Sleep(200);
                Check(nonLoopAccepted == 0, "ZERO TCP connections reached non-loopback listener");
                Check(IntStat(f, "httpAccepted") == 0, "blocked non-loopback HTTP channel made zero connections even to loopback fixture");
                Check(IntStat(f, "socksTunnels") == 1, "loopback SOCKS channel actually opened its tunnel");
            }

            // B. Non-loopback SOCKS proxy blocked, HTTP loopback channel continues.
            using (var f = new LoopbackFixture())
            {
                f.HttpRequireAuth = false;
                var draft = new ProxyConfig(true, true, new Endpoint("127.0.0.1", f.HttpProxyPort.ToString()),
                    true, "socks5h", false, new Endpoint(badProxyHost, listenerPort.ToString()), "localhost", false);
                var results = await Tester.RunAsync(draft, LoopbackTarget(f), CancellationToken.None);
                var http = results.Single(r => r.Channel == ProxyTestChannel.Http);
                var socks = results.Single(r => r.Channel == ProxyTestChannel.Socks);
                Check(http.Success && !socks.Success && socks.FailureKind == ProxyTestFailureKind.InvalidConfig,
                    "non-loopback SOCKS proxy blocked while loopback HTTP channel passes");
                Thread.Sleep(200);
                Check(nonLoopAccepted == 0, "SOCKS non-loopback proxy listener still received zero connections");
            }

            // C. Public/LAN strings and non-exact localhost variants rejected; localhost explicitly mapped to 127.0.0.1 (no DNS).
            using (var f = new LoopbackFixture())
            {
                f.HttpRequireAuth = false;
                foreach (string badHost in new[] { "8.8.8.8", "localhost.evil.invalid", "foo.localhost", "192.168.0.1" })
                {
                    var d = HttpOnlyDraft(f) with { HttpAddress = new Endpoint(badHost, f.HttpProxyPort.ToString()) };
                    var r = (await Tester.RunAsync(d, LoopbackTarget(f), CancellationToken.None))[0];
                    Check(r.FailureKind == ProxyTestFailureKind.InvalidConfig && r.Summary.Contains("回环代理"),
                        "non-loopback/non-exact host blocked: " + badHost);
                }
                Check(nonLoopAccepted == 0 && IntStat(f, "httpAccepted") == 0, "no blocked proxy host received any connection");

                // Exact localhost -> explicitly 127.0.0.1 -> connects to local loopback HTTP fixture successfully.
                var localHostProxy = HttpOnlyDraft(f) with { HttpAddress = new Endpoint("localhost", f.HttpProxyPort.ToString()), Auth = false };
                var rLh = (await Tester.RunAsync(localHostProxy, LoopbackTarget(f), CancellationToken.None))[0];
                Check(rLh.Success && IntStat(f, "httpTunnels") == 1, "draft proxy localhost mapped to 127.0.0.1 and worked against loopback fixture");

                // IPv6 loopback ::1 passes policy (refused by connection layer because fixture is IPv4-only, NOT policy-blocked).
                var v6Loop = HttpOnlyDraft(f) with { HttpAddress = new Endpoint("::1", f.HttpProxyPort.ToString()), Auth = false };
                var rV6 = (await Tester.RunAsync(v6Loop, LoopbackTarget(f), CancellationToken.None))[0];
                Check(!rV6.Summary.Contains("回环代理"), "::1 loopback IP is accepted by proxy policy (fails only at TCP connect)");
            }

            // D. Outside loopback fixture mode policy returns draft proxy host unchanged (pure function, zero network).
            var nonFixtureTarget = new ProxyTestTarget(new Uri("https://www.gstatic.com/generate_204"),
                HttpStatusCode.NoContent, null, false, TimeSpan.FromSeconds(8));
            Check(ProxyTester.ResolveProxyHostForPolicy(nonFixtureTarget, new Endpoint("192.168.1.50", "8080")) == "192.168.1.50",
                "production (non-fixture) policy does not restrict proxy to loopback");
            using var fxGuard = new LoopbackFixture();
            var loopTarget = LoopbackTarget(fxGuard);
            Check(ProxyTester.ResolveProxyHostForPolicy(loopTarget, new Endpoint("192.168.1.50", "8080")) == null,
                "fixture policy returns null for non-loopback proxy endpoint");
            Check(ProxyTester.ResolveProxyHostForPolicy(loopTarget, new Endpoint("localhost", "8080")) == "127.0.0.1",
                "fixture policy maps exact localhost to constant 127.0.0.1 without DNS");
        }
        finally
        {
            acceptCts?.Cancel();
            nonLoopListener?.Stop();
        }
    }

    private static async Task SocksHttpResponseSyntax()
    {
        using var f = new LoopbackFixture();
        f.TargetMode = LoopbackTargetMode.RawResponse;
        var socksDraft = SocksOnlyDraft(f, "socks5h");

        string[] badResponses =
        [
            "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n",  // missing terminating CRLF blank line
            "HTTP/1.1 204",                                     // bare token then EOF
            "204\r\n\r\n",                                       // not an HTTP status line
            "HTTP/1.1 20 No Content\r\nContent-Length: 0\r\n\r\n", // 2-digit status code
            "HTTP/2 204 No Content\r\nContent-Length: 0\r\n\r\n",  // not HTTP/1.x
            "HTTP/1.1 204\0 No Content\r\n\r\n"                  // control character in status line
        ];
        foreach (string raw in badResponses)
        {
            f.RawResponseText = raw;
            var r = (await Tester.RunAsync(socksDraft, LoopbackTarget(f), CancellationToken.None))[0];
            Check(!r.Success && r.FailureKind == ProxyTestFailureKind.ProtocolFailed,
                "malformed/truncated HTTP response rejected as ProtocolFailed: " + raw.Length + " bytes");
            Check(r.Summary.Contains("协议异常"), "syntax failure summary clear");
        }

        // Valid controls: full HTTP/1.1 204 and HTTP/1.0 204 without reason phrase succeed.
        f.RawResponseText = "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        var ok1 = (await Tester.RunAsync(socksDraft, LoopbackTarget(f), CancellationToken.None))[0];
        Check(ok1.Success, "complete valid HTTP/1.1 204 response succeeds");

        f.RawResponseText = "HTTP/1.0 204\r\n\r\n";
        var ok2 = (await Tester.RunAsync(socksDraft, LoopbackTarget(f), CancellationToken.None))[0];
        Check(ok2.Success, "complete valid HTTP/1.0 204 without reason succeeds");

        // Valid HTTP syntax with wrong status stays TargetFailed (distinguished from syntax failure).
        f.RawResponseText = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
        var wrongStatus = (await Tester.RunAsync(socksDraft, LoopbackTarget(f), CancellationToken.None))[0];
        Check(!wrongStatus.Success && wrongStatus.FailureKind == ProxyTestFailureKind.TargetFailed,
            "valid HTTP syntax with 200 (expected 204) classified TargetFailed");
    }

    private sealed class SideEffectEnvStore : IEnvironmentStore
    {
        private readonly Dictionary<string, EnvValue> map = new(StringComparer.OrdinalIgnoreCase);
        public int Mutations;
        public EnvValue Read(string name) => map.TryGetValue(name, out var v) ? v : EnvValue.Missing;
        public void Write(string name, string value, EnvValueKind kind) { map[name] = EnvValue.Of(value, kind); Mutations++; }
        public void Delete(string name) { map.Remove(name); Mutations++; }
    }

    private sealed class SideEffectBroadcaster : IEnvironmentBroadcaster
    {
        public int Count;
        public void Broadcast() => Count++;
    }
}

internal sealed class TempDir : IDisposable
{
    public string Path { get; } = System.IO.Path.Combine(System.IO.Path.GetTempPath(), "ProxyEnv2TesterTests", Guid.NewGuid().ToString("N"));
    public TempDir() => Directory.CreateDirectory(Path);
    public void Dispose() { try { if (Directory.Exists(Path)) Directory.Delete(Path, true); } catch { } }
}
