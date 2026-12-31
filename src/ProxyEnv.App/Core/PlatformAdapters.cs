using Microsoft.Win32;
using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text;

namespace ProxyEnv;

// Current-user DPAPI via crypt32, CRYPTPROTECT_UI_FORBIDDEN so it never prompts. No extra NuGet package.
internal sealed class DpapiProtector : IProtector
{
    private const int CryptProtectUiForbidden = 0x1;

    [StructLayout(LayoutKind.Sequential)]
    private struct DataBlob
    {
        public int cbData;
        public IntPtr pbData;
    }

    [DllImport("crypt32.dll", SetLastError = true)]
    private static extern bool CryptProtectData(ref DataBlob pDataIn, IntPtr szDataDescr, IntPtr pOptionalEntropy,
        IntPtr pvReserved, IntPtr pPromptStruct, int dwFlags, out DataBlob pDataOut);

    [DllImport("crypt32.dll", SetLastError = true)]
    private static extern bool CryptUnprotectData(ref DataBlob pDataIn, IntPtr ppszDataDescr, IntPtr pOptionalEntropy,
        IntPtr pvReserved, IntPtr pPromptStruct, int dwFlags, out DataBlob pDataOut);

    [DllImport("kernel32.dll")]
    private static extern IntPtr LocalFree(IntPtr hMem);

    public string Protect(string plaintext) => Convert.ToBase64String(Run(Encoding.UTF8.GetBytes(plaintext), true));

    public string Unprotect(string ciphertextBase64) =>
        Encoding.UTF8.GetString(Run(Convert.FromBase64String(ciphertextBase64), false));

    private static byte[] Run(byte[] input, bool protect)
    {
        IntPtr inPtr = IntPtr.Zero;
        IntPtr outPtr = IntPtr.Zero;
        int nativeSize = Math.Max(1, input.Length);
        try
        {
            inPtr = Marshal.AllocHGlobal(nativeSize);
            if (input.Length > 0) Marshal.Copy(input, 0, inPtr, input.Length);
            var inBlob = new DataBlob { cbData = input.Length, pbData = inPtr };
            bool ok = protect
                ? CryptProtectData(ref inBlob, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, CryptProtectUiForbidden, out var outBlob)
                : CryptUnprotectData(ref inBlob, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, CryptProtectUiForbidden, out outBlob);
            outPtr = outBlob.pbData;
            if (!ok) throw new CryptographicException($"DPAPI {(protect ? "加密" : "解密")}失败 (Win32 {Marshal.GetLastWin32Error()})");
            byte[] output = new byte[outBlob.cbData];
            if (outBlob.cbData > 0) Marshal.Copy(outPtr, output, 0, outBlob.cbData);
            return output;
        }
        finally
        {
            CryptographicOperations.ZeroMemory(input);
            if (outPtr != IntPtr.Zero) LocalFree(outPtr);
            if (inPtr != IntPtr.Zero)
            {
                Marshal.Copy(new byte[nativeSize], 0, inPtr, nativeSize);
                Marshal.FreeHGlobal(inPtr);
            }
        }
    }
}

// Reads/writes only the four named values under the configured HKCU subkey (default: HKCU\Environment).
internal sealed class RegistryEnvironmentStore : IEnvironmentStore
{
    private readonly string subKeyPath;

    public RegistryEnvironmentStore(string subKeyPath = "Environment")
    {
        if (string.IsNullOrWhiteSpace(subKeyPath) || Path.IsPathRooted(subKeyPath) ||
            subKeyPath.StartsWith("HKEY", StringComparison.OrdinalIgnoreCase) ||
            subKeyPath.StartsWith("HKCU", StringComparison.OrdinalIgnoreCase))
            throw new ArgumentException("注册表路径必须是 HKCU 下的相对子键路径。", nameof(subKeyPath));
        this.subKeyPath = subKeyPath;
    }

    public EnvValue Read(string name)
    {
        using var key = Registry.CurrentUser.OpenSubKey(subKeyPath, false);
        if (key == null) return EnvValue.Missing;
        string? actual = FindActualName(key, name);
        if (actual == null) return EnvValue.Missing;
        var rk = key.GetValueKind(actual);
        if (rk != RegistryValueKind.String && rk != RegistryValueKind.ExpandString)
            return new EnvValue(true, "", EnvValueKind.Other, KindLabelOf(rk));
        var kind = rk == RegistryValueKind.ExpandString ? EnvValueKind.ExpandString : EnvValueKind.String;
        object sentinel = new();
        var value = key.GetValue(actual, sentinel, RegistryValueOptions.DoNotExpandEnvironmentNames);
        if (ReferenceEquals(value, sentinel)) return EnvValue.Missing;
        return new EnvValue(true, value as string ?? "", kind);
    }

    public void Write(string name, string value, EnvValueKind kind)
    {
        if (kind == EnvValueKind.Other) throw new ArgumentException("不支持写入非字符串注册表类型。", nameof(kind));
        using var key = Registry.CurrentUser.CreateSubKey(subKeyPath, true)
            ?? throw new IOException("无法打开用户环境注册表项。");
        string target = FindActualName(key, name) ?? name;
        key.SetValue(target, value, kind == EnvValueKind.ExpandString ? RegistryValueKind.ExpandString : RegistryValueKind.String);
    }

    public void Delete(string name)
    {
        using var key = Registry.CurrentUser.OpenSubKey(subKeyPath, true);
        if (key == null) return;
        string? actual = FindActualName(key, name);
        if (actual != null) key.DeleteValue(actual, false);
    }

    private static string? FindActualName(RegistryKey key, string name) =>
        key.GetValueNames().FirstOrDefault(n => string.Equals(n, name, StringComparison.OrdinalIgnoreCase));

    private static string KindLabelOf(RegistryValueKind kind) => kind switch
    {
        RegistryValueKind.None => "REG_NONE",
        RegistryValueKind.DWord => "REG_DWORD",
        RegistryValueKind.QWord => "REG_QWORD",
        RegistryValueKind.Binary => "REG_BINARY",
        RegistryValueKind.MultiString => "REG_MULTI_SZ",
        _ => kind.ToString()
    };
}

internal sealed class WindowsEnvironmentBroadcaster : IEnvironmentBroadcaster
{
    private const uint WmSettingChange = 0x001A;
    private const uint SmtoAbortIfHung = 0x0002;
    private static readonly IntPtr HwndBroadcast = new(0xFFFF);

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern IntPtr SendMessageTimeoutW(IntPtr hWnd, uint msg, IntPtr wParam, string lParam,
        uint flags, uint timeout, out IntPtr result);

    public void Broadcast()
    {
        try { SendMessageTimeoutW(HwndBroadcast, WmSettingChange, IntPtr.Zero, "Environment", SmtoAbortIfHung, 5000, out _); }
        catch { /* Notification is best-effort; registry values are already written. */ }
    }
}

internal sealed class NullEnvironmentBroadcaster : IEnvironmentBroadcaster
{
    public void Broadcast() { }
}

internal sealed class PhysicalFileStore : IFileStore
{
    private static readonly Encoding Utf8NoBom = new UTF8Encoding(false);

    public bool Exists(string path) => File.Exists(path);

    public string ReadAllText(string path)
    {
        FileSafety.EnsureRegularUnlinkedFileOrMissing(path);
        return File.ReadAllText(path, Encoding.UTF8);
    }

    public void WriteAtomic(string path, string content)
    {
        string? dir = Path.GetDirectoryName(path);
        if (!string.IsNullOrEmpty(dir))
        {
            FileSafety.EnsureDirectoryNotReparse(dir);
            FileSafety.EnsureRegularUnlinkedFileOrMissing(path);
            Directory.CreateDirectory(dir);
            FileSafety.EnsureDirectoryNotReparse(dir);
        }
        string tmp = path + "." + Guid.NewGuid().ToString("N") + ".tmp";
        bool moved = false;
        try
        {
            using (var fs = new FileStream(tmp, FileMode.CreateNew, FileAccess.Write, FileShare.None))
            {
                using var sw = new StreamWriter(fs, Utf8NoBom);
                sw.Write(content);
                sw.Flush();
                fs.Flush(true);
            }
            File.Move(tmp, path, true);
            moved = true;
        }
        finally
        {
            if (!moved)
            {
                try { if (File.Exists(tmp)) File.Delete(tmp); } catch { }
            }
        }
    }

    public void Delete(string path)
    {
        FileSafety.EnsureRegularUnlinkedFileOrMissing(path);
        if (File.Exists(path)) File.Delete(path);
    }

    public void Move(string sourcePath, string destPath)
    {
        FileSafety.EnsureRegularUnlinkedFileOrMissing(sourcePath);
        FileSafety.EnsureRegularUnlinkedFileOrMissing(destPath);
        string? dir = Path.GetDirectoryName(destPath);
        if (!string.IsNullOrEmpty(dir))
        {
            FileSafety.EnsureDirectoryNotReparse(dir);
            Directory.CreateDirectory(dir);
        }
        File.Move(sourcePath, destPath, false);
    }
}

// Link / reparse / multi-hardlink defenses shared by path validation and physical file I/O.
internal static class FileSafety
{
    [StructLayout(LayoutKind.Sequential)]
    private struct ByHandleFileInformation
    {
        public uint FileAttributes;
        public System.Runtime.InteropServices.ComTypes.FILETIME CreationTime;
        public System.Runtime.InteropServices.ComTypes.FILETIME LastAccessTime;
        public System.Runtime.InteropServices.ComTypes.FILETIME LastWriteTime;
        public uint VolumeSerialNumber;
        public uint FileSizeHigh;
        public uint FileSizeLow;
        public uint NumberOfLinks;
        public uint FileIndexHigh;
        public uint FileIndexLow;
    }

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool GetFileInformationByHandle(IntPtr hFile, out ByHandleFileInformation lpFileInformation);

    // Simple SafeHandle wrapper; explicitly only used via its Handle pointer.
    private sealed class SafeFileHandleSafe : IDisposable
    {
        public IntPtr Handle;
        public SafeFileHandleSafe(IntPtr h) => Handle = h;
        public void Dispose() { if (Handle != IntPtr.Zero) { CloseHandle(Handle); Handle = IntPtr.Zero; } }
    }

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool CloseHandle(IntPtr hObject);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern IntPtr CreateFileW(string lpFileName, uint dwDesiredAccess, uint dwShareMode,
        IntPtr lpSecurityAttributes, uint dwCreationDisposition, uint dwFlagsAndAttributes, IntPtr hTemplateFile);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern int GetLongPathNameW(string lpszShortPath, StringBuilder lpszLongPath, int cchBuffer);

    private const uint GenericRead = 0x80000000;
    private const uint ShareReadWriteDelete = 0x7;
    private const uint OpenExisting = 3;
    private const uint FileFlagOpenReparsePoint = 0x00200000;
    private const uint FileAttributeReparsePoint = 0x00000400;

    public static void EnsureDirectoryNotReparse(string dir)
    {
        string full = Path.GetFullPath(dir);
        var info = new DirectoryInfo(full);
        if (info.Exists && ((info.Attributes & FileAttributes.ReparsePoint) != 0 || info.LinkTarget != null))
            throw new IOException("拒绝通过符号链接或 junction 目录写入: " + full);
        var parent = info.Parent;
        if (parent != null && parent.Exists && (parent.Attributes & FileAttributes.ReparsePoint) != 0)
            throw new IOException("上级目录为链接/junction，拒绝写入: " + full);
    }

    public static void EnsureRegularUnlinkedFileOrMissing(string path)
    {
        uint attrs;
        try { attrs = (uint)File.GetAttributes(path); }
        catch (FileNotFoundException) { return; }
        catch (DirectoryNotFoundException) { return; }
        if ((attrs & FileAttributeReparsePoint) != 0)
            throw new IOException("拒绝通过符号链接/reparse 文件读写配置。");
        if ((attrs & (uint)FileAttributes.Directory) != 0)
            throw new IOException("路径是目录而非文件。");

        IntPtr h = CreateFileW(path, GenericRead, ShareReadWriteDelete, IntPtr.Zero, OpenExisting, 0x80 /* FILE_ATTRIBUTE_NORMAL */, IntPtr.Zero);
        if (h == new IntPtr(-1)) throw new IOException("无法检查配置文件句柄 (Win32 " + Marshal.GetLastWin32Error() + ")");
        using var sh = new SafeFileHandleSafe(h);
        if (GetFileInformationByHandle(sh.Handle, out var info) && info.NumberOfLinks > 1)
            throw new IOException("配置文件存在多重硬链接，拒绝读写以防影响其他位置文件。");
    }

    // Checks every existing ancestor component from drive root to leaf for junction/symlink reparse points.
    public static bool HasReparsePointInChain(string fullPath)
    {
        string root = Path.GetPathRoot(fullPath) ?? "";
        string current = root;
        string rest = fullPath[root.Length..];
        foreach (string seg in rest.Split('\\', StringSplitOptions.RemoveEmptyEntries))
        {
            current = Path.Combine(current, seg);
            if (Directory.Exists(current) || File.Exists(current))
            {
                uint attrs = (uint)File.GetAttributes(current);
                if ((attrs & FileAttributeReparsePoint) != 0) return true;
            }
        }
        return false;
    }

    public static string? ExpandLongPath(string fullPath)
    {
        if (!Directory.Exists(fullPath)) return fullPath;
        var sb = new StringBuilder(1024);
        int n = GetLongPathNameW(fullPath, sb, sb.Capacity);
        if (n <= 0 || n >= sb.Capacity) return null;
        return Path.GetFullPath(sb.ToString());
    }

    public static bool HasLinkedOrSpecialEntries(string fullDir)
    {
        if (!Directory.Exists(fullDir)) return false;
        foreach (string entry in Directory.GetFileSystemEntries(fullDir))
        {
            try
            {
                uint attrs = (uint)File.GetAttributes(entry);
                if ((attrs & FileAttributeReparsePoint) != 0) return true;
                if ((attrs & (uint)FileAttributes.Directory) == 0)
                {
                    EnsureRegularUnlinkedFileOrMissing(entry); // throws on hardlinked files
                }
            }
            catch { return true; }
        }
        return false;
    }
}

internal sealed record AppRuntimeOptions(
    string DataDir,
    string EnvSubKey,
    bool IsIsolated,
    string? ConfigurationError = null)
{
    public const string DataDirEnvVar = "PROXYENV2_DATA_DIR";
    public const string EnvKeyEnvVar = "PROXYENV2_ENV_KEY";
    public const string IsolatedKeyPrefix = @"Software\ProxyEnv2.IsolatedTests\";
    public const string IsolatedRootFolderName = "ProxyEnv2.IsolatedTests";

    // Independent new-version location; never reads or migrates legacy %APPDATA%\ProxyEnv.
    public static string DefaultDataDir =>
        Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "ProxyEnv2");

    public static AppRuntimeOptions FromEnvironment() =>
        Resolve(Environment.GetEnvironmentVariable(DataDirEnvVar), Environment.GetEnvironmentVariable(EnvKeyEnvVar));

    // Fail closed: only both-unset is production. Isolated runs require a paired key inside our dedicated
    // namespace and a dedicated non-production, non-legacy absolute directory. Invalid configs never carry
    // real "Environment" or the production data directory and lock all writes in UI/engine stores.
    public static AppRuntimeOptions Resolve(string? dirEnv, string? keyEnv,
        string? localAppData = null, string? roamingAppData = null, string? userProfile = null, string? tempPath = null)
    {
        localAppData ??= Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData);
        roamingAppData ??= Environment.GetFolderPath(Environment.SpecialFolder.ApplicationData);
        userProfile ??= Environment.GetFolderPath(Environment.SpecialFolder.UserProfile);
        tempPath ??= Path.GetTempPath();
        string prodDir = Path.GetFullPath(Path.Combine(localAppData, "ProxyEnv2"));

        AppRuntimeOptions Invalid(string reason) => new(
            Path.Combine(localAppData, "ProxyEnv2-InvalidIsolationConfig-DoNotUse"),
            IsolatedKeyPrefix + @"InvalidConfig\Environment",
            true, reason);

        bool hasDir = !string.IsNullOrWhiteSpace(dirEnv);
        bool hasKey = !string.IsNullOrWhiteSpace(keyEnv);
        if (!hasDir && !hasKey) return new AppRuntimeOptions(prodDir, "Environment", false);

        if (hasDir != hasKey)
            return Invalid("隔离验证参数必须成对设置：PROXYENV2_DATA_DIR 与 PROXYENV2_ENV_KEY 必须同时设置或同时不设置。已锁定一切写入，未访问真实环境变量或文件。");

        string key = keyEnv!.Trim();
        string suffix = key.StartsWith(IsolatedKeyPrefix, StringComparison.OrdinalIgnoreCase)
            ? key[IsolatedKeyPrefix.Length..] : "";
        if (suffix.Length == 0 || string.Equals(key, "Environment", StringComparison.OrdinalIgnoreCase) ||
            key.Contains('/') || key.Contains(':') ||
            suffix.Split('\\').Any(s => s.Length == 0 || s == "." || s == ".."))
            return Invalid("隔离验证注册表键必须位于专用命名空间 " + IsolatedKeyPrefix + " 下的具体子键，不能指向真实 Environment 或其他键。已锁定写入。");

        string rawDir = dirEnv!.Trim();
        if (!Path.IsPathRooted(rawDir) || rawDir.Contains('/') || rawDir.Contains('~'))
            return Invalid("隔离验证数据目录必须是无短名(~)的规范绝对路径。已锁定写入。");

        // Reject ., .., empty, trailing dot/space and ADS ':' segments before normalization can mask them.
        var rawSegments = rawDir.TrimEnd('\\').Split('\\');
        for (int i = 0; i < rawSegments.Length; i++)
        {
            string s = rawSegments[i];
            if (i == 0) continue; // drive designator "C:"
            if (s.Length == 0 || s == "." || s == ".." || s.EndsWith('.') || s.EndsWith(' ') || s.Contains(':'))
                return Invalid("隔离验证数据目录含有 ..、点/空格结尾、空段或流名等不安全路径段。已锁定写入。");
        }

        string fullDir;
        string isoRoot = Path.GetFullPath(Path.Combine(tempPath, IsolatedRootFolderName));
        static string Norm(string p) => Path.GetFullPath(p).TrimEnd(Path.DirectorySeparatorChar, Path.AltDirectorySeparatorChar);
        try
        {
            fullDir = Norm(Path.GetFullPath(rawDir));
            string? expanded = FileSafety.ExpandLongPath(fullDir); // expands any existing 8.3 components
            if (expanded != null) fullDir = Norm(expanded);
        }
        catch
        {
            return Invalid("隔离验证数据目录路径无效。已锁定写入。");
        }

        // Must be a single child directly under <TEMP>\ProxyEnv2.IsolatedTests.
        string? parentDir = Path.GetDirectoryName(fullDir);
        if (parentDir == null || !string.Equals(Norm(parentDir), Norm(isoRoot), StringComparison.OrdinalIgnoreCase))
            return Invalid("隔离验证数据目录必须是专用隔离根 " + isoRoot + " 下的单级子目录（不能使用其他任意目录）。已锁定写入。");

        string root = Norm(Path.GetPathRoot(fullDir)!);
        string[] forbidden =
        [
            Norm(prodDir),
            Norm(Path.Combine(roamingAppData, "ProxyEnv")),
            Norm(Path.Combine(roamingAppData, "com.proxyenv.portable")),
            Norm(Path.Combine(localAppData, "com.proxyenv.portable")),
            Norm(localAppData),
            Norm(roamingAppData),
            Norm(userProfile),
            Norm(tempPath),
            Norm(isoRoot),
            root
        ];
        if (forbidden.Contains(fullDir, StringComparer.OrdinalIgnoreCase))
            return Invalid("隔离验证数据目录与受保护目录重叠。已锁定写入。");

        // Every existing ancestor (including isoRoot itself and leaf) must be a real directory, no junctions/symlinks.
        if (FileSafety.HasReparsePointInChain(fullDir))
            return Invalid("隔离验证路径链中存在符号链接或 junction（含中间父级或隔离根本身），无法证明目录独立。已锁定写入。");

        // Existing test directory must not contain symlink/reparse entries or hardlinked config/state files.
        if (FileSafety.HasLinkedOrSpecialEntries(fullDir))
            return Invalid("隔离验证数据目录内已存在链接/reparse 项或硬链接文件，拒绝读写以防影响外部文件。已锁定写入。");

        return new AppRuntimeOptions(fullDir, key, true, null);
    }
}

// Used when isolation options are invalid: reads return nothing from disk/registry, every mutation throws.
internal sealed class LockedEnvironmentStore : IEnvironmentStore
{
    public EnvValue Read(string name) => EnvValue.Missing;
    public void Write(string name, string value, EnvValueKind kind) => throw new IOException("隔离参数无效，环境写入已锁定。");
    public void Delete(string name) => throw new IOException("隔离参数无效，环境删除已锁定。");
}

internal sealed class LockedFileStore : IFileStore
{
    public bool Exists(string path) => false;
    public string ReadAllText(string path) => throw new IOException("隔离参数无效，文件读取已锁定。");
    public void WriteAtomic(string path, string content) => throw new IOException("隔离参数无效，文件写入已锁定。");
    public void Delete(string path) => throw new IOException("隔离参数无效，文件删除已锁定。");
    public void Move(string sourcePath, string destPath) => throw new IOException("隔离参数无效，文件移动已锁定。");
}
