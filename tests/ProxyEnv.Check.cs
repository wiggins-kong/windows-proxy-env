#!/usr/bin/env dotnet
#:include ../src/ProxyEnv.App/ProxyConfig.cs
using ProxyEnv;

static void Check(bool condition, string scenario)
{
    if (!condition) throw new Exception(scenario);
}

var original = ProxyConfig.Initial;
var edited = original with { HttpAddress = new("127.0.0.1", "8080") };
Check(edited.Valid && edited.Values().SequenceEqual(new[] {
    "http://127.0.0.1:8080", "http://127.0.0.1:8080", "socks5h://127.0.0.1:8080", "localhost,127.0.0.1"
}), "shared port");
var independent = edited with { Reuse = false, Scheme = "socks5", Http = false };
Check(independent.Values()[2] == "socks5://localhost:7890" && independent.Values()[0] == "未设置", "independent SOCKS");
Check(!(independent with { Socks = false }).Valid, "missing protocol");
var invalid = independent with { HttpAddress = new("http://localhost", "0") };
Check(invalid.Valid && !(invalid with { Reuse = true }).Valid, "only validate active endpoints");
Check(new Endpoint("proxy-1.local", "65535").Valid, "valid DNS name and maximum port");
Check(!invalid.HttpAddress.HostValid && !invalid.HttpAddress.PortValid, "simultaneous host and port errors");
var bothInvalid = invalid with { Http = true, SocksAddress = new("127.1", "65536") };
Check(!bothInvalid.Valid && bothInvalid.Values().Take(3).All(v => v == "待修正"), "independent invalid endpoints");
Check(!(edited with { Bypass = "localhost,,example.com" }).Valid, "empty bypass entry");
Check((edited with { Auth = true }).Values().Take(3).All(x => x.Contains("••••:••••@")), "masked preview");
foreach (var port in new[] { "0", "", "-1", "65536", "1a", "1 " })
    Check(!new Endpoint("localhost", port).PortValid, port);
foreach (var host in new[] { "http://host", "256.0.0.1", "127.1", "a..b", "-host" })
    Check(!new Endpoint(host, "65535").HostValid, host);
var disabled = edited with { Enabled = false };
Check(disabled.Values().SequenceEqual(new[] { "未设置", "未设置", "未设置", "localhost" }), "restore");
Check((disabled with { Enabled = true }) == edited, "preserve configuration");
Console.WriteLine("ProxyEnv checks passed.");
