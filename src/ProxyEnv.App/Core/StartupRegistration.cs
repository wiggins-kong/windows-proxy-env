using Microsoft.Win32;
using System;
using System.Collections.Generic;
using System.IO;

namespace ProxyEnv;

// Manages only the ProxyEnv2 value: HKCU\...\Run in production, or the sibling Run subkey of an isolated instance.
// Never touches legacy ProxyEnv, proxy environment values, or startup configuration; never launches anything.
internal sealed class StartupRegistration
{
    private const string ProductionRunSubKey = @"Software\Microsoft\Windows\CurrentVersion\Run";
    private const string ValueName = "ProxyEnv2";
    private const string StartupArgument = "--startup";

    private static readonly HashSet<string> HostFileNames = new(StringComparer.OrdinalIgnoreCase)
    {
        "dotnet.exe", "testhost.exe", "testhost.x86.exe", "vstest.console.exe",
        "powershell.exe", "pwsh.exe", "cmd.exe", "wscript.exe", "cscript.exe",
        "msbuild.exe", "python.exe", "pythonw.exe", "rundll32.exe"
    };

    private readonly string? runSubKey;
    private readonly string? command;
    private readonly string lockMessage = "";

    // Pass Environment.ProcessPath from the app. Construction performs zero registry I/O.
    // executablePath may be a synthetic .exe path only in valid isolated mode; production requires the current process exe.
    public StartupRegistration(AppRuntimeOptions options, string? executablePath)
    {
        ArgumentNullException.ThrowIfNull(options);

        if (!options.IsIsolated && options.ConfigurationError == null &&
            string.Equals(options.EnvSubKey, "Environment", StringComparison.Ordinal))
        {
            runSubKey = ProductionRunSubKey;
        }
        else if (options.IsIsolated)
        {
            runSubKey = ResolveIsolatedRunSubKey(options);
            if (runSubKey == null)
            {
                lockMessage = "隔离参数无效，开机自启写入已锁定。";
                return;
            }
        }
        else
        {
            lockMessage = "隔离参数无效，开机自启写入已锁定。";
            return;
        }

        string? normalizedExe = NormalizeExecutablePath(executablePath);
        if (normalizedExe == null ||
            (!options.IsIsolated && !IsCurrentProcessExecutable(normalizedExe)))
        {
            lockMessage = "开机自启程序路径无效，未修改开机自启。";
            return;
        }

        command = "\"" + normalizedExe + "\" " + StartupArgument;
    }

    // Read-only: never creates keys/values and never rewrites stale paths. Missing key/value (or invalid options) is false.
    // An existing string ProxyEnv2 value reads true even if it points to an old directory; SetEnabled(true) refreshes it.
    public bool ReadEnabled()
    {
        if (runSubKey == null) return false;
        try
        {
            using var key = Registry.CurrentUser.OpenSubKey(runSubKey, false);
            if (key == null) return false;
            object sentinel = new();
            object? value = key.GetValue(ValueName, sentinel, RegistryValueOptions.DoNotExpandEnvironmentNames);
            return !ReferenceEquals(value, sentinel) && value is string;
        }
        catch (Exception ex)
        {
            throw new InvalidOperationException("读取开机自启状态失败，请稍后重试。", ex);
        }
    }

    // Explicit opt-in/out. True always rewrites the current exe command (handles moved ZIP folders).
    // False deletes only the ProxyEnv2 value and never creates the Run key. Refused writes throw clean Chinese messages.
    public void SetEnabled(bool enabled)
    {
        if (lockMessage.Length != 0) throw new InvalidOperationException(lockMessage);
        // Windows Run/RunOnce registered command line limit is 260 UTF-16 code units; disable stays allowed to clean long entries.
        if (enabled && command!.Length > 260)
            throw new InvalidOperationException("开机自启命令超过 Windows 的 260 字符限制，未写入。请将程序移动到较短的路径后再开启。");
        string subKey = runSubKey!; // non-null whenever lockMessage is empty
        try
        {
            if (enabled)
            {
                using var key = Registry.CurrentUser.CreateSubKey(subKey, true)
                    ?? throw new IOException("Run subkey unavailable.");
                key.SetValue(ValueName, command!, RegistryValueKind.String);
            }
            else
            {
                using var key = Registry.CurrentUser.OpenSubKey(subKey, true);
                key?.DeleteValue(ValueName, false);
            }
        }
        catch (Exception ex)
        {
            throw new InvalidOperationException("保存开机自启设置失败，请稍后重试。", ex);
        }
    }

    private static string? ResolveIsolatedRunSubKey(AppRuntimeOptions options)
    {
        if (!options.IsIsolated || options.ConfigurationError != null) return null;
        string key = options.EnvSubKey;
        if (string.IsNullOrWhiteSpace(key) ||
            !key.StartsWith(AppRuntimeOptions.IsolatedKeyPrefix, StringComparison.OrdinalIgnoreCase) ||
            key.Contains('/') || key.Contains(':'))
            return null;
        foreach (char c in key)
            if (char.IsControl(c)) return null;

        string suffix = key[AppRuntimeOptions.IsolatedKeyPrefix.Length..];
        string[] segments = suffix.Split('\\');
        foreach (string s in segments)
            if (s.Length == 0 || s == "." || s == ".." || s.EndsWith('.') || s.EndsWith(' '))
                return null;

        // First segment under IsolatedTests is the instance root; keep Run beside, never inside, its Environment data key.
        string candidate = AppRuntimeOptions.IsolatedKeyPrefix + segments[0] + @"\Run";
        if (string.Equals(key, candidate, StringComparison.OrdinalIgnoreCase) ||
            key.StartsWith(candidate + @"\", StringComparison.OrdinalIgnoreCase) ||
            candidate.StartsWith(key + @"\", StringComparison.OrdinalIgnoreCase))
            return null;
        return candidate;
    }

    private static string? NormalizeExecutablePath(string? executablePath)
    {
        if (string.IsNullOrWhiteSpace(executablePath) || !string.Equals(executablePath, executablePath.Trim(), StringComparison.Ordinal))
            return null;
        if (!Path.IsPathFullyQualified(executablePath)) return null;

        string full;
        try { full = Path.GetFullPath(executablePath); }
        catch { return null; }

        if (full.StartsWith(@"\\?\", StringComparison.Ordinal) || full.StartsWith(@"\\.\", StringComparison.Ordinal) ||
            full.EndsWith('\\') || full.EndsWith('/'))
            return null;
        for (int i = 0; i < full.Length; i++)
        {
            char c = full[i];
            if (c == '"' || c == '*' || c == '?' || c == '<' || c == '>' || c == '|' || char.IsControl(c) ||
                (c == ':' && i >= 2)) return null;
        }

        string fileName = Path.GetFileName(full);
        if (fileName.Length <= 4 || !fileName.EndsWith(".exe", StringComparison.OrdinalIgnoreCase) || HostFileNames.Contains(fileName))
            return null;
        return full;
    }

    private static bool IsCurrentProcessExecutable(string normalizedExe)
    {
        string? processPath = Environment.ProcessPath;
        if (string.IsNullOrWhiteSpace(processPath)) return false;
        try { return string.Equals(normalizedExe, Path.GetFullPath(processPath), StringComparison.OrdinalIgnoreCase); }
        catch { return false; }
    }
}
