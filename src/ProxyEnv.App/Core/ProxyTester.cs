using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Globalization;
using System.IO;
using System.Linq;
using System.Net;
using System.Net.Http;
using System.Net.Security;
using System.Net.Sockets;
using System.Security.Authentication;
using System.Security.Cryptography.X509Certificates;
using System.Text;
using System.Text.Json;
using System.Text.Json.Serialization;
using System.Threading;
using System.Threading.Tasks;

namespace ProxyEnv;

internal enum ProxyTestChannel
{
    Http,
    Socks
}

internal enum ProxyTestFailureKind
{
    ConnectFailed,   // 连接失败（代理不可达 / DNS / 代理或隧道拒绝 / 目标网络不可达）
    AuthFailed,      // 认证失败（HTTP 407 或 SOCKS5 用户名密码拒绝 / 认证方式不符）
    Timeout,         // 总超时（非用户取消）
    TlsFailed,       // TLS 证书校验或握手异常（平台证书校验不跳过）
    ProtocolFailed,  // 代理或目标协议格式/交互异常
    TargetFailed,    // 目标已响应但非预期状态（含 3xx 不跟随重定向）或提前断开
    Cancelled,       // 用户取消 / 被编辑或新测试取代
    InvalidConfig    // 草稿参数无效，未发起网络
}

internal sealed record ChannelTestResult(
    ProxyTestChannel Channel,
    bool Success,
    long LatencyMs,
    ProxyTestFailureKind? FailureKind,
    string Summary)
{
    public string ChannelLabel => Channel == ProxyTestChannel.Http ? "HTTP/HTTPS" : "SOCKS";
    public override string ToString() =>
        $"ChannelTestResult({ChannelLabel}, Success={Success}, LatencyMs={LatencyMs}, FailureKind={FailureKind})";
}

internal sealed record ProxyTestTarget(
    Uri Uri,
    HttpStatusCode ExpectedStatus,
    X509Certificate2? TestOnlyRootCa,
    bool IsLoopbackFixture,
    TimeSpan Timeout)
{
    // Fixed product target reused from the legacy convention (src-tauri/src/test.rs). Never user-configurable.
    public const string FixedPublicTargetUrl = "https://www.gstatic.com/generate_204";
    public static ProxyTestTarget Production => new(
        new Uri(FixedPublicTargetUrl), HttpStatusCode.NoContent, null, false, TimeSpan.FromSeconds(8));

    public string DescribeForUi(bool isolatedRuntime) => IsLoopbackFixture
        ? $"隔离回环测试目标：{Uri.AbsoluteUri}（仅本机回环，预期 HTTP {(int)ExpectedStatus}，不走 NO_PROXY）"
        : $"固定目标：{Uri.AbsoluteUri}（HTTPS，预期 HTTP {(int)ExpectedStatus}，不走 NO_PROXY，不跟随重定向）";
}

// Resolves fixed production target vs constrained loopback-only target for isolated verification.
internal static class ProxyTestTargetResolver
{
    public const string LoopbackFileEnvVar = "PROXYENV2_LOOPBACK_TEST_FILE";

    public static (ProxyTestTarget? Target, string? Error) Resolve(
        AppRuntimeOptions options,
        string? loopbackFilePath,
        string? isolatedRootOverride = null)
    {
        // Production NEVER honors loopback overrides: hardcoded fixed HTTPS URL + platform TLS trust.
        if (!options.IsIsolated) return (ProxyTestTarget.Production, null);

        // Isolated runtime without an explicit loopback fixture must not make accidental public requests.
        string errorNotConfigured = "隔离验证模式未配置本机回环测试端点，已禁止测试以防止误发公网请求。";
        if (string.IsNullOrWhiteSpace(loopbackFilePath))
            return (null, errorNotConfigured);

        string isoRoot = Norm(isolatedRootOverride ?? Path.Combine(Path.GetTempPath(), AppRuntimeOptions.IsolatedRootFolderName));
        string cfgPath;
        try
        {
            cfgPath = Norm(loopbackFilePath);
        }
        catch { return (null, "隔离回环测试配置文件路径无效，已禁止测试。"); }

        if (!IsInside(cfgPath, isoRoot))
            return (null, "隔离回环测试配置必须位于专用临时隔离根目录内，已禁止测试。");

        try
        {
            FileSafety.EnsureRegularUnlinkedFileOrMissing(cfgPath);
            if (!File.Exists(cfgPath)) return (null, errorNotConfigured);
            var dto = JsonSerializer.Deserialize(File.ReadAllText(cfgPath), LoopbackTargetJsonContext.Default.LoopbackTargetDto);
            if (dto == null || string.IsNullOrWhiteSpace(dto.TargetUrl))
                return (null, "隔离回环测试配置格式无效，已禁止测试。");

            if (!Uri.TryCreate(dto.TargetUrl, UriKind.Absolute, out var uri) ||
                !string.Equals(uri.Scheme, "https", StringComparison.OrdinalIgnoreCase) || !uri.IsLoopback)
                return (null, "隔离回环测试目标必须是本机回环 HTTPS 地址（127.0.0.1 / localhost / ::1），已禁止公网请求。");

            int expected = dto.ExpectedStatus == 0 ? 204 : dto.ExpectedStatus;
            if (expected < 100 || expected > 599) return (null, "隔离回环测试预期状态码无效，已禁止测试。");

            if (string.IsNullOrWhiteSpace(dto.CaCertPath)) return (null, "隔离回环测试缺少测试根证书路径，已禁止测试。");
            string caPath = Norm(Path.IsPathRooted(dto.CaCertPath)
                ? dto.CaCertPath
                : Path.Combine(Path.GetDirectoryName(cfgPath)!, dto.CaCertPath));
            if (!IsInside(caPath, isoRoot)) return (null, "测试根证书必须位于专用临时隔离根目录内，已禁止测试。");

            FileSafety.EnsureRegularUnlinkedFileOrMissing(caPath);
            if (!File.Exists(caPath)) return (null, "测试根证书文件不存在，已禁止测试。");
            var ca = X509CertificateLoader.LoadCertificate(File.ReadAllBytes(caPath));

            int timeoutMs = dto.TimeoutMs <= 0 ? 8000 : Math.Clamp(dto.TimeoutMs, 200, 30000);
            var target = new ProxyTestTarget(uri, (HttpStatusCode)expected, ca, true, TimeSpan.FromMilliseconds(timeoutMs));
            return (target, null);
        }
        catch
        {
            return (null, "隔离回环测试端点或证书配置无效（拒绝链接/非本机回环目标），已禁止测试。");
        }
    }

    private static string Norm(string p) => Path.GetFullPath(p).TrimEnd(Path.DirectorySeparatorChar, Path.AltDirectorySeparatorChar);

    private static bool IsInside(string path, string rootDir) =>
        path.StartsWith(rootDir + Path.DirectorySeparatorChar, StringComparison.OrdinalIgnoreCase);
}

internal sealed class LoopbackTargetDto
{
    public string? TargetUrl { get; set; }
    public string? CaCertPath { get; set; }
    public int ExpectedStatus { get; set; }
    public int TimeoutMs { get; set; }
}

[JsonSourceGenerationOptions(PropertyNamingPolicy = JsonKnownNamingPolicy.CamelCase, PropertyNameCaseInsensitive = true)]
[JsonSerializable(typeof(LoopbackTargetDto))]
internal sealed partial class LoopbackTargetJsonContext : JsonSerializerContext;

// Minimal per-channel proxy connection tester. Never writes env/config, never saves, never broadcasts,
// never falls back to direct connection, and never skips platform TLS validation on the production path.
internal sealed class ProxyTester
{
    public static List<ProxyTestChannel> EnabledChannels(ProxyConfig draft)
    {
        var list = new List<ProxyTestChannel>();
        if (!draft.Enabled) return list;
        if (draft.Http) list.Add(ProxyTestChannel.Http);
        if (draft.Socks) list.Add(ProxyTestChannel.Socks);
        return list;
    }

    public static bool CanRunTest(ProxyConfig draft)
    {
        var channels = EnabledChannels(draft);
        if (channels.Count == 0) return false;
        return channels.All(ch => ChannelConfigValid(draft, ch) == null);
    }

    public async Task<IReadOnlyList<ChannelTestResult>> RunAsync(
        ProxyConfig draft, ProxyTestTarget target, CancellationToken cancellationToken)
    {
        var channels = EnabledChannels(draft);
        if (channels.Count == 0 || cancellationToken.IsCancellationRequested)
            return Array.Empty<ChannelTestResult>();

        // Per-channel proxy policy is enforced inside TestOneAsync so an invalid proxy on one channel never
        // stops other valid loopback channels from running.
        if (!TargetValidForPolicy(target))
        {
            return channels.Select(ch => new ChannelTestResult(ch, false, 0, ProxyTestFailureKind.InvalidConfig,
                "测试目标策略不允许（固定公网目标或受限本机回环目标）")).ToList();
        }

        var tasks = channels.Select(ch => Task.Run(() => TestOneAsync(draft, ch, target, cancellationToken)));
        return await Task.WhenAll(tasks).ConfigureAwait(false);
    }

    private static bool TargetValidForPolicy(ProxyTestTarget target)
    {
        if (!string.Equals(target.Uri.Scheme, "https", StringComparison.OrdinalIgnoreCase)) return false;
        if (target.IsLoopbackFixture)
            return target.Uri.IsLoopback && target.TestOnlyRootCa != null;
        // Non-fixture (public/fixed) target: test-only CA override is forbidden; always OS trust store.
        return target.TestOnlyRootCa == null;
    }

    private static string? ChannelConfigValid(ProxyConfig draft, ProxyTestChannel channel)
    {
        Endpoint ep = channel == ProxyTestChannel.Http
            ? draft.HttpAddress
            : (draft.Reuse ? draft.HttpAddress : draft.SocksAddress);
        if (!ep.Valid) return "地址或端口无效";
        if (draft.Auth)
        {
            if (draft.Username.Length == 0 || draft.Username.Length > 256 || draft.Password.Length > 512)
                return "用户名或密码长度无效";
            if (channel == ProxyTestChannel.Socks)
            {
                int uBytes = Encoding.UTF8.GetByteCount(draft.Username);
                int pBytes = Encoding.UTF8.GetByteCount(draft.Password);
                if (uBytes is < 1 or > 255 || pBytes > 255) return "SOCKS 认证需用户名 1–255 字节、密码 0–255 字节";
            }
        }
        return null;
    }

    // In loopback fixture mode: proxy host must be a loopback IP literal, or exact "localhost" explicitly
    // mapped to 127.0.0.1 without DNS/hosts lookup. Any other host returns null (zero network to it).
    internal static string? ResolveProxyHostForPolicy(ProxyTestTarget target, Endpoint proxyEp)
    {
        string host = proxyEp.Host.Trim();
        if (!target.IsLoopbackFixture)
            return host.Contains(':') ? "[" + host.Trim('[', ']') + "]" : host;

        if (IPAddress.TryParse(host, out var ip))
            return IPAddress.IsLoopback(ip) ? ip.ToString() : null;
        if (string.Equals(host, "localhost", StringComparison.OrdinalIgnoreCase))
            return IPAddress.Loopback.ToString(); // explicit constant mapping, never Dns.GetHostAddresses
        return null;
    }

    private static async Task<ChannelTestResult> TestOneAsync(
        ProxyConfig draft, ProxyTestChannel channel, ProxyTestTarget target, CancellationToken callerToken)
    {
        var sw = Stopwatch.StartNew();
        Endpoint proxyEp = channel == ProxyTestChannel.Http
            ? draft.HttpAddress
            : (draft.Reuse ? draft.HttpAddress : draft.SocksAddress);

        string? safeProxyHost = ResolveProxyHostForPolicy(target, proxyEp);
        if (safeProxyHost == null)
            return Fail(channel, 0, ProxyTestFailureKind.InvalidConfig,
                "隔离回环测试仅允许本机回环代理地址（127.0.0.1 / ::1 / localhost），已阻止连接该非回环代理（未发起网络）");

        string? configError = ChannelConfigValid(draft, channel);
        if (configError != null)
            return Fail(channel, 0, ProxyTestFailureKind.InvalidConfig, "配置无效（" + configError + "），未发起网络");

        using var timeoutCts = new CancellationTokenSource(target.Timeout);
        using var linkedCts = CancellationTokenSource.CreateLinkedTokenSource(callerToken, timeoutCts.Token);
        var ct = linkedCts.Token;

        try
        {
            ChannelTestResult result = channel == ProxyTestChannel.Http
                ? await RunHttpAsync(draft, safeProxyHost, target, sw, ct).ConfigureAwait(false)
                : await RunSocksAsync(draft, safeProxyHost, target, sw, ct).ConfigureAwait(false);
            return result with { LatencyMs = sw.ElapsedMilliseconds };
        }
        catch (OperationCanceledException)
        {
            sw.Stop();
            if (callerToken.IsCancellationRequested)
                return Fail(channel, sw.ElapsedMilliseconds, ProxyTestFailureKind.Cancelled, "已取消");
            string secs = target.Timeout.TotalSeconds.ToString("0.#", CultureInfo.InvariantCulture);
            return Fail(channel, sw.ElapsedMilliseconds, ProxyTestFailureKind.Timeout, $"超时（超过 {secs} 秒未完成测试）");
        }
        catch (TestFailureException tf)
        {
            sw.Stop();
            return Fail(channel, sw.ElapsedMilliseconds, tf.Kind, tf.CleanMessage);
        }
        catch (AuthenticationException)
        {
            sw.Stop();
            return Fail(channel, sw.ElapsedMilliseconds, ProxyTestFailureKind.TlsFailed, TlsMessage);
        }
        catch (SocketException se)
        {
            sw.Stop();
            if (se.SocketErrorCode == SocketError.TimedOut)
                return Fail(channel, sw.ElapsedMilliseconds, ProxyTestFailureKind.Timeout, "超时（网络连接超时）");
            return Fail(channel, sw.ElapsedMilliseconds, ProxyTestFailureKind.ConnectFailed, "连接失败（网络连接错误）");
        }
        catch
        {
            // Never surface raw exception message (may include URLs/credentials); never fall back to direct.
            sw.Stop();
            return Fail(channel, sw.ElapsedMilliseconds, ProxyTestFailureKind.ProtocolFailed, "协议或连接异常（已停止测试，未回退直连）");
        }
    }

    private const string TlsMessage = "TLS 异常（目标证书不受信任或 TLS 握手失败）";

    private static ChannelTestResult Fail(ProxyTestChannel ch, long ms, ProxyTestFailureKind kind, string summary) =>
        new(ch, false, ms, kind, summary);

    private static X509ChainPolicy? BuildChainPolicy(ProxyTestTarget target)
    {
        if (target.TestOnlyRootCa == null) return null; // null => OS platform trust chain, no custom callback
        var policy = new X509ChainPolicy
        {
            TrustMode = X509ChainTrustMode.CustomRootTrust,
            RevocationMode = X509RevocationMode.NoCheck,
            DisableCertificateDownloads = true // never fetch AIA certificates / cross-certs over network
        };
        policy.CustomTrustStore.Add(target.TestOnlyRootCa);
        return policy;
    }

    // ---------- HTTP / HTTPS proxy (HTTPS target via CONNECT) ----------

    private static async Task<ChannelTestResult> RunHttpAsync(
        ProxyConfig draft, string proxyHostResolved, ProxyTestTarget target, Stopwatch sw, CancellationToken ct)
    {
        string trimmedHost = proxyHostResolved.Trim('[', ']');
        string formattedHost = trimmedHost.Contains(':') ? "[" + trimmedHost + "]" : trimmedHost;
        int proxyPort = int.Parse(draft.HttpAddress.Port, CultureInfo.InvariantCulture);
        var proxyUri = new Uri($"http://{formattedHost}:{proxyPort}");
        var webProxy = new WebProxy(proxyUri, false)
        {
            BypassList = Array.Empty<string>(),
            // Only explicit draft credentials; never Windows default credentials.
            Credentials = draft.Auth ? new NetworkCredential(draft.Username, draft.Password) : null
        };

        var handler = new SocketsHttpHandler
        {
            UseProxy = true,
            Proxy = webProxy,
            AllowAutoRedirect = false,     // never follow redirects away from fixed target
            UseCookies = false,
            PreAuthenticate = false,       // no origin Authorization preemptively
            AutomaticDecompression = DecompressionMethods.None,
            ConnectTimeout = target.Timeout,
            MaxConnectionsPerServer = 1,
            PooledConnectionLifetime = TimeSpan.Zero,
            SslOptions = new SslClientAuthenticationOptions
            {
                TargetHost = target.Uri.DnsSafeHost,
                CertificateChainPolicy = BuildChainPolicy(target)
            }
        };

        using (handler)
        using (var client = new HttpClient(handler, disposeHandler: true) { Timeout = Timeout.InfiniteTimeSpan })
        using (var request = new HttpRequestMessage(HttpMethod.Get, target.Uri)
        {
            Version = HttpVersion.Version11,
            VersionPolicy = HttpVersionPolicy.RequestVersionExact
        })
        {
            try
            {
                using var response = await client.SendAsync(request, HttpCompletionOption.ResponseHeadersRead, ct).ConfigureAwait(false);
                sw.Stop();
                int code = (int)response.StatusCode;
                int expected = (int)target.ExpectedStatus;
                if (response.StatusCode == target.ExpectedStatus)
                    return new ChannelTestResult(ProxyTestChannel.Http, true, sw.ElapsedMilliseconds, null, $"通过 · {sw.ElapsedMilliseconds} ms");
                if (code == 407)
                    throw new TestFailureException(ProxyTestFailureKind.AuthFailed, "认证失败（代理返回 407，请检查用户名或密码）");
                if (code >= 300 && code < 400)
                    throw new TestFailureException(ProxyTestFailureKind.TargetFailed, $"目标返回 HTTP {code} 重定向（非预期 {expected}，未跟随重定向）");
                throw new TestFailureException(ProxyTestFailureKind.TargetFailed, $"目标响应非预期（HTTP {code}，预期 {expected}）");
            }
            catch (HttpRequestException hre)
            {
                if (hre.StatusCode == HttpStatusCode.ProxyAuthenticationRequired)
                    throw new TestFailureException(ProxyTestFailureKind.AuthFailed, "认证失败（代理返回 407，请检查用户名或密码）");
                if (hre.HttpRequestError == HttpRequestError.SecureConnectionError)
                    throw new TestFailureException(ProxyTestFailureKind.TlsFailed, TlsMessage);
                if (hre.HttpRequestError == HttpRequestError.ProxyTunnelError)
                {
                    if (hre.StatusCode != null)
                        throw new TestFailureException(ProxyTestFailureKind.ConnectFailed, $"连接失败（HTTP 代理拒绝建立隧道，状态码 {(int)hre.StatusCode.Value}）");
                    throw new TestFailureException(ProxyTestFailureKind.ConnectFailed, "连接失败（HTTP 代理隧道建立失败）");
                }
                if (hre.HttpRequestError == HttpRequestError.NameResolutionError)
                    throw new TestFailureException(ProxyTestFailureKind.ConnectFailed, "连接失败（代理地址 DNS 解析失败）");
                if (hre.HttpRequestError == HttpRequestError.InvalidResponse || hre.HttpRequestError == HttpRequestError.ResponseEnded)
                    throw new TestFailureException(ProxyTestFailureKind.TargetFailed, "目标响应无效或连接提前中断");
                throw new TestFailureException(ProxyTestFailureKind.ConnectFailed, "连接失败（无法经 HTTP 代理连接目标）");
            }
        }
    }

    // ---------- SOCKS5 / SOCKS5h client (RFC 1928 CONNECT + RFC 1929 user/pass) ----------

    private static async Task<ChannelTestResult> RunSocksAsync(
        ProxyConfig draft, string proxyHostResolved, ProxyTestTarget target, Stopwatch sw, CancellationToken ct)
    {
        Endpoint ep = draft.Reuse ? draft.HttpAddress : draft.SocksAddress;
        string connectHost = proxyHostResolved.Trim('[', ']');
        int proxyPort = int.Parse(ep.Port, CultureInfo.InvariantCulture);
        int targetPort = target.Uri.Port;

        using var tcp = new TcpClient { NoDelay = true };
        try { await tcp.ConnectAsync(connectHost, proxyPort, ct).ConfigureAwait(false); }
        catch (SocketException) { throw new TestFailureException(ProxyTestFailureKind.ConnectFailed, "连接失败（无法连接 SOCKS 代理服务器）"); }

        NetworkStream stream = tcp.GetStream();
        try
        {
            await SocksHandshakeAsync(stream, draft, ct).ConfigureAwait(false);
            await SocksConnectAsync(stream, target, draft.SchemeNormalized, targetPort, ct).ConfigureAwait(false);
        }
        catch (TestFailureException) { throw; }
        catch (OperationCanceledException) { throw; }
        catch (Exception ex) when (ex is IOException || ex is SocketException)
        {
            throw new TestFailureException(ProxyTestFailureKind.ProtocolFailed, "协议异常（SOCKS 握手或隧道建立中断）");
        }

        // Tunnel established. Never fall back to direct: all target traffic below goes over SOCKS tunnel.
        using var ssl = new SslStream(stream, leaveInnerStreamOpen: false);
        try
        {
            await ssl.AuthenticateAsClientAsync(new SslClientAuthenticationOptions
            {
                TargetHost = target.Uri.DnsSafeHost,
                CertificateChainPolicy = BuildChainPolicy(target)
            }, ct).ConfigureAwait(false);
        }
        catch (OperationCanceledException) { throw; }
        catch (Exception ex) when (ex is AuthenticationException || ex is IOException)
        {
            throw new TestFailureException(ProxyTestFailureKind.TlsFailed, TlsMessage);
        }

        try
        {
            string requestText = "GET " + target.Uri.PathAndQuery + " HTTP/1.1\r\nHost: " + target.Uri.Authority +
                "\r\nConnection: close\r\n\r\n";
            byte[] reqBytes = Encoding.ASCII.GetBytes(requestText);
            await ssl.WriteAsync(reqBytes.AsMemory(), ct).ConfigureAwait(false);

            var headerBytes = new List<byte>(256);
            byte[] buf = new byte[1024];
            bool headersComplete = false;
            while (headerBytes.Count < 16384)
            {
                int n = await ssl.ReadAsync(buf.AsMemory(0, Math.Min(buf.Length, 16384 - headerBytes.Count)), ct).ConfigureAwait(false);
                if (n == 0) break;
                for (int i = 0; i < n; i++) headerBytes.Add(buf[i]);
                int count = headerBytes.Count;
                if (count >= 4 && headerBytes[count - 4] == '\r' && headerBytes[count - 3] == '\n' &&
                    headerBytes[count - 2] == '\r' && headerBytes[count - 1] == '\n')
                {
                    headersComplete = true;
                    break;
                }
            }

            sw.Stop();
            if (!headersComplete)
                throw new TestFailureException(ProxyTestFailureKind.ProtocolFailed,
                    "协议异常（目标 HTTP 标头不完整，缺少结束空行）");

            string headers = Encoding.ASCII.GetString(headerBytes.ToArray());
            string statusLine = headers.Split("\r\n", 2)[0];
            // Strict minimal HTTP/1.x status line: "HTTP/1.<d> SP <3-digit-code>[ SP reason]" with no control chars.
            if (!IsValidHttpStatusLine(statusLine) ||
                !int.TryParse(statusLine.Substring(9, 3), NumberStyles.None, CultureInfo.InvariantCulture, out int code) ||
                code < 100 || code > 599)
                throw new TestFailureException(ProxyTestFailureKind.ProtocolFailed, "协议异常（目标 HTTP/1.x 状态行不合法）");

            int expected = (int)target.ExpectedStatus;
            if (code == expected)
                return new ChannelTestResult(ProxyTestChannel.Socks, true, sw.ElapsedMilliseconds, null, $"通过 · {sw.ElapsedMilliseconds} ms");
            if (code == 407)
                throw new TestFailureException(ProxyTestFailureKind.AuthFailed, "认证失败（代理返回 407，请检查用户名或密码）");
            if (code >= 300 && code < 400)
                throw new TestFailureException(ProxyTestFailureKind.TargetFailed, $"目标返回 HTTP {code} 重定向（非预期 {expected}，未跟随重定向）");
            throw new TestFailureException(ProxyTestFailureKind.TargetFailed, $"目标响应非预期（HTTP {code}，预期 {expected}）");
        }
        catch (TestFailureException) { throw; }
        catch (OperationCanceledException) { throw; }
        catch (Exception ex) when (ex is IOException || ex is SocketException)
        {
            throw new TestFailureException(ProxyTestFailureKind.TargetFailed, "目标异常（读取目标响应中断）");
        }
    }

    private static async Task SocksHandshakeAsync(NetworkStream stream, ProxyConfig draft, CancellationToken ct)
    {
        // Offer exactly the mode matching draft intent so auth expectations are unambiguous.
        byte method = draft.Auth ? (byte)0x02 : (byte)0x00;
        await stream.WriteAsync(new byte[] { 0x05, 0x01, method }.AsMemory(), ct).ConfigureAwait(false);

        byte[] greetingReply = new byte[2];
        await ReadExactAsync(stream, greetingReply, ct).ConfigureAwait(false);
        if (greetingReply[0] != 0x05)
            throw new TestFailureException(ProxyTestFailureKind.ProtocolFailed, "协议异常（SOCKS 版本响应无效）");

        if (greetingReply[1] == 0xFF)
            throw new TestFailureException(ProxyTestFailureKind.AuthFailed,
                draft.Auth ? "认证失败（SOCKS 代理不接受用户名密码认证方式）" : "认证失败（SOCKS 代理要求认证但未启用认证）");

        // Strictly require the server-selected method to equal the method we offered:
        // never send username/password when draft.Auth=false (even if creds remain in form), and never
        // silently continue unauthenticated when draft.Auth=true and server returns 0x00.
        if (greetingReply[1] != method)
        {
            throw new TestFailureException(ProxyTestFailureKind.AuthFailed,
                draft.Auth
                    ? "认证失败（SOCKS 代理未按协商使用用户名密码认证）"
                    : "认证失败（SOCKS 代理返回了未提供的认证方法，已拒绝发送凭据）");
        }

        if (method == 0x02)
        {
            byte[] u = Encoding.UTF8.GetBytes(draft.Username);
            byte[] p = Encoding.UTF8.GetBytes(draft.Password);
            var packet = new byte[3 + u.Length + p.Length];
            packet[0] = 0x01;
            packet[1] = (byte)u.Length;
            Buffer.BlockCopy(u, 0, packet, 2, u.Length);
            packet[2 + u.Length] = (byte)p.Length;
            Buffer.BlockCopy(p, 0, packet, 3 + u.Length, p.Length);
            await stream.WriteAsync(packet.AsMemory(), ct).ConfigureAwait(false);

            byte[] authReply = new byte[2];
            await ReadExactAsync(stream, authReply, ct).ConfigureAwait(false);
            if (authReply[0] != 0x01)
                throw new TestFailureException(ProxyTestFailureKind.ProtocolFailed, "协议异常（SOCKS 用户名密码认证回复版本无效）");
            if (authReply[1] != 0x00)
                throw new TestFailureException(ProxyTestFailureKind.AuthFailed, "认证失败（SOCKS 代理拒绝了用户名或密码）");
        }
    }

    private static async Task SocksConnectAsync(NetworkStream stream, ProxyTestTarget target, string scheme, int targetPort, CancellationToken ct)
    {
        var addrPart = new List<byte>();
        if (string.Equals(scheme, "socks5", StringComparison.OrdinalIgnoreCase))
        {
            // SOCKS5 local resolution: client resolves target host locally and sends IP ATYP to proxy.
            IPAddress ip;
            if (IPAddress.TryParse(target.Uri.Host, out var literal)) ip = literal;
            else
            {
                IPAddress[] resolved;
                try { resolved = await Dns.GetHostAddressesAsync(target.Uri.DnsSafeHost, ct).ConfigureAwait(false); }
                catch (SocketException) { throw new TestFailureException(ProxyTestFailureKind.ConnectFailed, "连接失败（本地解析目标地址失败）"); }
                ip = resolved.FirstOrDefault(a => a.AddressFamily == AddressFamily.InterNetwork) ?? resolved.FirstOrDefault()
                    ?? throw new TestFailureException(ProxyTestFailureKind.ConnectFailed, "连接失败（本地解析目标地址无结果）");
            }
            byte[] bytes = ip.GetAddressBytes();
            addrPart.Add(ip.AddressFamily == AddressFamily.InterNetwork ? (byte)0x01 : (byte)0x04);
            addrPart.AddRange(bytes);
        }
        else
        {
            // socks5h: proxy resolves domain remotely (ATYP 0x03). IP literals are sent as IP ATYP.
            if (IPAddress.TryParse(target.Uri.Host, out var literalIp))
            {
                byte[] bytes = literalIp.GetAddressBytes();
                addrPart.Add(literalIp.AddressFamily == AddressFamily.InterNetwork ? (byte)0x01 : (byte)0x04);
                addrPart.AddRange(bytes);
            }
            else
            {
                byte[] domain = Encoding.UTF8.GetBytes(target.Uri.DnsSafeHost);
                if (domain.Length is < 1 or > 253)
                    throw new TestFailureException(ProxyTestFailureKind.InvalidConfig, "配置无效（目标域名长度不适用于 SOCKS5h）");
                addrPart.Add(0x03);
                addrPart.Add((byte)domain.Length);
                addrPart.AddRange(domain);
            }
        }

        var request = new List<byte> { 0x05, 0x01, 0x00 };
        request.AddRange(addrPart);
        request.Add((byte)((targetPort >> 8) & 0xFF));
        request.Add((byte)(targetPort & 0xFF));
        await stream.WriteAsync(request.ToArray().AsMemory(), ct).ConfigureAwait(false);

        byte[] head = new byte[4];
        await ReadExactAsync(stream, head, ct).ConfigureAwait(false);
        if (head[0] != 0x05)
            throw new TestFailureException(ProxyTestFailureKind.ProtocolFailed, "协议异常（SOCKS 连接响应版本无效）");

        byte atyp = head[3];
        if (atyp == 0x01) await ReadExactAsync(stream, new byte[4], ct).ConfigureAwait(false);
        else if (atyp == 0x04) await ReadExactAsync(stream, new byte[16], ct).ConfigureAwait(false);
        else if (atyp == 0x03)
        {
            byte[] lenBuf = new byte[1];
            await ReadExactAsync(stream, lenBuf, ct).ConfigureAwait(false);
            await ReadExactAsync(stream, new byte[lenBuf[0]], ct).ConfigureAwait(false);
        }
        else throw new TestFailureException(ProxyTestFailureKind.ProtocolFailed, "协议异常（SOCKS 响应地址类型无效）");
        await ReadExactAsync(stream, new byte[2], ct).ConfigureAwait(false); // BND.PORT

        byte rep = head[1];
        if (rep == 0x00) return;
        if (rep == 0x07 || rep == 0x08)
            throw new TestFailureException(ProxyTestFailureKind.ProtocolFailed, "协议异常（SOCKS 代理不支持该命令或地址类型）");
        if (rep == 0x02)
            throw new TestFailureException(ProxyTestFailureKind.ConnectFailed, "连接失败（SOCKS 代理规则禁止访问目标）");
        throw new TestFailureException(ProxyTestFailureKind.ConnectFailed, "连接失败（SOCKS 代理无法连接目标）");
    }

    private static bool IsValidHttpStatusLine(string line)
    {
        // Minimum form: "HTTP/1.x SP NNN" (12 chars); optional reason starts with SP.
        if (line.Length < 12) return false;
        if (!line.StartsWith("HTTP/1.", StringComparison.Ordinal)) return false;
        if (!char.IsAsciiDigit(line[7])) return false;
        if (line[8] != ' ') return false;
        for (int i = 9; i < 12; i++) if (!char.IsAsciiDigit(line[i])) return false;
        if (line.Length > 12 && line[12] != ' ') return false;
        foreach (char c in line)
            if ((c < 0x20 && c != ' ') || c == 0x7F) return false; // reject CR/LF/NUL/control chars
        return true;
    }

    private static async Task ReadExactAsync(Stream stream, byte[] buffer, CancellationToken ct)
    {
        int offset = 0;
        while (offset < buffer.Length)
        {
            int n = await stream.ReadAsync(buffer.AsMemory(offset, buffer.Length - offset), ct).ConfigureAwait(false);
            if (n == 0) throw new EndOfStreamException();
            offset += n;
        }
    }

    private sealed class TestFailureException(ProxyTestFailureKind kind, string cleanMessage) : Exception
    {
        public ProxyTestFailureKind Kind { get; } = kind;
        public string CleanMessage { get; } = cleanMessage;
    }
}
