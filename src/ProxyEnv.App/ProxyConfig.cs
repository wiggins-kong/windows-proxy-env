using System;
using System.Linq;
using System.Text.RegularExpressions;

namespace ProxyEnv;

internal sealed record Endpoint(string Host, string Port)
{
    public bool HostValid
    {
        get
        {
            if (Host.Length is 0 or > 253) return false;
            var parts = Host.Split('.');
            if (Host.All(c => char.IsAsciiDigit(c) || c == '.'))
                return parts.Length == 4 && parts.All(x => x.Length <= 3 && byte.TryParse(x, out _));
            return parts.All(x => Regex.IsMatch(x, @"\A[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?\z"));
        }
    }

    public bool PortValid => Port.Length is > 0 and <= 5 && Port.All(char.IsAsciiDigit)
        && ushort.TryParse(Port, out var number) && number > 0;

    public bool Valid => HostValid && PortValid;
}

internal sealed record ProxyConfig(bool Enabled, bool Http, Endpoint HttpAddress, bool Socks,
    string Scheme, bool Reuse, Endpoint SocksAddress, string Bypass, bool Auth,
    string Username = "", string Password = "", string Theme = "system")
{
    public static ProxyConfig Initial => new(true, true, new("127.0.0.1", "7890"), true,
        "socks5h", true, new("localhost", "7890"), "localhost,127.0.0.1", false);

    public bool UsesHttpAddress => Http || (Socks && Reuse);
    public bool BypassValid => string.IsNullOrWhiteSpace(Bypass) ||
        Bypass.Split(',').All(x => Regex.IsMatch(x.Trim(), @"\A[a-zA-Z0-9.*:_/-]+\z"));
    public bool Valid => Password.Length <= 512 && Username.Length <= 256 &&
        (!Enabled || ((Http || Socks) && (!UsesHttpAddress || HttpAddress.Valid)
        && (!Socks || Reuse || SocksAddress.Valid) && BypassValid && (!Auth || Username.Length > 0)));

    public string SchemeNormalized => Scheme == "socks5" ? "socks5" : "socks5h";

    public string UserInfo
    {
        get
        {
            if (!Auth || Username.Length == 0) return "";
            var user = Uri.EscapeDataString(Username);
            var pass = Password.Length > 0 ? ":" + Uri.EscapeDataString(Password) : "";
            return user + pass + "@";
        }
    }

    public string HttpUrl => $"http://{UserInfo}{HttpAddress.Host}:{HttpAddress.Port}";
    public string SocksUrl => $"{SchemeNormalized}://{UserInfo}{(Reuse ? HttpAddress : SocksAddress).Host}:{(Reuse ? HttpAddress : SocksAddress).Port}";

    // Never let record ToString() print credentials.
    public override string ToString() =>
        $"ProxyConfig(Enabled={Enabled}, Http={Http}, Socks={Socks}, Auth={Auth}, HasCredentials={Username.Length + Password.Length > 0}, Theme={Theme})";

    // Masked preview kept for compatibility; core plan preview uses exact restore semantics.
    public string[] Values()
    {
        const string unset = "未设置";
        if (!Enabled) return [unset, unset, unset, "localhost"];

        string Url(string scheme, Endpoint address) => !address.Valid ? "待修正" :
            $"{scheme}://{(Auth ? "••••:••••@" : "")}{address.Host}:{address.Port}";
        var http = Http ? Url("http", HttpAddress) : unset;
        var socks = Socks ? Url(Scheme, Reuse ? HttpAddress : SocksAddress) : unset;
        var bypass = string.IsNullOrWhiteSpace(Bypass) ? unset : BypassValid ? Bypass.Trim() : "待修正";
        return [http, http, socks, bypass];
    }
}
