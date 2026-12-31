using System;
using System.Collections.Generic;
using System.Text.RegularExpressions;

namespace ProxyEnv;

internal enum EnvValueKind
{
    String,       // REG_SZ
    ExpandString, // REG_EXPAND_SZ (raw, unexpanded)
    Other         // non-string registry type: never read as string or overwritten safely
}

internal sealed record EnvValue(bool Exists, string Value, EnvValueKind Kind, string? OtherKind = null)
{
    public static EnvValue Missing => new(false, "", EnvValueKind.String);
    public static EnvValue Of(string value, EnvValueKind kind = EnvValueKind.String) =>
        new(true, value, kind, kind == EnvValueKind.Other ? "REG_UNKNOWN" : null);

    public string KindLabel => Kind == EnvValueKind.ExpandString ? "REG_EXPAND_SZ"
        : Kind == EnvValueKind.String ? "REG_SZ"
        : OtherKind ?? "REG_OTHER";

    public override string ToString() =>
        $"EnvValue(Exists={Exists}, Kind={KindLabel}, Length={Value.Length})";
}

internal static class SecretMask
{
    public static string Mask(string value)
    {
        if (value.Length == 0) return value;
        var masked = Regex.Replace(value, @"\A([a-zA-Z][a-zA-Z0-9+.-]*://)[^/?#@\s]*@", "$1••••@");
        if (masked == value)
            masked = Regex.Replace(masked, @"\A[^/@\s]*@", "••••@");
        masked = Regex.Replace(masked, @"(?i)([?&](?:password|passwd|pwd|token|secret)=)[^&#\s]*", "$1••••");
        return masked;
    }

    public static string DisplayCurrent(EnvValue value) => !value.Exists ? "未设置"
        : value.Value.Length == 0 ? "（空值）" : Mask(value.Value);

    public static string DescribeOriginal(EnvValue value) => !value.Exists ? "恢复原值（未设置 · 将删除）"
        : value.Value.Length == 0 ? $"恢复原值（空字符串 · {value.KindLabel}）"
        : $"恢复原值（{value.KindLabel} · 原值脱敏）";
}

internal interface IEnvironmentStore
{
    EnvValue Read(string name);
    void Write(string name, string value, EnvValueKind kind);
    void Delete(string name);
}

internal interface IEnvironmentBroadcaster
{
    void Broadcast();
}

internal interface IProtector
{
    string Protect(string plaintext);
    string Unprotect(string ciphertextBase64);
}

// Contract: if WriteAtomic throws, the previous destination file (or absence) is left intact.
internal interface IFileStore
{
    bool Exists(string path);
    string ReadAllText(string path);
    void WriteAtomic(string path, string content);
    void Delete(string path);
    void Move(string sourcePath, string destPath);
}
