using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Net;
using System.Net.Security;
using System.Net.Sockets;
using System.Security.Cryptography;
using System.Security.Cryptography.X509Certificates;
using System.Text;
using System.Text.Json;
using System.Threading;
using System.Threading.Tasks;

namespace ProxyEnv.Testing;

internal enum LoopbackTargetMode { Normal204, Redirect, SlowResponse, CustomStatus, CloseImmediately, RawResponse }
internal enum LoopbackSocksAuthMode { None, UserPass, RejectPassword, BadGreetingVersion, HangGreeting }

// Loopback-only fixture for tests. All listeners bind 127.0.0.1 with dynamic ports. Certificates stay in
// memory / user-key temporary handles and are disposed on Dispose(). Never logs passwords or auth headers.
internal sealed class LoopbackFixture : IDisposable
{
    public X509Certificate2 TestCaCert { get; }          // root CA (with key, used only by fixture issuer)
    public X509Certificate2 PublicCaCert { get; }        // public-only CA for client CustomRootTrust
    private readonly X509Certificate2 serverCert;
    private readonly X509Certificate2 untrustedServerCert;

    private readonly TcpListener targetListener;
    private readonly TcpListener untrustedTargetListener;
    private readonly TcpListener httpProxyListener;
    private readonly TcpListener socksProxyListener;
    private readonly CancellationTokenSource stopCts = new();
    private readonly object sync = new();

    public int TargetPort { get; }
    public int UntrustedTargetPort { get; }
    public int HttpProxyPort { get; }
    public int SocksProxyPort { get; }

    // Expected synthetic test credentials (never real user credentials).
    public string ExpectedUsername = "loopuser";
    public string ExpectedPassword = "LoopPass_123:abc";

    public volatile LoopbackTargetMode TargetMode = LoopbackTargetMode.Normal204;
    public volatile int TargetStatusCode = 403;

    public volatile bool HttpRequireAuth = true;
    public volatile bool HttpRejectAuth = false;
    public volatile int HttpStatusOverride = 0;      // e.g. 502 -> reply status instead of tunnel
    public volatile int HttpDelayMs = 0;

    public volatile LoopbackSocksAuthMode SocksAuthMode = LoopbackSocksAuthMode.None;
    public volatile int SocksReplyCodeOverride = -1; // e.g. 5 -> proxy connection refused
    public volatile int SocksDelayMs = 0;
    public volatile bool SocksBadVersion = false;
    public volatile int SocksGreetingMethodOverride = -1; // >=0: reply 0x05 + this method byte regardless of offered methods
    public volatile int SocksAuthReplyVersion = 0x01;     // RFC1929 version byte in auth reply (default 0x01)
    public volatile string RawResponseText = "";

    private int targetRequests, targetEscapes, targetSawProxyAuth, httpAccepted, httpTunnels, httpAuthRejected;
    private int socksAccepted, socksTunnels, socksAuthRejected, socksAuthOk, socksRemoteDns, socksBytesAfterGreeting;
    private readonly List<int> socksAtyps = new();
    private readonly List<string> socksDomains = new();

    public LoopbackFixture()
    {
        // Trusted CA for positive TLS validation tests (extensions set before CreateSelfSigned).
        using var rsaCa = RSA.Create(2048);
        var caReq2 = new CertificateRequest("CN=ProxyEnv2-Loopback-TestCA", rsaCa, HashAlgorithmName.SHA256, RSASignaturePadding.Pkcs1);
        caReq2.CertificateExtensions.Add(new X509BasicConstraintsExtension(true, false, 0, true));
        caReq2.CertificateExtensions.Add(new X509KeyUsageExtension(X509KeyUsageFlags.KeyCertSign | X509KeyUsageFlags.CrlSign, false));
        TestCaCert = caReq2.CreateSelfSigned(DateTimeOffset.UtcNow.AddDays(-1), DateTimeOffset.UtcNow.AddDays(2));
        PublicCaCert = X509CertificateLoader.LoadCertificate(TestCaCert.Export(X509ContentType.Cert));
        serverCert = MakeServerCert(rsaCa, TestCaCert);

        // Separate untrusted CA (never in client CustomTrustStore) for negative platform TLS tests.
        using var rsaBadCa = RSA.Create(2048);
        var badCaReq = new CertificateRequest("CN=ProxyEnv2-Untrusted-CA", rsaBadCa, HashAlgorithmName.SHA256, RSASignaturePadding.Pkcs1);
        badCaReq.CertificateExtensions.Add(new X509BasicConstraintsExtension(true, false, 0, true));
        using var untrustedCa = badCaReq.CreateSelfSigned(DateTimeOffset.UtcNow.AddDays(-1), DateTimeOffset.UtcNow.AddDays(2));
        untrustedServerCert = MakeServerCert(rsaBadCa, untrustedCa);

        targetListener = new TcpListener(IPAddress.Loopback, 0);
        targetListener.Start();
        TargetPort = ((IPEndPoint)targetListener.LocalEndpoint).Port;

        untrustedTargetListener = new TcpListener(IPAddress.Loopback, 0);
        untrustedTargetListener.Start();
        UntrustedTargetPort = ((IPEndPoint)untrustedTargetListener.LocalEndpoint).Port;

        httpProxyListener = new TcpListener(IPAddress.Loopback, 0);
        httpProxyListener.Start();
        HttpProxyPort = ((IPEndPoint)httpProxyListener.LocalEndpoint).Port;

        socksProxyListener = new TcpListener(IPAddress.Loopback, 0);
        socksProxyListener.Start();
        SocksProxyPort = ((IPEndPoint)socksProxyListener.LocalEndpoint).Port;

        _ = Task.Run(() => AcceptLoopAsync(targetListener, HandleTargetAsync));
        _ = Task.Run(() => AcceptLoopAsync(untrustedTargetListener, HandleTargetAsync));
        _ = Task.Run(() => AcceptLoopAsync(httpProxyListener, HandleHttpProxyAsync));
        _ = Task.Run(() => AcceptLoopAsync(socksProxyListener, HandleSocksAsync));
    }

    private static X509Certificate2 MakeServerCert(RSA caKey, X509Certificate2 caCert)
    {
        using var rsaSrv = RSA.Create(2048);
        var req = new CertificateRequest("CN=localhost", rsaSrv, HashAlgorithmName.SHA256, RSASignaturePadding.Pkcs1);
        req.CertificateExtensions.Add(new X509BasicConstraintsExtension(false, false, 0, false));
        req.CertificateExtensions.Add(new X509KeyUsageExtension(X509KeyUsageFlags.DigitalSignature | X509KeyUsageFlags.KeyEncipherment, false));
        req.CertificateExtensions.Add(new X509EnhancedKeyUsageExtension(new OidCollection { new Oid("1.3.6.1.5.5.7.3.1") }, false));
        var san = new SubjectAlternativeNameBuilder();
        san.AddDnsName("localhost");
        san.AddIpAddress(IPAddress.Loopback);
        req.CertificateExtensions.Add(san.Build());
        using var pub = req.Create(caCert, DateTimeOffset.UtcNow.AddDays(-1), DateTimeOffset.UtcNow.AddDays(1), Guid.NewGuid().ToByteArray());
        using var withKey = pub.CopyWithPrivateKey(rsaSrv);
        // UserKeySet without PersistKeySet: Schannel-compatible, auto-cleaned on Dispose.
        return X509CertificateLoader.LoadPkcs12(withKey.Export(X509ContentType.Pfx), null,
            X509KeyStorageFlags.UserKeySet | X509KeyStorageFlags.Exportable);
    }

    private async Task AcceptLoopAsync(TcpListener listener, Func<TcpClient, Task> handler)
    {
        while (!stopCts.IsCancellationRequested)
        {
            TcpClient client;
            try { client = await listener.AcceptTcpClientAsync(stopCts.Token).ConfigureAwait(false); }
            catch { break; }
            _ = Task.Run(async () =>
            {
                try { await handler(client).ConfigureAwait(false); }
                catch { }
                finally { try { client.Dispose(); } catch { } }
            });
        }
    }

    private async Task HandleTargetAsync(TcpClient client)
    {
        using var ssl = new SslStream(client.GetStream(), false);
        int localPort = ((IPEndPoint)client.Client.LocalEndPoint!).Port;
        X509Certificate2 cert = localPort == UntrustedTargetPort ? untrustedServerCert : serverCert;

        await ssl.AuthenticateAsServerAsync(new SslServerAuthenticationOptions
        {
            ServerCertificate = cert,
            EnabledSslProtocols = System.Security.Authentication.SslProtocols.None
        }, stopCts.Token).ConfigureAwait(false);

        string header = await ReadHttpHeaderAsync(ssl, stopCts.Token).ConfigureAwait(false);
        if (header.Length == 0) return;

        string firstLine = header.Split("\r\n")[0];
        string path = firstLine.Split(' ').Length > 1 ? firstLine.Split(' ')[1] : "/";
        bool sawProxyAuth = header.IndexOf("Proxy-Authorization:", StringComparison.OrdinalIgnoreCase) >= 0;
        Interlocked.Increment(ref targetRequests);
        if (sawProxyAuth) Interlocked.Increment(ref targetSawProxyAuth);

        if (path.StartsWith("/escape", StringComparison.Ordinal))
        {
            Interlocked.Increment(ref targetEscapes);
            await WriteAsciiAsync(ssl, "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", stopCts.Token).ConfigureAwait(false);
            return;
        }

        switch (TargetMode)
        {
            case LoopbackTargetMode.Normal204:
                await WriteAsciiAsync(ssl, "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", stopCts.Token).ConfigureAwait(false);
                break;
            case LoopbackTargetMode.Redirect:
                await WriteAsciiAsync(ssl, "HTTP/1.1 302 Found\r\nLocation: https://localhost:" + TargetPort + "/escape\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", stopCts.Token).ConfigureAwait(false);
                break;
            case LoopbackTargetMode.SlowResponse:
                try { await Task.Delay(TimeSpan.FromSeconds(30), stopCts.Token).ConfigureAwait(false); } catch { }
                break;
            case LoopbackTargetMode.CustomStatus:
                int code = TargetStatusCode;
                await WriteAsciiAsync(ssl, $"HTTP/1.1 {code} Custom\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", stopCts.Token).ConfigureAwait(false);
                break;
            case LoopbackTargetMode.CloseImmediately:
                break;
            case LoopbackTargetMode.RawResponse:
                if (!string.IsNullOrEmpty(RawResponseText))
                {
                    byte[] raw = Encoding.ASCII.GetBytes(RawResponseText);
                    await ssl.WriteAsync(raw.AsMemory(), CancellationToken.None).ConfigureAwait(false);
                }
                break;
        }
    }

    private async Task HandleHttpProxyAsync(TcpClient client)
    {
        Interlocked.Increment(ref httpAccepted);
        NetworkStream stream = client.GetStream();
        string header = await ReadHttpHeaderAsync(stream, stopCts.Token).ConfigureAwait(false);
        if (header.Length == 0) return;
        string firstLine = header.Split("\r\n")[0];

        string? authHeader = header.Split("\r\n").FirstOrDefault(l => l.StartsWith("Proxy-Authorization:", StringComparison.OrdinalIgnoreCase));
        bool authOk = false;
        if (authHeader != null)
        {
            string token = authHeader["Proxy-Authorization:".Length..].Trim();
            if (token.StartsWith("Basic ", StringComparison.OrdinalIgnoreCase))
            {
                try
                {
                    string decoded = Encoding.UTF8.GetString(Convert.FromBase64String(token[6..].Trim()));
                    string expected = ExpectedUsername + ":" + ExpectedPassword;
                    authOk = decoded == expected;
                }
                catch { authOk = false; }
            }
        }

        if (HttpRejectAuth || (HttpRequireAuth && !authOk))
        {
            Interlocked.Increment(ref httpAuthRejected);
            await WriteAsciiAsync(stream, "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"loopback\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", stopCts.Token).ConfigureAwait(false);
            return;
        }

        if (HttpDelayMs > 0)
        {
            try { await Task.Delay(HttpDelayMs, stopCts.Token).ConfigureAwait(false); } catch { return; }
        }

        if (HttpStatusOverride > 0)
        {
            await WriteAsciiAsync(stream, $"HTTP/1.1 {HttpStatusOverride} ProxyError\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", stopCts.Token).ConfigureAwait(false);
            return;
        }

        // CONNECT host:port HTTP/1.1 -> only ever dial fixture's own loopback target listeners.
        int colonIdx = firstLine.LastIndexOf(':');
        int spIdx = colonIdx >= 0 ? firstLine.IndexOf(' ', colonIdx) : -1;
        int reqPort = 0;
        if (colonIdx > 0)
        {
            string portPart = spIdx > colonIdx ? firstLine[(colonIdx + 1)..spIdx] : firstLine[(colonIdx + 1)..];
            int.TryParse(portPart, out reqPort);
        }
        if (reqPort != TargetPort && reqPort != UntrustedTargetPort)
        {
            await WriteAsciiAsync(stream, "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", stopCts.Token).ConfigureAwait(false);
            return;
        }

        await WriteAsciiAsync(stream, "HTTP/1.1 200 Connection Established\r\n\r\n", stopCts.Token).ConfigureAwait(false);
        Interlocked.Increment(ref httpTunnels);
        using var upstream = new TcpClient();
        await upstream.ConnectAsync(IPAddress.Loopback, reqPort, stopCts.Token).ConfigureAwait(false);
        await PumpBothAsync(stream, upstream.GetStream(), stopCts.Token).ConfigureAwait(false);
    }

    private async Task HandleSocksAsync(TcpClient client)
    {
        Interlocked.Increment(ref socksAccepted);
        NetworkStream stream = client.GetStream();

        byte[] g = new byte[2];
        await ReadExactAsync(stream, g, stopCts.Token).ConfigureAwait(false);
        if (g[0] != 0x05) return;
        byte[] methods = new byte[g[1]];
        await ReadExactAsync(stream, methods, stopCts.Token).ConfigureAwait(false);

        if (SocksDelayMs > 0)
        {
            try { await Task.Delay(SocksDelayMs, stopCts.Token).ConfigureAwait(false); } catch { return; }
        }
        if (SocksAuthMode == LoopbackSocksAuthMode.HangGreeting)
        {
            try { await Task.Delay(TimeSpan.FromSeconds(30), stopCts.Token).ConfigureAwait(false); } catch { }
            return;
        }
        if (SocksBadVersion || SocksAuthMode == LoopbackSocksAuthMode.BadGreetingVersion)
        {
            await stream.WriteAsync(new byte[] { 0x04, 0x00 }.AsMemory(), stopCts.Token).ConfigureAwait(false);
            return;
        }

        if (SocksGreetingMethodOverride >= 0)
        {
            // Malicious/misbehaving proxy reply override: reply chosen method, then observe how many bytes
            // the client actually sends on the wire after greeting before closing (must be 0 if it refuses).
            await stream.WriteAsync(new byte[] { 0x05, (byte)SocksGreetingMethodOverride }.AsMemory(), CancellationToken.None).ConfigureAwait(false);
            using var readCts = new CancellationTokenSource(400);
            var tmp = new byte[512];
            try
            {
                while (true)
                {
                    int n = await stream.ReadAsync(tmp.AsMemory(), readCts.Token).ConfigureAwait(false);
                    if (n <= 0) break;
                    Interlocked.Add(ref socksBytesAfterGreeting, n);
                }
            }
            catch { }
            return;
        }

        var mode = SocksAuthMode;
        if (mode == LoopbackSocksAuthMode.UserPass || mode == LoopbackSocksAuthMode.RejectPassword)
        {
            if (!methods.Contains((byte)0x02))
            {
                await stream.WriteAsync(new byte[] { 0x05, 0xFF }.AsMemory(), stopCts.Token).ConfigureAwait(false);
                return;
            }
            await stream.WriteAsync(new byte[] { 0x05, 0x02 }.AsMemory(), stopCts.Token).ConfigureAwait(false);
            byte[] ah = new byte[2];
            await ReadExactAsync(stream, ah, stopCts.Token).ConfigureAwait(false);
            byte[] u = new byte[ah[1]];
            await ReadExactAsync(stream, u, stopCts.Token).ConfigureAwait(false);
            byte[] pl = new byte[1];
            await ReadExactAsync(stream, pl, stopCts.Token).ConfigureAwait(false);
            byte[] p = new byte[pl[0]];
            await ReadExactAsync(stream, p, stopCts.Token).ConfigureAwait(false);

            string user = Encoding.UTF8.GetString(u);
            string pass = Encoding.UTF8.GetString(p);
            bool ok = mode != LoopbackSocksAuthMode.RejectPassword && user == ExpectedUsername && pass == ExpectedPassword;
            byte verByte = (byte)SocksAuthReplyVersion;
            if (!ok)
            {
                Interlocked.Increment(ref socksAuthRejected);
                await stream.WriteAsync(new byte[] { verByte, 0x01 }.AsMemory(), stopCts.Token).ConfigureAwait(false);
                return;
            }
            Interlocked.Increment(ref socksAuthOk);
            await stream.WriteAsync(new byte[] { verByte, 0x00 }.AsMemory(), stopCts.Token).ConfigureAwait(false);
            if (verByte != 0x01) return; // fixture also avoids tunneling on intentionally malformed version replies
        }
        else
        {
            if (!methods.Contains((byte)0x00))
            {
                await stream.WriteAsync(new byte[] { 0x05, 0xFF }.AsMemory(), stopCts.Token).ConfigureAwait(false);
                return;
            }
            await stream.WriteAsync(new byte[] { 0x05, 0x00 }.AsMemory(), stopCts.Token).ConfigureAwait(false);
        }

        byte[] head = new byte[4];
        await ReadExactAsync(stream, head, stopCts.Token).ConfigureAwait(false);
        if (head[0] != 0x05 || head[1] != 0x01) return;
        byte atyp = head[3];
        lock (sync) socksAtyps.Add(atyp);

        if (atyp == 0x01)
        {
            byte[] ip = new byte[4]; await ReadExactAsync(stream, ip, stopCts.Token).ConfigureAwait(false);
        }
        else if (atyp == 0x04)
        {
            byte[] ip = new byte[16]; await ReadExactAsync(stream, ip, stopCts.Token).ConfigureAwait(false);
        }
        else if (atyp == 0x03)
        {
            byte[] lenB = new byte[1]; await ReadExactAsync(stream, lenB, stopCts.Token).ConfigureAwait(false);
            byte[] dom = new byte[lenB[0]]; await ReadExactAsync(stream, dom, stopCts.Token).ConfigureAwait(false);
            string domain = Encoding.UTF8.GetString(dom);
            lock (sync) socksDomains.Add(domain);
            // Proxy-side resolution (socks5h): resolve domain via DNS locally on fixture proxy.
            try { _ = await Dns.GetHostAddressesAsync(domain, stopCts.Token).ConfigureAwait(false); } catch { }
            Interlocked.Increment(ref socksRemoteDns);
        }
        byte[] portB = new byte[2];
        await ReadExactAsync(stream, portB, stopCts.Token).ConfigureAwait(false);
        int reqPort = (portB[0] << 8) | portB[1];

        // Only ever dial fixture's own loopback target listeners; never arbitrary hosts/ports.
        bool allowedPort = reqPort == TargetPort || reqPort == UntrustedTargetPort;
        byte rep = SocksReplyCodeOverride >= 0 ? (byte)SocksReplyCodeOverride : (byte)(allowedPort ? 0x00 : 0x05);
        await stream.WriteAsync(new byte[] { 0x05, rep, 0x00, 0x01, 127, 0, 0, 1, 0, 0 }.AsMemory(), stopCts.Token).ConfigureAwait(false);
        if (rep != 0x00) return;

        Interlocked.Increment(ref socksTunnels);
        using var upstream = new TcpClient();
        await upstream.ConnectAsync(IPAddress.Loopback, reqPort, stopCts.Token).ConfigureAwait(false);
        await PumpBothAsync(stream, upstream.GetStream(), stopCts.Token).ConfigureAwait(false);
    }

    private static async Task<string> ReadHttpHeaderAsync(Stream stream, CancellationToken ct)
    {
        var bytes = new List<byte>(256);
        byte[] one = new byte[1];
        while (bytes.Count < 16384)
        {
            int n = await stream.ReadAsync(one.AsMemory(0, 1), ct).ConfigureAwait(false);
            if (n == 0) break;
            bytes.Add(one[0]);
            int c = bytes.Count;
            if (c >= 4 && bytes[c - 4] == '\r' && bytes[c - 3] == '\n' && bytes[c - 2] == '\r' && bytes[c - 1] == '\n')
                return Encoding.ASCII.GetString(bytes.ToArray());
        }
        return Encoding.ASCII.GetString(bytes.ToArray());
    }

    private static async Task ReadExactAsync(Stream stream, byte[] buf, CancellationToken ct)
    {
        int off = 0;
        while (off < buf.Length)
        {
            int n = await stream.ReadAsync(buf.AsMemory(off, buf.Length - off), ct).ConfigureAwait(false);
            if (n == 0) throw new EndOfStreamException();
            off += n;
        }
    }

    private static async Task WriteAsciiAsync(Stream stream, string text, CancellationToken ct)
    {
        byte[] b = Encoding.ASCII.GetBytes(text);
        await stream.WriteAsync(b.AsMemory(), ct).ConfigureAwait(false);
        await stream.FlushAsync(ct).ConfigureAwait(false);
    }

    private static async Task PumpBothAsync(Stream a, Stream b, CancellationToken ct)
    {
        var t1 = Task.Run(async () =>
        {
            byte[] buf = new byte[8192];
            try { int n; while ((n = await a.ReadAsync(buf.AsMemory(), ct).ConfigureAwait(false)) > 0) await b.WriteAsync(buf.AsMemory(0, n), ct).ConfigureAwait(false); }
            catch { }
        });
        var t2 = Task.Run(async () =>
        {
            byte[] buf = new byte[8192];
            try { int n; while ((n = await b.ReadAsync(buf.AsMemory(), ct).ConfigureAwait(false)) > 0) await a.WriteAsync(buf.AsMemory(0, n), ct).ConfigureAwait(false); }
            catch { }
        });
        await Task.WhenAny(t1, t2).ConfigureAwait(false);
    }

    public string GetStatsJson()
    {
        List<int> atyps; List<string> domains;
        lock (sync) { atyps = socksAtyps.ToList(); domains = socksDomains.ToList(); }
        using var ms = new MemoryStream();
        using (var w = new Utf8JsonWriter(ms))
        {
            w.WriteStartObject();
            w.WriteNumber("targetRequests", Volatile.Read(ref targetRequests));
            w.WriteNumber("targetEscapes", Volatile.Read(ref targetEscapes));
            w.WriteNumber("targetSawProxyAuth", Volatile.Read(ref targetSawProxyAuth));
            w.WriteNumber("httpAccepted", Volatile.Read(ref httpAccepted));
            w.WriteNumber("httpTunnels", Volatile.Read(ref httpTunnels));
            w.WriteNumber("httpAuthRejected", Volatile.Read(ref httpAuthRejected));
            w.WriteNumber("socksAccepted", Volatile.Read(ref socksAccepted));
            w.WriteNumber("socksTunnels", Volatile.Read(ref socksTunnels));
            w.WriteNumber("socksAuthRejected", Volatile.Read(ref socksAuthRejected));
            w.WriteNumber("socksAuthOk", Volatile.Read(ref socksAuthOk));
            w.WriteNumber("socksRemoteDns", Volatile.Read(ref socksRemoteDns));
            w.WriteNumber("socksBytesAfterGreeting", Volatile.Read(ref socksBytesAfterGreeting));
            w.WriteStartArray("socksAtyps");
            foreach (int a in atyps) w.WriteNumberValue(a);
            w.WriteEndArray();
            w.WriteStartArray("socksDomains");
            foreach (string d in domains) w.WriteStringValue(d);
            w.WriteEndArray();
            w.WriteEndObject();
        }
        return Encoding.UTF8.GetString(ms.ToArray());
    }

    public void Dispose()
    {
        try { stopCts.Cancel(); } catch { }
        try { targetListener.Stop(); } catch { }
        try { untrustedTargetListener.Stop(); } catch { }
        try { httpProxyListener.Stop(); } catch { }
        try { socksProxyListener.Stop(); } catch { }
        try { serverCert.Dispose(); } catch { }
        try { untrustedServerCert.Dispose(); } catch { }
        try { PublicCaCert.Dispose(); } catch { }
        try { TestCaCert.Dispose(); } catch { }
        stopCts.Dispose();
    }
}
