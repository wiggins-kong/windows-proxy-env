# Isolated desktop tray/autostart verification for ProxyEnv 2.0 WinUI.
# Uses real desktop tray registration (Shell_NotifyIconGetRect + UIA NotifyItemIcon), real #32768 popup menus
# (UIA MenuItem Invoke), and real window visibility/HWND behavior. Never touches real HKCU\Environment or real Run.
# Requires an interactive desktop session and pwsh (PowerShell 7+). Only sets PROXYENV2_VERIFY_TRAY=1 on its own
# paired-isolation processes; legacy isolated runs (no opt-in) are also verified to keep multi-window and normal close.
[CmdletBinding()]
param(
    [string]$ExePath = (Join-Path (Split-Path $PSScriptRoot -Parent) "dist\winui2\ProxyEnv.App.exe"),
    [string]$OutputDir = (Join-Path (Split-Path $PSScriptRoot -Parent) "dist\winui2-proof"),
    [string]$AutoStartToggleId = "AutoStart",
    [int]$StartupTimeoutSec = 45
)

$ErrorActionPreference = "Stop"
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8

if ($PSVersionTable.PSVersion.Major -lt 7) { throw "请使用 pwsh (PowerShell 7+) 运行本脚本（与 Verify-UiIsolated.ps1 一致）。" }
if (-not [Environment]::UserInteractive -or [System.Diagnostics.Process]::GetCurrentProcess().SessionId -eq 0) {
    throw "需要交互式 Windows 桌面会话（非 Session 0）才能验证真实托盘与窗口行为。"
}

Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
Add-Type -AssemblyName System.Drawing

if (-not ('Win32TrayVerify' -as [type])) {
    Add-Type -TypeDefinition @"
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

public static class Win32TrayVerify
{
    private delegate bool EnumProc(IntPtr hWnd, IntPtr lParam);

    [DllImport("user32.dll")] private static extern bool EnumWindows(EnumProc cb, IntPtr lParam);
    [DllImport("user32.dll")] private static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint processId);
    [DllImport("user32.dll")] private static extern IntPtr GetWindow(IntPtr hWnd, uint uCmd);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern IntPtr GetWindowLongPtr(IntPtr hWnd, int nIndex);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern int GetClassNameW(IntPtr hWnd, StringBuilder lpClassName, int nMaxCount);
    [DllImport("user32.dll")] public static extern bool IsWindow(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT lpRect);
    [DllImport("user32.dll")] public static extern bool PostMessageW(IntPtr hWnd, uint Msg, IntPtr wParam, IntPtr lParam);
    [DllImport("user32.dll")] public static extern IntPtr SendMessageW(IntPtr hWnd, uint Msg, IntPtr wParam, IntPtr lParam);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern uint RegisterWindowMessageW(string lpString);
    [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr hwnd, IntPtr hdcBlt, uint nFlags);
    [DllImport("user32.dll")] public static extern void keybd_event(byte bVk, byte bScan, uint dwFlags, IntPtr dwExtraInfo);

    [DllImport("user32.dll")] public static extern int GetMenuItemCount(IntPtr hMenu);
    [DllImport("user32.dll")] public static extern uint GetMenuItemID(IntPtr hMenu, int nPos);
    [DllImport("user32.dll")] public static extern uint GetMenuState(IntPtr hMenu, uint uId, uint uFlags);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetMenuStringW(IntPtr hMenu, uint uIDItem, StringBuilder lpString, int cchMax, uint uFlag);

    [StructLayout(LayoutKind.Sequential)]
    public struct RECT { public int Left; public int Top; public int Right; public int Bottom; }

    [StructLayout(LayoutKind.Sequential)]
    private struct NOTIFYICONIDENTIFIER { public uint cbSize; public IntPtr hWnd; public uint uID; public Guid guidItem; }
    [DllImport("shell32.dll")]
    private static extern int Shell_NotifyIconGetRect(ref NOTIFYICONIDENTIFIER identifier, out RECT iconLocation);

    [StructLayout(LayoutKind.Sequential)]
    private struct FILETIME { public uint dwLowDateTime; public uint dwHighDateTime; }
    [DllImport("advapi32.dll", CharSet = CharSet.Unicode)]
    private static extern int RegQueryInfoKeyW(IntPtr hKey, IntPtr lpClass, IntPtr lpcClass, IntPtr lpReserved,
        IntPtr lpcSubKeys, IntPtr lpcMaxSubKeyLen, IntPtr lpcMaxClassLen, IntPtr lpcValues, IntPtr lpcMaxValueNameLen,
        IntPtr lpcMaxValueLen, IntPtr lpcbSecurityDescriptor, out FILETIME lpftLastWriteTime);

    public const uint MN_GETHMENU = 0x01E1;
    public const uint MF_BYPOSITION = 0x0400;
    public const uint WM_COMMAND = 0x0111;

    public static string GetClassNameOf(IntPtr hWnd) {
        var sb = new StringBuilder(256);
        int n = GetClassNameW(hWnd, sb, sb.Capacity);
        return n > 0 ? sb.ToString(0, n) : "";
    }

    // Top-level unowned, non-child windows of one exact PID (works for hidden main windows too).
    public static IntPtr[] GetTopLevelWindowsForPid(uint pid) {
        var list = new List<IntPtr>();
        EnumProc cb = (h, l) => {
            uint p; GetWindowThreadProcessId(h, out p);
            if (p == pid && GetWindow(h, 4) == IntPtr.Zero && (GetWindowLongPtr(h, -16).ToInt64() & 0x40000000L) == 0)
                list.Add(h);
            return true;
        };
        EnumWindows(cb, IntPtr.Zero);
        GC.KeepAlive(cb);
        return list.ToArray();
    }

    // Visible classic popup menu (#32768) belonging to one exact PID. Never filters on owner.
    public static IntPtr FindPopupMenuForPid(uint pid) {
        IntPtr found = IntPtr.Zero;
        EnumProc cb = (h, l) => {
            uint p; GetWindowThreadProcessId(h, out p);
            if (p == pid && IsWindowVisible(h) && GetClassNameOf(h) == "#32768") { found = h; return false; }
            return true;
        };
        EnumWindows(cb, IntPtr.Zero);
        GC.KeepAlive(cb);
        return found;
    }

    // TrayIcon identity: HWND + uID=1 + guidItem=Guid.Empty (no NIF_GUID).
    public static int GetTrayIconRect(IntPtr hwnd, out RECT rect) {
        var id = new NOTIFYICONIDENTIFIER {
            cbSize = (uint)Marshal.SizeOf<NOTIFYICONIDENTIFIER>(),
            hWnd = hwnd,
            uID = 1,
            guidItem = Guid.Empty
        };
        return Shell_NotifyIconGetRect(ref id, out rect);
    }

    public static long GetKeyLastWriteTimeFileTime(IntPtr hKey) {
        FILETIME ft;
        int rc = RegQueryInfoKeyW(hKey, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero,
            IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, out ft);
        if (rc != 0) return 0;
        return ((long)ft.dwHighDateTime << 32) | ft.dwLowDateTime;
    }
}
"@
}

# --- Locked contract constants (TrayIcon.cs, StartupRegistration.cs, UI integration contract) ---
$script:TrayCallbackName = "ProxyEnv.TrayIcon.Callback"
$script:TrayCallbackMsg = [Win32TrayVerify]::RegisterWindowMessageW($script:TrayCallbackName)
$script:CmdOpen = 1001
$script:CmdToggle = 1002
$script:CmdExit = 1003
$script:MenuTextOpen = "打开设置"
$script:MenuTextExit = "退出"
$script:WmLButtonUp = [IntPtr]0x0202
$script:WmRButtonUp = [IntPtr]0x0205
$script:WmContextMenu = [IntPtr]0x007B
$script:MainWindowClass = "WinUIDesktopWin32WindowClass"

if ($script:TrayCallbackMsg -eq 0) { throw "RegisterWindowMessage 失败。" }

$resolvedExe = (Resolve-Path -LiteralPath $ExePath).ProviderPath
if ($resolvedExe.Length + 12 -gt 260) { throw 'ExePath 过长，"<exe>" --startup 超过 StartupRegistration 的 260 字符上限。' }

# Refuse to run alongside a real/prod ProxyEnv instance: never kill pre-existing processes, never confuse their tray icons.
$existingProd = @(Get-Process -Name "ProxyEnv", "ProxyEnv.App" -ErrorAction SilentlyContinue)
if ($existingProd.Count -gt 0) {
    throw ("检测到正在运行的 ProxyEnv 进程（PID: " + (($existingProd | ForEach-Object { $_.Id }) -join ", ") + "）。为保护真实会话与托盘定位准确性，本脚本拒绝启动，也绝不会关闭它们。")
}

# --- Registry / file fingerprints (real values only hashed in summary, never dumped) ---
function Get-StringSha256([string]$text) {
    $bytes = [System.Text.Encoding]::UTF8.GetBytes($text)
    return [Convert]::ToHexString([System.Security.Cryptography.SHA256]::HashData($bytes))
}

function Get-FileSha256([string]$path) {
    if (-not (Test-Path -LiteralPath $path)) { return $null }
    return [Convert]::ToHexString([System.Security.Cryptography.SHA256]::HashData([System.IO.File]::ReadAllBytes($path)))
}

function Get-RegistryValueHashes([string]$subKeyPath) {
    $k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($subKeyPath, $false)
    if ($null -eq $k) { return @("<MISSING>") }
    try {
        $out = foreach ($n in @($k.GetValueNames() | Sort-Object)) {
            $kind = [int]$k.GetValueKind($n)
            $raw = $k.GetValue($n, "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
            "$n=" + (Get-StringSha256 "$kind|$n|$raw")
        }
        return @($out)
    } finally { $k.Dispose() }
}

# Canonical full key content including value kind (REG_SZ vs REG_DWORD etc.), in-memory exact comparison.
function Get-KeyCanonicalString([string]$subKeyPath) {
    $k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($subKeyPath, $false)
    if ($null -eq $k) { return "<MISSING>" }
    try {
        $lines = foreach ($n in $k.GetValueNames()) {
            $kind = [int]$k.GetValueKind($n)
            $raw = $k.GetValue($n, $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
            $rawStr = if ($null -eq $raw) { "" } else { [string]$raw }
            $b64 = [Convert]::ToBase64String([System.Text.Encoding]::UTF8.GetBytes($rawStr))
            "$n|$kind|$b64"
        }
        return (@($lines | Sort-Object) -join "`n")
    } finally { $k.Dispose() }
}

function Get-RegistryKeyWriteTimeTicks([string]$subKeyPath) {
    $k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($subKeyPath, $false)
    if ($null -eq $k) { return [long]0 }
    try { return [Win32TrayVerify]::GetKeyLastWriteTimeFileTime($k.Handle.DangerousGetHandle()) }
    finally { $k.Dispose() }
}

function Read-ValueInfo([string]$subKeyPath, [string]$valueName) {
    $k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($subKeyPath, $false)
    if ($null -eq $k) { return @{ Exists = $false; Kind = 0; Value = $null } }
    try {
        $sentinel = New-Object object
        $v = $k.GetValue($valueName, $sentinel, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        if ([object]::ReferenceEquals($v, $sentinel)) { return @{ Exists = $false; Kind = 0; Value = $null } }
        return @{ Exists = $true; Kind = [int]$k.GetValueKind($valueName); Value = $v }
    } finally { $k.Dispose() }
}

function Test-RegistrySubKeyExists([string]$subKeyPath) {
    $k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($subKeyPath, $false)
    if ($null -eq $k) { return $false }
    $k.Dispose()
    return $true
}

function Get-ProdDirSnapshot {
    $dir = Join-Path ([Environment]::GetFolderPath([Environment+SpecialFolder]::LocalApplicationData)) "ProxyEnv2"
    $files = @()
    if (Test-Path -LiteralPath $dir) {
        $files = @(Get-ChildItem -LiteralPath $dir -Force -ErrorAction SilentlyContinue | Sort-Object Name | ForEach-Object { $_.Name })
    }
    return @{
        Exists = (Test-Path -LiteralPath $dir)
        FileNames = ($files -join "|")
        ConfigHash = (Get-FileSha256 (Join-Path $dir "config.json"))
        StateHash = (Get-FileSha256 (Join-Path $dir "state.json"))
    }
}

# --- UIA helpers (style aligned with Verify-UiIsolated.ps1 / Verify-UiConnectionTest.ps1) ---
function Find-OptionalById($root, [string]$id) {
    if ($null -eq $root) { return $null }
    try {
        $cond = [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::AutomationIdProperty, $id)
        return $root.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $cond)
    } catch { return $null }
}

function Find-ById($root, [string]$id) {
    $el = Find-OptionalById $root $id
    if ($null -eq $el) { throw "UIAutomation element not found: AutomationId=$id" }
    return $el
}

function Get-RootFromHwnd([IntPtr]$hwnd) {
    if ($hwnd -eq [IntPtr]::Zero -or -not [Win32TrayVerify]::IsWindow($hwnd)) { throw "Invalid main window HWND $hwnd" }
    return [System.Windows.Automation.AutomationElement]::FromHandle($hwnd)
}

function Set-TextValue($el, [string]$value) {
    $el.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern).SetValue($value)
}
function Get-TextValue($el) {
    return [string]$el.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern).Current.Value
}
function Get-ToggleOn($el) {
    return ($el.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern).Current.ToggleState -eq [System.Windows.Automation.ToggleState]::On)
}
function Set-Toggle($el, [bool]$on) {
    if (-not [bool]$el.Current.IsEnabled) { throw "Toggle element (AutomationId=$($el.Current.AutomationId)) is disabled." }
    $tp = $el.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern)
    $curOn = ($tp.Current.ToggleState -eq [System.Windows.Automation.ToggleState]::On)
    if ($curOn -ne $on) { $tp.Toggle() }
    [void](Wait-Until { (Get-ToggleOn $el) -eq $on } 3000 100)
}
function Invoke-Button($el) {
    if (-not [bool]$el.Current.IsEnabled) { throw "Button (AutomationId=$($el.Current.AutomationId), Name=$($el.Current.Name)) is disabled." }
    $el.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
}

function Invoke-ButtonByIdWhenEnabled($root, [string]$id, [int]$timeoutMs = 10000) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    $lastMsg = ""
    while ([DateTime]::UtcNow -lt $deadline) {
        try {
            $el = Find-ById $root $id
            if ([bool]$el.Current.IsEnabled) { Invoke-Button $el; return }
            $lastMsg = "IsEnabled=false"
        } catch { $lastMsg = $_.Exception.Message }
        Start-Sleep -Milliseconds 150
    }
    throw "Button AutomationId=$id did not become invokable within ${timeoutMs}ms (last=$lastMsg)"
}

function Get-TextBlockName($root, [string]$id) {
    $el = Find-OptionalById $root $id
    if ($null -eq $el) { return "" }
    try { return [string]$el.Current.Name } catch { return "" }
}

function Get-OptionalErrorText($root, [string]$id) {
    $el = Find-OptionalById $root $id
    if ($null -eq $el) { return "" }
    try {
        if ([bool]$el.Current.IsOffscreen) { return "" }
        return [string]$el.Current.Name
    } catch { return "" }
}

function Find-ButtonInProcess([uint32]$processId, [string]$name, [int]$timeoutMs = 6000, [switch]$OnlyOnscreen) {
    $pidCond = [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ProcessIdProperty, [int]$processId)
    $btnCond = [System.Windows.Automation.AndCondition]::new(
        [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ControlTypeProperty, [System.Windows.Automation.ControlType]::Button),
        [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::NameProperty, $name)
    )
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        foreach ($w in [System.Windows.Automation.AutomationElement]::RootElement.FindAll([System.Windows.Automation.TreeScope]::Children, $pidCond)) {
            $el = $w.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $btnCond)
            if ($null -ne $el) {
                if ($OnlyOnscreen -and [bool]$el.Current.IsOffscreen) { continue }
                return $el
            }
        }
        Start-Sleep -Milliseconds 150
    }
    return $null
}

function Close-PreferencesIfOpen([uint32]$processId, [int]$timeoutMs = 6000) {
    $btn = Find-ButtonInProcess $processId "完成" 1000 -OnlyOnscreen
    if ($null -ne $btn -and [bool]$btn.Current.IsEnabled) {
        Invoke-Button $btn
    }
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        $again = Find-ButtonInProcess $processId "完成" 300 -OnlyOnscreen
        if ($null -eq $again) { return $true }
        Start-Sleep -Milliseconds 150
    }
    return $false
}

function Send-EscapeKey {
    # Keyboard-only Escape (closes popup menu / overflow flyout without moving mouse).
    [Win32TrayVerify]::keybd_event(0x1B, 0, 0, [IntPtr]::Zero)
    Start-Sleep -Milliseconds 40
    [Win32TrayVerify]::keybd_event(0x1B, 0, 2, [IntPtr]::Zero)
}

function Wait-Until([scriptblock]$Condition, [int]$TimeoutMs = 10000, [int]$IntervalMs = 150, [scriptblock]$Abort = $null) {
    $script:lastWaitError = $null
    $deadline = [DateTime]::UtcNow.AddMilliseconds($TimeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        if ($null -ne $Abort) { try { if (& $Abort) { return $false } } catch { $script:lastWaitError = $_.Exception.Message } }
        try { if (& $Condition) { return $true } } catch { $script:lastWaitError = $_.Exception.Message }
        Start-Sleep -Milliseconds $IntervalMs
    }
    try { if (& $Condition) { return $true } } catch { $script:lastWaitError = $_.Exception.Message }
    return $false
}

# --- Tray icon & main HWND helpers ---
function Test-TrayRegisteredOnHwnd([IntPtr]$hwnd) {
    if ($hwnd -eq [IntPtr]::Zero -or -not [Win32TrayVerify]::IsWindow($hwnd)) { return $false }
    $r = New-Object Win32TrayVerify+RECT
    return ([Win32TrayVerify]::GetTrayIconRect($hwnd, [ref]$r) -eq 0)
}

# Read tooltip UIA info for OUR icon only: first require Shell_NotifyIconGetRect(hwnd, uID=1) == S_OK, then match a
# NotifyItemIcon by proximity to that exact icon rect (never invokes/closes any existing icon; never scans after exit).
function Get-TrayUiaInfo([IntPtr]$hwnd, [bool]$allowOverflow = $true) {
    $empty = @{ Found = $false; Name = ""; Offscreen = $true; Rect = "" }
    if ($hwnd -eq [IntPtr]::Zero -or -not [Win32TrayVerify]::IsWindow($hwnd)) { return $empty }
    $tr = New-Object Win32TrayVerify+RECT
    if ([Win32TrayVerify]::GetTrayIconRect($hwnd, [ref]$tr) -ne 0) { return $empty }

    $trayCond = [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ClassNameProperty, "Shell_TrayWnd")
    $trayEl = [System.Windows.Automation.AutomationElement]::RootElement.FindFirst([System.Windows.Automation.TreeScope]::Children, $trayCond)
    $idCond = [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::AutomationIdProperty, "NotifyItemIcon")

    $findIn = {
        param($container)
        if ($null -eq $container) { return $null }
        $foundIcons = New-Object System.Collections.Generic.List[object]
        $items = $container.FindAll([System.Windows.Automation.TreeScope]::Descendants, $idCond)
        foreach ($it in $items) {
            try {
                $nm = [string]$it.Current.Name
                if ($nm -like "*ProxyEnv*") {
                    $r = $it.Current.BoundingRectangle
                    $cx = $r.X + ($r.Width / 2.0); $cy = $r.Y + ($r.Height / 2.0)
                    $tcx = ($tr.Left + $tr.Right) / 2.0; $tcy = ($tr.Top + $tr.Bottom) / 2.0
                    $near = ([Math]::Abs($cx - $tcx) -le 32 -and [Math]::Abs($cy - $tcy) -le 32)
                    $foundIcons.Add([pscustomobject]@{ Near = $near; Info = @{ Found = $true; Name = $nm; Offscreen = [bool]$it.Current.IsOffscreen; Rect = "$($r.X),$($r.Y),$($r.Width),$($r.Height)" } })
                }
            } catch { }
        }
        if ($foundIcons.Count -eq 0) { return $null }
        $nearOnes = @($foundIcons | Where-Object { $_.Near })
        if ($nearOnes.Count -gt 0) { return $nearOnes[0].Info }
        # In overflow flyout Shell_NotifyIconGetRect coords can differ from flyout item coords; use sole match if unique.
        if ($foundIcons.Count -eq 1) { return $foundIcons[0].Info }
        return $null
    }

    $info = & $findIn $trayEl
    if ($null -ne $info) { return $info }
    if (-not $allowOverflow -or $null -eq $trayEl) { return $empty }

    # Read from overflow flyout only (never invoke or close any tray icon); close flyout via Escape only if we opened it.
    $overflowOpened = $false
    $foundResult = $null
    try {
        foreach ($w in [System.Windows.Automation.AutomationElement]::RootElement.FindAll([System.Windows.Automation.TreeScope]::Children, [System.Windows.Automation.Condition]::TrueCondition)) {
            if ([string]$w.Current.ClassName -eq "NotifyIconOverflowWindow") {
                $foundResult = & $findIn $w
                if ($null -ne $foundResult) { return $foundResult }
            }
        }
        $chevCond = [System.Windows.Automation.AndCondition]::new(
            [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::AutomationIdProperty, "SystemTrayIcon"),
            [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ClassNameProperty, "SystemTray.NormalButton")
        )
        $chevs = @($trayEl.FindAll([System.Windows.Automation.TreeScope]::Descendants, $chevCond))
        $chev = $chevs | Sort-Object { $_.Current.BoundingRectangle.X } | Select-Object -First 1
        if ($null -ne $chev) {
            Invoke-Button $chev
            $overflowOpened = $true
            Start-Sleep -Milliseconds 700
            $afterTop = [System.Windows.Automation.AutomationElement]::RootElement.FindAll([System.Windows.Automation.TreeScope]::Children, [System.Windows.Automation.Condition]::TrueCondition)
            foreach ($w in $afterTop) {
                try {
                    $cls = [string]$w.Current.ClassName
                    if ($cls -eq "TopLevelWindowForOverflowXamlIsland" -or $cls -eq "NotifyIconOverflowWindow") {
                        $foundResult = & $findIn $w
                        if ($null -ne $foundResult -and -not $foundResult.Offscreen) { return $foundResult }
                    }
                } catch { }
            }
        }
    } finally {
        if ($overflowOpened) { Send-EscapeKey; Start-Sleep -Milliseconds 250 }
    }
    if ($null -ne $foundResult) { return $foundResult }
    return $empty
}

function Find-MainHwndForPid([uint32]$processId, [bool]$wantVisible, [bool]$matchTrayHwnd = $false) {
    $handles = [Win32TrayVerify]::GetTopLevelWindowsForPid($processId)
    $candidates = New-Object System.Collections.Generic.List[IntPtr]
    foreach ($h in $handles) {
        $cls = [Win32TrayVerify]::GetClassNameOf($h)
        if ($cls -eq "IME" -or $cls -eq "MSCTFIME UI" -or $cls -like "*Popup*" -or $cls -eq "OleMainThreadWndClass") { continue }
        $vis = [Win32TrayVerify]::IsWindowVisible($h)
        if ($wantVisible -and -not $vis) { continue }
        if ($cls -eq $script:MainWindowClass) { $candidates.Add($h) }
    }
    if ($candidates.Count -eq 0 -and -not $wantVisible) {
        # Fallback for hidden main HWND: any non-IME top-level window with a plausible desktop window rect.
        foreach ($h in $handles) {
            $cls = [Win32TrayVerify]::GetClassNameOf($h)
            if ($cls -eq "IME" -or $cls -eq "MSCTFIME UI" -or $cls -like "*Popup*" -or $cls -eq "#32768" -or $cls -eq "OleMainThreadWndClass") { continue }
            $r = New-Object Win32TrayVerify+RECT
            if ([Win32TrayVerify]::GetWindowRect($h, [ref]$r) -and ($r.Right - $r.Left) -ge 300) { $candidates.Add($h) }
        }
    }
    if ($matchTrayHwnd) {
        foreach ($h in $candidates) { if (Test-TrayRegisteredOnHwnd $h) { return $h } }
        return [IntPtr]::Zero
    }
    if ($candidates.Count -gt 0) { return $candidates[0] }
    return [IntPtr]::Zero
}

# --- Real tray menu helpers ---
# Opens real native #32768 popup menu via TrayIcon callback message; inspects exact HMENU items (ID, caption, MF_GRAYED)
# plus best-effort UIA MenuItem labels as observation; closes menu with targeted ESC and dispatches the verified item ID
# via WM_COMMAND to the owner HWND (TrayIcon subclass ExecuteCommand, same canToggle gate). Zero mouse coordinates.
function Get-PopupMenuItems([IntPtr]$menuHwnd) {
    $hmenu = [Win32TrayVerify]::SendMessageW($menuHwnd, [Win32TrayVerify]::MN_GETHMENU, [IntPtr]::Zero, [IntPtr]::Zero)
    $count = 0
    if ($hmenu -ne [IntPtr]::Zero) { $count = [Win32TrayVerify]::GetMenuItemCount($hmenu) }

    $out = New-Object System.Collections.Generic.List[object]
    for ($i = 0; $i -lt $count; $i++) {
        $id = [int][Win32TrayVerify]::GetMenuItemID($hmenu, $i)
        $state = [Win32TrayVerify]::GetMenuState($hmenu, [uint32]$id, 0)
        # MF_GRAYED (0x1) / MF_DISABLED (0x2) bits; 0xFFFFFFFF means error (treat as disabled).
        $enabled = ($state -ne [uint32]::MaxValue) -and (($state -band 0x3) -eq 0)
        $sb = New-Object System.Text.StringBuilder 512
        [void][Win32TrayVerify]::GetMenuStringW($hmenu, [uint32]$i, $sb, $sb.Capacity, [Win32TrayVerify]::MF_BYPOSITION)
        $out.Add([pscustomobject]@{ Index = $i; Id = $id; Text = $sb.ToString(); Enabled = $enabled })
    }
    return $out.ToArray()
}

function Get-PopupMenuUiaSnapshot([IntPtr]$menuHwnd) {
    try {
        $menuEl = [System.Windows.Automation.AutomationElement]::FromHandle($menuHwnd)
        $uiaItems = @($menuEl.FindAll([System.Windows.Automation.TreeScope]::Descendants,
            [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ControlTypeProperty, [System.Windows.Automation.ControlType]::MenuItem)))
        return @($uiaItems | ForEach-Object { try { "$($_.Current.Name):$($_.Current.IsEnabled)" } catch { "<stale>" } })
    } catch { return @() }
}

function Close-PopupMenuWithoutInvoke([IntPtr]$menuHwnd) {
    if ($menuHwnd -eq [IntPtr]::Zero -or -not [Win32TrayVerify]::IsWindow($menuHwnd)) { return }
    for ($attempt = 0; $attempt -lt 2; $attempt++) {
        [void][Win32TrayVerify]::PostMessageW($menuHwnd, 0x0100, [IntPtr]0x1B, [IntPtr]0x00010001) # WM_KEYDOWN ESC
        [void][Win32TrayVerify]::PostMessageW($menuHwnd, 0x0101, [IntPtr]0x1B, [IntPtr]0xC0010001) # WM_KEYUP ESC
        $closed = Wait-Until { -not [Win32TrayVerify]::IsWindowVisible($menuHwnd) } 2500 80
        if ($closed) { break }
    }
    # Wait for TrackPopupMenu to fully return and DestroyMenu to run (ESC returns command=0 -> no callback fired).
    Start-Sleep -Milliseconds 300
}

function Open-TrayMenuAndGetItems([IntPtr]$mainHwnd, [uint32]$processId, [string]$mode = "ContextMenu") {
    $stray = [Win32TrayVerify]::FindPopupMenuForPid($processId)
    if ($stray -ne [IntPtr]::Zero) { Close-PopupMenuWithoutInvoke $stray }

    $lParam = if ($mode -eq "RightClick") { $script:WmRButtonUp } else { $script:WmContextMenu }
    [void][Win32TrayVerify]::PostMessageW($mainHwnd, $script:TrayCallbackMsg, [IntPtr]::Zero, $lParam)

    $script:lastMenuHwnd = [IntPtr]::Zero
    $ok = Wait-Until {
        $m = [Win32TrayVerify]::FindPopupMenuForPid($processId)
        if ($m -ne [IntPtr]::Zero -and [Win32TrayVerify]::IsWindowVisible($m)) { $script:lastMenuHwnd = $m; return $true }
        return $false
    } 8000 120
    if (-not $ok) { throw "Real tray popup menu (#32768) did not appear for pid $processId (mode=$mode, hwnd=$mainHwnd)." }
    $menuHwnd = $script:lastMenuHwnd

    # Wait for native menu items to be readable from HMENU (authoritative for Win32 menus).
    $items = @()
    $ready = Wait-Until {
        $cur = @(Get-PopupMenuItems $menuHwnd)
        if ($cur.Count -gt 0 -and [Win32TrayVerify]::IsWindowVisible($menuHwnd)) { $script:readyMenuItems = $cur; return $true }
        return $false
    } 5000 150
    if (-not $ready) {
        Close-PopupMenuWithoutInvoke $menuHwnd
        throw "Popup menu #32768 opened but native HMENU items were not readable within 5s."
    }
    $items = @($script:readyMenuItems)
    $uiaSnap = @(Get-PopupMenuUiaSnapshot $menuHwnd)
    if ($null -eq $script:uiaMenuCounts) { $script:uiaMenuCounts = @() }
    $script:uiaMenuCounts = @($script:uiaMenuCounts) + @([int]$uiaSnap.Count)
    return @{ Hwnd = $menuHwnd; Items = $items; UiaItems = $uiaSnap }
}

function Invoke-MenuItemByIdFromOpenMenu([IntPtr]$mainHwnd, $menuInfo, $item) {
    if ($null -eq $item) {
        Close-PopupMenuWithoutInvoke $menuInfo.Hwnd
        throw "Requested tray menu item not found in open menu."
    }
    if (-not $item.Enabled) {
        Close-PopupMenuWithoutInvoke $menuInfo.Hwnd
        throw "Tray menu item '$($item.Text)' (ID $($item.Id)) is MF_GRAYED and must not be invoked as enabled."
    }
    Close-PopupMenuWithoutInvoke $menuInfo.Hwnd
    if ([Win32TrayVerify]::IsWindowVisible($menuInfo.Hwnd)) { throw "Tray popup menu did not close on targeted ESC before command dispatch." }
    [void][Win32TrayVerify]::PostMessageW($mainHwnd, [Win32TrayVerify]::WM_COMMAND, [IntPtr]$item.Id, [IntPtr]::Zero)
    Start-Sleep -Milliseconds 300
}

function Invoke-TrayMenuCommandViaMenu([IntPtr]$mainHwnd, [uint32]$processId, [int]$commandId, [string]$mode = "ContextMenu") {
    $mi = Open-TrayMenuAndGetItems $mainHwnd $processId $mode
    $item = $mi.Items | Where-Object { $_.Id -eq $commandId } | Select-Object -First 1
    Invoke-MenuItemByIdFromOpenMenu $mainHwnd $mi $item
    return $item
}

function Save-PrintWindowPng([IntPtr]$hwnd, [string]$filePath) {
    try {
        if ($hwnd -eq [IntPtr]::Zero -or -not [Win32TrayVerify]::IsWindow($hwnd)) { return }
        $r = New-Object Win32TrayVerify+RECT
        [void][Win32TrayVerify]::GetWindowRect($hwnd, [ref]$r)
        $w = [Math]::Max(1, $r.Right - $r.Left)
        $h = [Math]::Max(1, $r.Bottom - $r.Top)
        $bmp = New-Object System.Drawing.Bitmap($w, $h)
        $g = [System.Drawing.Graphics]::FromImage($bmp)
        try {
            $hdc = $g.GetHdc()
            try { [void][Win32TrayVerify]::PrintWindow($hwnd, $hdc, 2) } finally { $g.ReleaseHdc($hdc) }
        } finally { $g.Dispose() }
        try { $bmp.Save($filePath, [System.Drawing.Imaging.ImageFormat]::Png) } finally { $bmp.Dispose() }
        $script:screenshots += $filePath
    } catch {
        $script:screenshotNotes += ("截图跳过(" + [IO.Path]::GetFileName($filePath) + "): " + $_.Exception.Message)
    }
}

# --- Exact-instance process tracking & isolated launchers ---
$script:tracked = New-Object System.Collections.Generic.List[object]
$script:observedTrayHwnds = New-Object System.Collections.Generic.List[IntPtr]
$script:screenshots = @()
$script:screenshotNotes = @()

function Start-IsolatedInstance {
    param(
        [string]$DataDirVal,
        [string]$EnvKeyVal,
        [bool]$TrayOptIn,
        [bool]$StartupArg = $false,
        [string]$Label = "app"
    )
    $psi = [System.Diagnostics.ProcessStartInfo]::new($resolvedExe)
    $psi.UseShellExecute = $false
    $null = $psi.Environment.Remove("PROXYENV2_LOOPBACK_TEST_FILE")
    $null = $psi.Environment.Remove("PROXYENV2_RUN_KEY")
    $null = $psi.Environment.Remove("PROXYENV2_VERIFY_TRAY")
    $psi.Environment["PROXYENV2_DATA_DIR"] = $DataDirVal
    $psi.Environment["PROXYENV2_ENV_KEY"] = $EnvKeyVal
    if ($TrayOptIn) { $psi.Environment["PROXYENV2_VERIFY_TRAY"] = "1" }
    if ($StartupArg) { $psi.ArgumentList.Add("--startup") }

    $p = [System.Diagnostics.Process]::Start($psi)
    $st = $p.StartTime
    $script:tracked.Add(@{ Process = $p; Id = $p.Id; StartTime = $st; Label = $Label })
    return $p
}

function Stop-ExactTrackedProcesses {
    foreach ($t in $script:tracked) {
        try {
            $p = $t.Process
            $p.Refresh()
            if ($p.HasExited) { continue }

            # Best-effort clean tray exit via locked WM_COMMAND 1003 (TrayIcon subclass handles directly).
            $wins = [Win32TrayVerify]::GetTopLevelWindowsForPid([uint32]$t.Id)
            foreach ($h in $wins) {
                if (([Win32TrayVerify]::GetClassNameOf($h)) -eq $script:MainWindowClass -and (Test-TrayRegisteredOnHwnd $h)) {
                    [void][Win32TrayVerify]::PostMessageW($h, [Win32TrayVerify]::WM_COMMAND, [IntPtr]$script:CmdExit, [IntPtr]::Zero)
                }
            }
            if ($p.WaitForExit(2500)) { continue }
            if (-not (Test-TrayRegisteredOnHwnd ([IntPtr]$wins[0]))) {
                try { [void]$p.CloseMainWindow() } catch { }
                if ($p.WaitForExit(1500)) { continue }
            }
            $p.Refresh()
            if ($p.HasExited) { continue }

            # Hard kill ONLY this exact PID after verifying StartTime still matches the process we started (no PID reuse kill).
            $cur = Get-Process -Id $t.Id -ErrorAction SilentlyContinue
            if ($null -ne $cur -and $cur.StartTime -eq $t.StartTime) {
                Stop-Process -Id $t.Id -Force -ErrorAction SilentlyContinue
                $null = $p.WaitForExit(5000)
            }
        } catch { }
    }
}

# --- Global state baselines & exact isolated paths ---
$realEnvKeyPath = "Environment"
$realRunKeyPath = "Software\Microsoft\Windows\CurrentVersion\Run"
$realEnvBeforeHashes = @(Get-RegistryValueHashes $realEnvKeyPath)
$realEnvBeforeWriteTicks = Get-RegistryKeyWriteTimeTicks $realEnvKeyPath
$realRunBeforeHashes = @(Get-RegistryValueHashes $realRunKeyPath)
$realRunBeforeWriteTicks = Get-RegistryKeyWriteTimeTicks $realRunKeyPath
$realRunProxyEnv2Before = Read-ValueInfo $realRunKeyPath "ProxyEnv2"
$prodDirBefore = Get-ProdDirSnapshot

$guid = [Guid]::NewGuid().ToString("N")
$instanceId = "TrayUi.$guid"
$rootKeyPath = "Software\ProxyEnv2.IsolatedTests\$instanceId"
$envSubKey = "$rootKeyPath\Environment"
# Exact StartupRegistration derivation rule (kept explicit & cross-checked):
$derivedId = ($envSubKey -replace '^Software\\ProxyEnv2\.IsolatedTests\\', '').Split('\')[0]
$runSubKey = "Software\ProxyEnv2.IsolatedTests\$derivedId\Run"
if ($runSubKey -ne "Software\ProxyEnv2.IsolatedTests\$instanceId\Run") { throw "内部隔离 Run 推导不一致。" }

$isoDataRoot = Join-Path ([System.IO.Path]::GetTempPath()) "ProxyEnv2.IsolatedTests"
$dataDir = Join-Path $isoDataRoot ("TrayData-" + $guid)
$legacyInstanceId = "TrayLegacy.$guid"
$legacyRootKeyPath = "Software\ProxyEnv2.IsolatedTests\$legacyInstanceId"
$legacyEnvSubKey = "$legacyRootKeyPath\Environment"
$legacyDataDir = Join-Path $isoDataRoot ("TrayLegacyData-" + $guid)

New-Item -ItemType Directory -Path $OutputDir -Force | Out-Null

$summary = [ordered]@{
    exePath = $resolvedExe
    isolatedEnvSubKey = "HKCU\$envSubKey"
    isolatedRunSubKey = "HKCU\$runSubKey"
    dataDir = $dataDir
    trayOptInEnv = "PROXYENV2_VERIFY_TRAY=1"
    completedNormalFlow = $false
    error = $null
    checks = [ordered]@{}
    observations = [ordered]@{}
    screenshots = @()
    screenshotNotes = @()
}

# Pre-seed isolated Environment with 4 distinct string sentinels so exact snapshot restore is verifiable.
$kSeed = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($envSubKey, $true)
$kSeed.SetValue("HTTP_PROXY", "http://seed-sentinel.invalid:3101", [Microsoft.Win32.RegistryValueKind]::String)
$kSeed.SetValue("HTTPS_PROXY", "http://seed-sentinel.invalid:3102", [Microsoft.Win32.RegistryValueKind]::String)
$kSeed.SetValue("ALL_PROXY", "socks5h://seed-sentinel.invalid:3103", [Microsoft.Win32.RegistryValueKind]::String)
$kSeed.SetValue("NO_PROXY", "seed-noproxy.invalid", [Microsoft.Win32.RegistryValueKind]::String)
$kSeed.Dispose()
$seedEnvCanonical = Get-KeyCanonicalString $envSubKey

$cfgPath = Join-Path $dataDir "config.json"
$statePath = Join-Path $dataDir "state.json"

function Read-SavedConfigJson {
    if (-not (Test-Path -LiteralPath $cfgPath)) { return $null }
    try { return (Get-Content -LiteralPath $cfgPath -Raw -Encoding UTF8 | ConvertFrom-Json) } catch { return $null }
}

function Sync-DraftFromDisk($root, [string]$expectedPort, [bool]$expectedPower) {
    [void](Close-PreferencesIfOpen ([uint32]$root.Current.ProcessId) 2000)
    $refreshBtn = Find-OptionalById $root "RefreshCurrent"
    if ($null -ne $refreshBtn -and [bool]$refreshBtn.Current.IsEnabled) { Invoke-Button $refreshBtn; Start-Sleep -Milliseconds 300 }
    $discardBtn = Find-OptionalById $root "Discard"
    if ($null -ne $discardBtn -and [bool]$discardBtn.Current.IsEnabled) { Invoke-Button $discardBtn }
    [void](Wait-Until {
        $p = Get-TextValue (Find-ById $root "Port")
        $pw = Get-ToggleOn (Find-ById $root "Power")
        return ($p -eq $expectedPort -and $pw -eq $expectedPower)
    } 8000 200)
}

try {
    # ================= Phase 1: Normal tray startup is strictly read-only =================
    $p1 = Start-IsolatedInstance $dataDir $envSubKey $true $false "TrayMain"
    $hwnd1 = [IntPtr]::Zero
    $okStart1 = Wait-Until {
        $h = Find-MainHwndForPid ([uint32]$p1.Id) $true $true
        if ($h -ne [IntPtr]::Zero -and [Win32TrayVerify]::IsWindowVisible($h)) { $script:hwnd1Found = $h; return $true }
        return $false
    } ($StartupTimeoutSec * 1000) 300 -Abort { $p1.HasExited }
    if (-not $okStart1) { throw "Timed out waiting for visible main window + tray icon in normal startup (HasExited=$($p1.HasExited))." }
    $hwnd1 = $script:hwnd1Found
    $script:observedTrayHwnds.Add($hwnd1)
    Start-Sleep -Milliseconds 1800
    $root1 = Get-RootFromHwnd $hwnd1

    $summary.checks["normalStartupMainWindowVisible"] = ([bool][Win32TrayVerify]::IsWindowVisible($hwnd1) -and $p1.MainWindowHandle -ne [IntPtr]::Zero)
    $summary.checks["normalStartupTrayRegisteredForExactMainHwnd"] = (Test-TrayRegisteredOnHwnd $hwnd1)
    $uiaInit = Get-TrayUiaInfo $hwnd1 $true
    $summary.observations.initialTrayTooltip = $uiaInit.Name
    $summary.checks["normalStartupTrayUiaIconPresent"] = ($uiaInit.Found -and $uiaInit.Name.Contains("ProxyEnv"))
    $summary.checks["normalStartupEnvUntouched"] = ((Get-KeyCanonicalString $envSubKey) -ceq $seedEnvCanonical)
    $dataFilesAtStartup = if (Test-Path -LiteralPath $dataDir) { @(Get-ChildItem -LiteralPath $dataDir -Force).Count } else { 0 }
    $summary.checks["normalStartupNoConfigStateOrDataFiles"] = (-not (Test-Path -LiteralPath $cfgPath) -and -not (Test-Path -LiteralPath $statePath) -and $dataFilesAtStartup -eq 0)
    $summary.checks["normalStartupRunReadOnlyKeyNotCreated"] = (-not (Test-RegistrySubKeyExists $runSubKey) -and -not (Read-ValueInfo $runSubKey "ProxyEnv2").Exists)
    Save-PrintWindowPng $hwnd1 (Join-Path $OutputDir "tray-01-startup-readonly.png")

    # ================= Phase 2: Autostart switch isolated Run add/remove (real Preferences ToggleSwitch) =================
    Invoke-ButtonByIdWhenEnabled $root1 "Settings"
    $foundAuto = Wait-Until { $null -ne (Find-OptionalById $root1 $AutoStartToggleId) -and -not [bool](Find-OptionalById $root1 $AutoStartToggleId).Current.IsOffscreen } 8000 150
    if (-not $foundAuto) { throw "开机自启 ToggleSwitch (AutomationId=$AutoStartToggleId) 未在设置对话框中出现。" }
    $autoEl = Find-ById $root1 $AutoStartToggleId

    # DialogOpen makes canToggle=false -> 1002 grayed and WM_COMMAND 1002 ignored.
    $menuDuringDialog = Open-TrayMenuAndGetItems $hwnd1 ([uint32]$p1.Id) "ContextMenu"
    $togDuringDialog = $menuDuringDialog.Items | Where-Object { $_.Id -eq $script:CmdToggle } | Select-Object -First 1
    $summary.checks["trayToggleGrayedWhilePreferencesOpen"] = ($null -ne $togDuringDialog -and -not $togDuringDialog.Enabled)
    Close-PopupMenuWithoutInvoke $menuDuringDialog.Hwnd
    [void][Win32TrayVerify]::PostMessageW($hwnd1, [Win32TrayVerify]::WM_COMMAND, [IntPtr]$script:CmdToggle, [IntPtr]::Zero)
    Start-Sleep -Milliseconds 900
    $summary.checks["trayToggleIgnoredWhilePreferencesOpenWritesNothing"] = ((Get-KeyCanonicalString $envSubKey) -ceq $seedEnvCanonical -and -not (Test-Path -LiteralPath $cfgPath))

    $summary.checks["autostartInitialOffWhenNoRunValue"] = (-not (Get-ToggleOn $autoEl))

    # ON -> exact isolated ProxyEnv2 REG_SZ "<exe>" --startup
    $exeProcPath = $p1.Path
    if ([string]::IsNullOrEmpty($exeProcPath)) { $exeProcPath = $resolvedExe }
    $expectedRunCmd = '"' + $exeProcPath + '" --startup'
    $summary.observations.expectedRunCommand = $expectedRunCmd

    Set-Toggle $autoEl $true
    $onOk = Wait-Until { (Read-ValueInfo $runSubKey "ProxyEnv2").Exists } 5000 100
    $runValOn = Read-ValueInfo $runSubKey "ProxyEnv2"
    $summary.observations.runCommandAfterOn = [string]$runValOn.Value
    $summary.checks["autostartOnWritesIsolatedProxyEnv2ExactCommand"] = (
        $onOk -and $runValOn.Kind -eq [int][Microsoft.Win32.RegistryValueKind]::String -and
        [string]$runValOn.Value -ceq $expectedRunCmd -and $runValOn.Value.Length -le 260 -and
        -not ([string]$runValOn.Value).Contains("--silent")
    )
    $summary.checks["autostartOnToggleStateOnAndNoError"] = ((Get-ToggleOn $autoEl) -and (Get-OptionalErrorText $root1 "AutoStartError") -eq "")

    # Seed sibling value in isolated Run key to prove OFF deletes ONLY ProxyEnv2 and keeps Run key & siblings.
    $rkRun = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($runSubKey, $true)
    $rkRun.SetValue("LegacyKeep", "keep-me-sentinel", [Microsoft.Win32.RegistryValueKind]::String)
    $rkRun.Dispose()

    Set-Toggle $autoEl $false
    $offOk = Wait-Until { -not (Read-ValueInfo $runSubKey "ProxyEnv2").Exists } 5000 100
    $summary.checks["autostartOffDeletesOnlyProxyEnv2KeepsSiblingAndRunKey"] = (
        $offOk -and -not (Get-ToggleOn $autoEl) -and (Test-RegistrySubKeyExists $runSubKey) -and
        ((Read-ValueInfo $runSubKey "LegacyKeep").Value -eq "keep-me-sentinel")
    )

    Set-Toggle $autoEl $true
    [void](Wait-Until { [string](Read-ValueInfo $runSubKey "ProxyEnv2").Value -ceq $expectedRunCmd } 5000 100)
    Set-Toggle $autoEl $false
    [void](Wait-Until { -not (Read-ValueInfo $runSubKey "ProxyEnv2").Exists } 5000 100)
    $summary.checks["autostartSecondOnOffCycleWorks"] = (-not (Read-ValueInfo $runSubKey "ProxyEnv2").Exists -and -not (Get-ToggleOn $autoEl) -and (Get-OptionalErrorText $root1 "AutoStartError") -eq "")
    $summary.checks["autostartTogglesNeverTouchIsolatedEnv"] = ((Get-KeyCanonicalString $envSubKey) -ceq $seedEnvCanonical)
    $summary.checks["autostartTogglesNeverTouchRealRunOrEnv"] = (
        ((Get-RegistryValueHashes $realRunKeyPath) -join "`n") -eq ($realRunBeforeHashes -join "`n") -and
        ((Read-ValueInfo $realRunKeyPath "ProxyEnv2").Value -ceq $realRunProxyEnv2Before.Value) -and
        (((Get-RegistryValueHashes $realEnvKeyPath) -join "`n") -eq ($realEnvBeforeHashes -join "`n"))
    )

    $summary.checks["preferencesClosedCleanlyAfterAutostart"] = (Close-PreferencesIfOpen ([uint32]$p1.Id) 5000)

    # ================= Phase 3: Close hides, no-config tray toggle restores window without writes, open same HWND =================
    $null = $p1.CloseMainWindow()
    [void](Wait-Until { -not [Win32TrayVerify]::IsWindowVisible($hwnd1) } 5000 120)
    Start-Sleep -Milliseconds 1200
    $p1.Refresh()
    $summary.checks["closeHidesWindowNotExitKeepsTray"] = (
        -not $p1.HasExited -and [Win32TrayVerify]::IsWindow($hwnd1) -and -not [Win32TrayVerify]::IsWindowVisible($hwnd1) -and
        $p1.MainWindowHandle -eq [IntPtr]::Zero -and (Test-TrayRegisteredOnHwnd $hwnd1)
    )
    $summary.checks["closeHideKeepsEnvUntouched"] = ((Get-KeyCanonicalString $envSubKey) -ceq $seedEnvCanonical)

    # No-saved-config 1002 special case: restores main window with "尚未保存配置" status, 0 env/config writes.
    $menuNoCfg = Open-TrayMenuAndGetItems $hwnd1 ([uint32]$p1.Id) "RightClick"
    $mi1001 = $menuNoCfg.Items | Where-Object { $_.Id -eq $script:CmdOpen } | Select-Object -First 1
    $mi1002 = $menuNoCfg.Items | Where-Object { $_.Id -eq $script:CmdToggle } | Select-Object -First 1
    $mi1003 = $menuNoCfg.Items | Where-Object { $_.Id -eq $script:CmdExit } | Select-Object -First 1
    $summary.checks["trayMenuHasExactThreeItemsAndNoSaveLabels"] = (
        $menuNoCfg.Items.Count -eq 3 -and $null -ne $mi1001 -and $null -ne $mi1002 -and $null -ne $mi1003 -and
        $mi1001.Text -eq $script:MenuTextOpen -and $mi1003.Text -eq $script:MenuTextExit -and
        $mi1002.Text -eq "启用代理" -and $mi1002.Enabled
    )
    Save-PrintWindowPng $menuNoCfg.Hwnd (Join-Path $OutputDir "tray-02-native-menu.png")
    Invoke-MenuItemByIdFromOpenMenu $hwnd1 $menuNoCfg $mi1002
    $root1 = Get-RootFromHwnd $hwnd1
    [void](Wait-Until { [Win32TrayVerify]::IsWindowVisible($hwnd1) -and (Get-TextBlockName $root1 "Status").Contains("尚未保存配置") } 8000 200)
    $summary.checks["noSavedConfigTrayToggleRestoresSameWindowWithPrompt"] = (
        [Win32TrayVerify]::IsWindowVisible($hwnd1) -and (Get-TextBlockName $root1 "Status").Contains("尚未保存配置") -and -not $p1.HasExited
    )
    $summary.checks["noSavedConfigTrayToggleZeroEnvOrConfigWrites"] = (
        ((Get-KeyCanonicalString $envSubKey) -ceq $seedEnvCanonical) -and -not (Test-Path -LiteralPath $cfgPath) -and -not (Test-Path -LiteralPath $statePath)
    )

    # Close-hide again -> tray menu "打开设置" (1001) restores same HWND and does NOT open Preferences dialog.
    $null = $p1.CloseMainWindow()
    [void](Wait-Until { -not [Win32TrayVerify]::IsWindowVisible($hwnd1) } 5000 120)
    [void](Invoke-TrayMenuCommandViaMenu $hwnd1 ([uint32]$p1.Id) $script:CmdOpen "ContextMenu")
    [void](Wait-Until { [Win32TrayVerify]::IsWindowVisible($hwnd1) } 8000 150)
    Start-Sleep -Milliseconds 500
    $root1 = Get-RootFromHwnd $hwnd1
    $autoAfterOpen = Find-OptionalById $root1 $AutoStartToggleId
    $prefNotOpened = ($null -eq $autoAfterOpen) -or [bool]$autoAfterOpen.Current.IsOffscreen
    $summary.checks["trayMenuOpenRestoresSameWindowNoPreferencesPopup"] = (
        [Win32TrayVerify]::IsWindowVisible($hwnd1) -and -not $p1.HasExited -and (Find-MainHwndForPid ([uint32]$p1.Id) $true $true) -eq $hwnd1 -and $prefNotOpened
    )

    # Close-hide again -> left click callback (WM_LBUTTONUP) restores same HWND.
    $null = $p1.CloseMainWindow()
    [void](Wait-Until { -not [Win32TrayVerify]::IsWindowVisible($hwnd1) } 5000 120)
    [void][Win32TrayVerify]::PostMessageW($hwnd1, $script:TrayCallbackMsg, [IntPtr]::Zero, $script:WmLButtonUp)
    [void](Wait-Until { [Win32TrayVerify]::IsWindowVisible($hwnd1) } 8000 150)
    $summary.checks["trayLeftClickRestoresSameWindow"] = ([Win32TrayVerify]::IsWindowVisible($hwnd1) -and -not $p1.HasExited)

    # ================= Phase 4: Single-instance second no-arg launch (tray scope only) =================
    $null = $p1.CloseMainWindow()
    [void](Wait-Until { -not [Win32TrayVerify]::IsWindowVisible($hwnd1) } 5000 120)
    $tDup = [DateTime]::UtcNow
    $dup1 = Start-IsolatedInstance $dataDir $envSubKey $true $false "TrayDupNoArg"
    $dupExited = $dup1.WaitForExit(10000)
    $dupMs = [int]([DateTime]::UtcNow - $tDup).TotalMilliseconds
    [void](Wait-Until { [Win32TrayVerify]::IsWindowVisible($hwnd1) } 8000 150)
    $summary.observations.duplicateNoArgExitMs = $dupMs
    $summary.checks["singleInstanceSecondNoArgExitsZeroFast"] = ($dupExited -and $dup1.ExitCode -eq 0 -and $dupMs -lt 10000)
    $summary.checks["secondNoArgRestoresFirstInstanceSameWindow"] = (
        -not $p1.HasExited -and [Win32TrayVerify]::IsWindowVisible($hwnd1) -and (Find-MainHwndForPid ([uint32]$p1.Id) $true $true) -eq $hwnd1
    )

    # ================= Phase 5: Apply saved config; tray enable/disable reuse saved config & sync state =================
    $root1 = Get-RootFromHwnd $hwnd1
    Set-TextValue (Find-ById $root1 "Host") "127.0.0.1"
    Set-TextValue (Find-ById $root1 "Port") "17891"
    Set-Toggle (Find-ById $root1 "Power") $true
    Set-Toggle (Find-ById $root1 "Http") $true
    Start-Sleep -Milliseconds 400
    Invoke-ButtonByIdWhenEnabled $root1 "Apply"
    $savedExpectedHttp = "http://127.0.0.1:17891"
    $applyOk = Wait-Until {
        $cfg = Read-SavedConfigJson
        $envHttp = [string](Read-ValueInfo $envSubKey "HTTP_PROXY").Value
        $cfg -ne $null -and $cfg.enabled -eq $true -and [string]$cfg.httpPort -eq "17891" -and $envHttp -eq $savedExpectedHttp -and
        -not [bool](Find-ById $root1 "Apply").Current.IsEnabled
    } 20000 250
    $summary.checks["uiApplySavesKnownConfigAndEnvForTrayTests"] = $applyOk

    $uiaAfterApply = Get-TrayUiaInfo $hwnd1 $true
    $menuEnabled = Open-TrayMenuAndGetItems $hwnd1 ([uint32]$p1.Id) "ContextMenu"
    $togEnabled = $menuEnabled.Items | Where-Object { $_.Id -eq $script:CmdToggle } | Select-Object -First 1
    $summary.checks["trayTooltipAndMenuLabelReflectEnabledSaved"] = (
        $uiaAfterApply.Found -and $uiaAfterApply.Name.Contains("ProxyEnv") -and $null -ne $togEnabled -and
        $togEnabled.Text -eq "停用代理" -and $togEnabled.Enabled
    )
    Close-PopupMenuWithoutInvoke $menuEnabled.Hwnd

    # Clean draft tray 停用 (visible window): restores original seed snapshot, keeps port settings, updates Status & Power.
    [void](Invoke-TrayMenuCommandViaMenu $hwnd1 ([uint32]$p1.Id) $script:CmdToggle "ContextMenu")
    $root1 = Get-RootFromHwnd $hwnd1
    $disOk = Wait-Until {
        $cfg = Read-SavedConfigJson
        return (
            (Get-KeyCanonicalString $envSubKey) -ceq $seedEnvCanonical -and $cfg -ne $null -and $cfg.enabled -eq $false -and
            (Get-TextBlockName $root1 "Status").Contains("已从托盘停用代理并保存")
        )
    } 15000 200
    $root1 = Get-RootFromHwnd $hwnd1
    $summary.checks["trayDisableUsesEngineSnapshotRestoreAndStatus"] = $disOk
    $summary.checks["trayDisableKeepsSavedPortAndSyncsPowerOff"] = (
        [string](Read-SavedConfigJson).httpPort -eq "17891" -and -not (Get-ToggleOn (Find-ById $root1 "Power"))
    )
    $uiaDisabled = Get-TrayUiaInfo $hwnd1 $true
    $menuDisCheck = Open-TrayMenuAndGetItems $hwnd1 ([uint32]$p1.Id) "ContextMenu"
    $togDisCheck = $menuDisCheck.Items | Where-Object { $_.Id -eq $script:CmdToggle } | Select-Object -First 1
    Close-PopupMenuWithoutInvoke $menuDisCheck.Hwnd
    $summary.checks["trayIconPresentAndLabelEnableAfterTrayDisable"] = (
        $uiaDisabled.Found -and $uiaDisabled.Name.Contains("ProxyEnv") -and $null -ne $togDisCheck -and $togDisCheck.Text -eq "启用代理"
    )

    # Ensure draft synced clean, then close window to hide and run tray 启用 while hidden (stays hidden, applies saved config).
    Sync-DraftFromDisk $root1 "17891" $false
    $null = $p1.CloseMainWindow()
    [void](Wait-Until { -not [Win32TrayVerify]::IsWindowVisible($hwnd1) } 5000 120)
    [void](Invoke-TrayMenuCommandViaMenu $hwnd1 ([uint32]$p1.Id) $script:CmdToggle "RightClick")
    $enOk = Wait-Until {
        $cfg = Read-SavedConfigJson
        return ($cfg -ne $null -and $cfg.enabled -eq $true -and [string](Read-ValueInfo $envSubKey "HTTP_PROXY").Value -eq $savedExpectedHttp)
    } 15000 250
    Start-Sleep -Milliseconds 600
    $summary.checks["trayEnableWhileHiddenAppliesSavedConfigEnv"] = $enOk
    $summary.checks["trayEnableWhileHiddenKeepsWindowHidden"] = (
        -not $p1.HasExited -and [Win32TrayVerify]::IsWindow($hwnd1) -and -not [Win32TrayVerify]::IsWindowVisible($hwnd1)
    )

    # Restore visible via tray menu 1001; confirm Power synced to saved Enabled=true and Status recorded success.
    [void](Invoke-TrayMenuCommandViaMenu $hwnd1 ([uint32]$p1.Id) $script:CmdOpen "ContextMenu")
    [void](Wait-Until { [Win32TrayVerify]::IsWindowVisible($hwnd1) } 8000 150)
    $root1 = Get-RootFromHwnd $hwnd1
    $summary.checks["trayHiddenToggleSyncedPowerOnAndStatusAfterRestore"] = (
        (Get-ToggleOn (Find-ById $root1 "Power")) -and (Get-TextBlockName $root1 "Status").Contains("已从托盘启用代理并保存")
    )

    # ================= Phase 5b: External delete / corrupt config.json -> tray toggle refuses with zero writes =================
    # Second --startup while first window is VISIBLE must not hide it; second process exits 0.
    $dupVis = Start-IsolatedInstance $dataDir $envSubKey $true $true "TrayDupStartupWhileVisible"
    $dupVisExited = $dupVis.WaitForExit(10000)
    Start-Sleep -Milliseconds 500
    $summary.checks["secondStartupWhileFirstVisibleKeepsFirstVisible"] = (
        $dupVisExited -and $dupVis.ExitCode -eq 0 -and -not $p1.HasExited -and [Win32TrayVerify]::IsWindowVisible($hwnd1)
    )

    Sync-DraftFromDisk $root1 "17891" $true
    $envBeforeExtDel = Get-KeyCanonicalString $envSubKey
    $stateHashBeforeExtDel = Get-FileSha256 $statePath
    $null = $p1.CloseMainWindow()
    [void](Wait-Until { -not [Win32TrayVerify]::IsWindowVisible($hwnd1) } 5000 120)

    Remove-Item -LiteralPath $cfgPath -Force
    [void][Win32TrayVerify]::PostMessageW($hwnd1, [Win32TrayVerify]::WM_COMMAND, [IntPtr]$script:CmdToggle, [IntPtr]::Zero)
    [void](Wait-Until { [Win32TrayVerify]::IsWindowVisible($hwnd1) -and (Get-TextBlockName $root1 "Status").Contains("尚未保存配置") } 15000 200)
    $root1 = Get-RootFromHwnd $hwnd1
    $summary.checks["externalDeleteConfigRestoresSameWindowWithGuideStatus"] = (
        [Win32TrayVerify]::IsWindowVisible($hwnd1) -and -not $p1.HasExited -and
        (Find-MainHwndForPid ([uint32]$p1.Id) $true $true) -eq $hwnd1 -and
        (Get-TextBlockName $root1 "Status").Contains("尚未保存配置")
    )
    $summary.checks["externalDeleteConfigZeroWritesNoRecreateEnvStateIntact"] = (
        -not (Test-Path -LiteralPath $cfgPath) -and
        ((Get-FileSha256 $statePath) -eq $stateHashBeforeExtDel) -and
        ((Get-KeyCanonicalString $envSubKey) -ceq $envBeforeExtDel)
    )
    $summary.checks["externalDeleteDraftNotResetAndNoModal"] = (
        (Get-TextValue (Find-ById $root1 "Port")) -eq "17891" -and (Get-ToggleOn (Find-ById $root1 "Power")) -and
        ($null -eq (Find-ButtonInProcess ([uint32]$p1.Id) "取消" 300 -OnlyOnscreen))
    )

    # Re-save valid config via UI Apply, then external corruption -> toggle refuses, original corrupt bytes untouched.
    Invoke-ButtonByIdWhenEnabled $root1 "Apply"
    [void](Wait-Until {
        $cfg = Read-SavedConfigJson
        return ($cfg -ne $null -and $cfg.enabled -eq $true -and [string](Read-ValueInfo $envSubKey "HTTP_PROXY").Value -eq $savedExpectedHttp -and
            -not [bool](Find-ById $root1 "Apply").Current.IsEnabled)
    } 20000 250)
    Sync-DraftFromDisk $root1 "17891" $true
    $goodConfigBytes = [System.IO.File]::ReadAllBytes($cfgPath)
    $goodConfigHash = Get-FileSha256 $cfgPath

    $null = $p1.CloseMainWindow()
    [void](Wait-Until { -not [Win32TrayVerify]::IsWindowVisible($hwnd1) } 5000 120)
    [System.IO.File]::WriteAllText($cfgPath, "{ invalid-json-corrupted-by-Verify-UiTray ::", (New-Object System.Text.UTF8Encoding($false)))
    $corruptBytesHash = Get-FileSha256 $cfgPath
    $envBeforeExtCorrupt = Get-KeyCanonicalString $envSubKey
    $stateHashBeforeExtCorrupt = Get-FileSha256 $statePath
    $filesBeforeExtCorrupt = (@(Get-ChildItem -LiteralPath $dataDir -Force | Sort-Object Name | ForEach-Object { $_.Name }) -join "|")

    [void][Win32TrayVerify]::PostMessageW($hwnd1, [Win32TrayVerify]::WM_COMMAND, [IntPtr]$script:CmdToggle, [IntPtr]::Zero)
    [void](Wait-Until { [Win32TrayVerify]::IsWindowVisible($hwnd1) -and (Get-TextBlockName $root1 "Status").Contains("损坏") } 15000 200)
    $root1 = Get-RootFromHwnd $hwnd1
    $filesAfterExtCorrupt = (@(Get-ChildItem -LiteralPath $dataDir -Force | Sort-Object Name | ForEach-Object { $_.Name }) -join "|")
    $summary.checks["externalCorruptConfigRestoresWindowWithCorruptStatus"] = (
        [Win32TrayVerify]::IsWindowVisible($hwnd1) -and -not $p1.HasExited -and
        (Get-TextBlockName $root1 "Status").Contains("损坏") -and
        ($null -eq (Find-ButtonInProcess ([uint32]$p1.Id) "备份并应用" 300 -OnlyOnscreen))
    )
    $summary.checks["externalCorruptConfigBytesAndEnvStateUntouched"] = (
        ((Get-FileSha256 $cfgPath) -eq $corruptBytesHash) -and ($filesAfterExtCorrupt -eq $filesBeforeExtCorrupt) -and
        ((Get-KeyCanonicalString $envSubKey) -ceq $envBeforeExtCorrupt) -and ((Get-FileSha256 $statePath) -eq $stateHashBeforeExtCorrupt) -and
        (Get-TextValue (Find-ById $root1 "Port")) -eq "17891"
    )
    # Restore exact original good config bytes so subsequent phases start from clean state (no .bak, no dialog).
    [System.IO.File]::WriteAllBytes($cfgPath, $goodConfigBytes)
    Invoke-ButtonByIdWhenEnabled $root1 "RefreshCurrent"
    Start-Sleep -Milliseconds 300
    Sync-DraftFromDisk $root1 "17891" $true
    $summary.checks["cleanConfigRestoredForNextPhase"] = ((Get-FileSha256 $cfgPath) -eq $goodConfigHash -and [string](Read-ValueInfo $envSubKey "HTTP_PROXY").Value -eq $savedExpectedHttp)

    # ================= Phase 6: Unsaved draft -> canToggle=false (grayed), zero writes via menu or WM_COMMAND =================
    Set-TextValue (Find-ById $root1 "Port") "17999"
    [void](Wait-Until { [bool](Find-ById $root1 "Discard").Current.IsEnabled } 5000 100)
    $envBeforeDirty = Get-KeyCanonicalString $envSubKey
    $cfgHashBeforeDirty = Get-FileSha256 $cfgPath
    $stateHashBeforeDirty = Get-FileSha256 $statePath

    $menuDirty = Open-TrayMenuAndGetItems $hwnd1 ([uint32]$p1.Id) "ContextMenu"
    $togDirty = $menuDirty.Items | Where-Object { $_.Id -eq $script:CmdToggle } | Select-Object -First 1
    $summary.checks["trayToggleGrayedWhenDraftDirty"] = ($null -ne $togDirty -and -not $togDirty.Enabled)
    Close-PopupMenuWithoutInvoke $menuDirty.Hwnd

    # Even direct WM_COMMAND 1002 is gated by canToggle in TrayIcon/ExecuteCommand -> must be ignored.
    [void][Win32TrayVerify]::PostMessageW($hwnd1, [Win32TrayVerify]::WM_COMMAND, [IntPtr]$script:CmdToggle, [IntPtr]::Zero)
    Start-Sleep -Milliseconds 1500
    $rawCfgDirty = if (Test-Path -LiteralPath $cfgPath) { Get-Content -LiteralPath $cfgPath -Raw -Encoding UTF8 } else { "" }
    $summary.checks["unsavedDraftTrayToggleWritesZeroEnvConfigState"] = (
        ((Get-KeyCanonicalString $envSubKey) -ceq $envBeforeDirty) -and
        ((Get-FileSha256 $cfgPath) -eq $cfgHashBeforeDirty) -and
        ((Get-FileSha256 $statePath) -eq $stateHashBeforeDirty) -and
        (-not $rawCfgDirty.Contains("17999"))
    )
    $summary.checks["unsavedDraftStillInEditorNotSaved"] = ((Get-TextValue (Find-ById $root1 "Port")) -eq "17999")

    Sync-DraftFromDisk $root1 "17891" $true
    $menuAfterDiscard = Open-TrayMenuAndGetItems $hwnd1 ([uint32]$p1.Id) "ContextMenu"
    $togAfterDiscard = $menuAfterDiscard.Items | Where-Object { $_.Id -eq $script:CmdToggle } | Select-Object -First 1
    $summary.checks["trayToggleReenabledAfterDiscardCleanDraft"] = ($null -ne $togAfterDiscard -and $togAfterDiscard.Enabled -and $togAfterDiscard.Text -eq "停用代理")
    Close-PopupMenuWithoutInvoke $menuAfterDiscard.Hwnd

    # ================= Phase 7: Failure (REG_DWORD UnsupportedType on tray enable) writes nothing =================
    Set-Toggle (Find-ById $root1 "Power") $false
    Start-Sleep -Milliseconds 300
    Invoke-ButtonByIdWhenEnabled $root1 "Apply"
    [void](Wait-Until {
        $cfg = Read-SavedConfigJson
        return ($cfg -ne $null -and $cfg.enabled -eq $false -and (Get-KeyCanonicalString $envSubKey) -ceq $seedEnvCanonical -and
            -not [bool](Find-ById $root1 "Apply").Current.IsEnabled)
    } 20000 250)
    Sync-DraftFromDisk $root1 "17891" $false

    # Inject non-string REG_DWORD HTTP_PROXY so Enable is refused by engine with zero env/config/journal writes.
    $rkDword = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($envSubKey, $true)
    $rkDword.SetValue("HTTP_PROXY", 12345, [Microsoft.Win32.RegistryValueKind]::DWord)
    $rkDword.Dispose()

    $envBeforeFail = Get-KeyCanonicalString $envSubKey
    $cfgHashBeforeFail = Get-FileSha256 $cfgPath
    $stateHashBeforeFail = Get-FileSha256 $statePath
    $filesBeforeFail = (@(Get-ChildItem -LiteralPath $dataDir -Force | Sort-Object Name | ForEach-Object { $_.Name }) -join "|")

    # Hide window first: failure from hidden 1002 must auto-restore same window so user sees Status/Banner, with zero writes.
    $null = $p1.CloseMainWindow()
    [void](Wait-Until { -not [Win32TrayVerify]::IsWindowVisible($hwnd1) } 5000 120)

    $menuFail = Open-TrayMenuAndGetItems $hwnd1 ([uint32]$p1.Id) "ContextMenu"
    $togFail = $menuFail.Items | Where-Object { $_.Id -eq $script:CmdToggle } | Select-Object -First 1
    $summary.observations.failToggleLabel = if ($null -ne $togFail) { $togFail.Text } else { "<missing>" }
    $summary.checks["trayOffersEnableWhenDisabledForFailureTest"] = ($null -ne $togFail -and $togFail.Text -eq "启用代理" -and $togFail.Enabled)

    Invoke-MenuItemByIdFromOpenMenu $hwnd1 $menuFail $togFail
    $failStatusOk = Wait-Until {
        $s = Get-TextBlockName (Get-RootFromHwnd $hwnd1) "Status"
        return ([Win32TrayVerify]::IsWindowVisible($hwnd1) -and ($s.StartsWith("未生效") -or $s.StartsWith("失败")))
    } 15000 200
    Start-Sleep -Milliseconds 500
    $root1 = Get-RootFromHwnd $hwnd1
    $summary.observations.failureStatusText = (Get-TextBlockName $root1 "Status")
    $filesAfterFail = (@(Get-ChildItem -LiteralPath $dataDir -Force | Sort-Object Name | ForEach-Object { $_.Name }) -join "|")

    $summary.checks["failureFromHiddenRestoresSameWindowWithFailureStatus"] = ($failStatusOk -and -not $p1.HasExited)
    $summary.checks["failureTrayEnableWritesZeroEnvValuesOrTypes"] = ((Get-KeyCanonicalString $envSubKey) -ceq $envBeforeFail)
    $summary.checks["failureTrayEnableWritesNoConfigOrState"] = (
        ((Get-FileSha256 $cfgPath) -eq $cfgHashBeforeFail) -and ((Get-FileSha256 $statePath) -eq $stateHashBeforeFail) -and
        ($filesAfterFail -eq $filesBeforeFail)
    )
    $summary.checks["failureHasNoModalDialogAndWindowVisible"] = (
        -not $p1.HasExited -and [Win32TrayVerify]::IsWindowVisible($hwnd1) -and
        ($null -eq (Find-ButtonInProcess ([uint32]$p1.Id) "取消" 300 -OnlyOnscreen))
    )
    Save-PrintWindowPng $hwnd1 (Join-Path $OutputDir "tray-03-failure-restored-no-write.png")

    # Clean failure injection, re-enable via UI Apply so saved config is Enabled=true for --startup test; proves recovery.
    $rkRestore = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($envSubKey, $true)
    $rkRestore.SetValue("HTTP_PROXY", "http://seed-sentinel.invalid:3101", [Microsoft.Win32.RegistryValueKind]::String)
    $rkRestore.Dispose()
    Invoke-ButtonByIdWhenEnabled $root1 "RefreshCurrent"
    Start-Sleep -Milliseconds 300
    Set-Toggle (Find-ById $root1 "Power") $true
    Start-Sleep -Milliseconds 300
    Invoke-ButtonByIdWhenEnabled $root1 "Apply"
    [void](Wait-Until {
        $cfg = Read-SavedConfigJson
        return ($cfg -ne $null -and $cfg.enabled -eq $true -and [string](Read-ValueInfo $envSubKey "HTTP_PROXY").Value -eq $savedExpectedHttp -and
            -not [bool](Find-ById $root1 "Apply").Current.IsEnabled)
    } 20000 250)
    $summary.checks["appRecoversAfterFailureAndAppliesEnabled"] = (
        [string](Read-ValueInfo $envSubKey "HTTP_PROXY").Value -eq $savedExpectedHttp -and (Read-SavedConfigJson).enabled -eq $true
    )

    # ================= Phase 8: Explicit tray quit releases process, window, icon; leaves env/run/config untouched =================
    $envBeforeQuit1 = Get-KeyCanonicalString $envSubKey
    $runBeforeQuit1 = Get-KeyCanonicalString $runSubKey
    $cfgHashBeforeQuit1 = Get-FileSha256 $cfgPath

    [void](Invoke-TrayMenuCommandViaMenu $hwnd1 ([uint32]$p1.Id) $script:CmdExit "ContextMenu")
    $quit1 = $p1.WaitForExit(15000)
    [void](Wait-Until { -not (Test-TrayRegisteredOnHwnd $hwnd1) } 5000 150)
    $summary.checks["explicitQuitExitsCodeZero"] = ($quit1 -and $p1.ExitCode -eq 0)
    $summary.checks["explicitQuitDestroysWindowAndReleasesTrayIcon"] = (
        -not [Win32TrayVerify]::IsWindow($hwnd1) -and -not (Test-TrayRegisteredOnHwnd $hwnd1)
    )
    $summary.checks["explicitQuitDoesNotChangeEnvRunOrConfig"] = (
        ((Get-KeyCanonicalString $envSubKey) -ceq $envBeforeQuit1) -and
        ((Get-KeyCanonicalString $runSubKey) -ceq $runBeforeQuit1) -and
        ((Get-FileSha256 $cfgPath) -eq $cfgHashBeforeQuit1)
    )

    # ================= Phase 9: --startup hidden & read-only, second --startup dedup, restore same HWND, stale Run cleanup =================
    # Seed stale overlong ProxyEnv2 string (>260 chars) in isolated Run: ReadEnabled sees true but never rewrites; SetEnabled(false) can clear it.
    $staleLongCmd = '"C:\' + ('oldstale' * 40) + '.exe" --startup'
    $rkStale = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($runSubKey, $true)
    $rkStale.SetValue("ProxyEnv2", $staleLongCmd, [Microsoft.Win32.RegistryValueKind]::String)
    $rkStale.SetValue("LegacyKeep", "keep-me-sentinel", [Microsoft.Win32.RegistryValueKind]::String)
    $rkStale.Dispose()

    # Env intentionally differs from saved config (saved Enabled=true port 17891 vs sentinel 3999): any auto-apply would change it.
    $rkPreS = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($envSubKey, $true)
    $rkPreS.SetValue("HTTP_PROXY", "http://before-startup-sentinel.invalid:3999", [Microsoft.Win32.RegistryValueKind]::String)
    $rkPreS.Dispose()

    $envBeforeStartup = Get-KeyCanonicalString $envSubKey
    $runBeforeStartup = Get-KeyCanonicalString $runSubKey
    $cfgHashBeforeStartup = Get-FileSha256 $cfgPath
    $stateHashBeforeStartup = Get-FileSha256 $statePath

    if (-not $p1.HasExited) { throw "前一托盘实例尚未退出，拒绝同时运行两个托盘隔离实例。" }
    $p2 = Start-IsolatedInstance $dataDir $envSubKey $true $true "TrayStartupHidden"
    $hwndS = [IntPtr]::Zero
    $startupReady = Wait-Until {
        $h = Find-MainHwndForPid ([uint32]$p2.Id) $false $true
        if ($h -ne [IntPtr]::Zero) { $script:hwndStartupFound = $h; return $true }
        return $false
    } ($StartupTimeoutSec * 1000) 250 -Abort { $p2.HasExited }
    if (-not $startupReady) { throw "Timed out waiting for hidden main window HWND + tray icon on --startup launch (HasExited=$($p2.HasExited))." }
    $hwndS = $script:hwndStartupFound
    $script:observedTrayHwnds.Add($hwndS)

    # 3.5s continuous visibility sampling to catch delayed accidental Activate.
    $neverVisible = $true
    $sampleUntil = [DateTime]::UtcNow.AddMilliseconds(3500)
    while ([DateTime]::UtcNow -lt $sampleUntil) {
        if ($p2.HasExited -or [Win32TrayVerify]::IsWindowVisible($hwndS)) { $neverVisible = $false; break }
        Start-Sleep -Milliseconds 200
    }
    $p2.Refresh()
    $uiaStartup = Get-TrayUiaInfo $hwndS $true
    $summary.checks["startupFlagWindowStaysHiddenAndProcessAlive"] = ($neverVisible -and -not $p2.HasExited -and -not [Win32TrayVerify]::IsWindowVisible($hwndS) -and $p2.MainWindowHandle -eq [IntPtr]::Zero)
    $summary.checks["startupFlagTrayIconRegisteredAndUiaIconPresent"] = ((Test-TrayRegisteredOnHwnd $hwndS) -and $uiaStartup.Found -and $uiaStartup.Name.Contains("ProxyEnv"))
    $summary.checks["startupFlagDoesNotApplySavedConfigToEnv"] = ((Get-KeyCanonicalString $envSubKey) -ceq $envBeforeStartup)
    $summary.checks["startupFlagDoesNotWriteConfigOrState"] = (((Get-FileSha256 $cfgPath) -eq $cfgHashBeforeStartup) -and ((Get-FileSha256 $statePath) -eq $stateHashBeforeStartup))
    $summary.checks["startupReadEnabledDoesNotRewriteStaleRunValue"] = ((Get-KeyCanonicalString $runSubKey) -ceq $runBeforeStartup)

    # Same isolated scope second `--startup` while first hidden: second exits 0, first stays hidden.
    $dupS = Start-IsolatedInstance $dataDir $envSubKey $true $true "TrayDupStartup"
    $dupSExited = $dupS.WaitForExit(10000)
    Start-Sleep -Milliseconds 800
    $summary.checks["secondStartupLaunchExitsZeroAndKeepsFirstHidden"] = (
        $dupSExited -and $dupS.ExitCode -eq 0 -and -not $p2.HasExited -and -not [Win32TrayVerify]::IsWindowVisible($hwndS)
    )

    # Open from --startup hidden via real tray menu "打开设置": restores exact same HWND, still zero env/config writes.
    [void](Invoke-TrayMenuCommandViaMenu $hwndS ([uint32]$p2.Id) $script:CmdOpen "ContextMenu")
    [void](Wait-Until { [Win32TrayVerify]::IsWindowVisible($hwndS) } 8000 150)
    $root2 = Get-RootFromHwnd $hwndS
    $summary.checks["startupTrayOpenRestoresSameHiddenWindow"] = (
        [Win32TrayVerify]::IsWindowVisible($hwndS) -and -not $p2.HasExited -and (Find-MainHwndForPid ([uint32]$p2.Id) $true $true) -eq $hwndS
    )
    $summary.checks["startupOpenStillReadOnlyEnvAndConfig"] = (
        ((Get-KeyCanonicalString $envSubKey) -ceq $envBeforeStartup) -and ((Get-FileSha256 $cfgPath) -eq $cfgHashBeforeStartup)
    )
    $summary.checks["startupWindowDraftLoadedFromSavedConfig"] = ((Get-TextValue (Find-ById $root2 "Port")) -eq "17891")

    # Verify stale long value is readable as ON in AutoStart UI and can be turned OFF cleanly, then ON refreshes to exact command.
    Invoke-ButtonByIdWhenEnabled $root2 "Settings"
    [void](Wait-Until { $null -ne (Find-OptionalById $root2 $AutoStartToggleId) -and -not [bool](Find-OptionalById $root2 $AutoStartToggleId).Current.IsOffscreen } 8000 150)
    $auto2 = Find-ById $root2 $AutoStartToggleId
    $summary.checks["staleStringAutostartReadsAsOnInUi"] = (Get-ToggleOn $auto2)

    Set-Toggle $auto2 $false
    $staleOffOk = Wait-Until { -not (Read-ValueInfo $runSubKey "ProxyEnv2").Exists } 5000 100
    $summary.checks["overlongStaleAutostartCanBeTurnedOffCleanly"] = (
        $staleOffOk -and ((Read-ValueInfo $runSubKey "LegacyKeep").Value -eq "keep-me-sentinel") -and (Test-RegistrySubKeyExists $runSubKey) -and
        (Get-OptionalErrorText $root2 "AutoStartError") -eq ""
    )
    Set-Toggle $auto2 $true
    [void](Wait-Until { [string](Read-ValueInfo $runSubKey "ProxyEnv2").Value -ceq $expectedRunCmd } 5000 100)
    $summary.checks["reenableAfterStaleWritesExactCurrentCommand"] = ([string](Read-ValueInfo $runSubKey "ProxyEnv2").Value -ceq $expectedRunCmd)
    Set-Toggle $auto2 $false
    [void](Wait-Until { -not (Read-ValueInfo $runSubKey "ProxyEnv2").Exists } 5000 100)
    $summary.checks["autostartOffAfterStartupStillNoEnvOrConfigWrites"] = (
        (-not (Read-ValueInfo $runSubKey "ProxyEnv2").Exists) -and ((Get-KeyCanonicalString $envSubKey) -ceq $envBeforeStartup) -and
        ((Get-FileSha256 $cfgPath) -eq $cfgHashBeforeStartup)
    )
    [void](Close-PreferencesIfOpen ([uint32]$p2.Id) 5000)

    # Hide again -> explicit tray quit from HIDDEN state releases everything.
    $null = $p2.CloseMainWindow()
    [void](Wait-Until { -not [Win32TrayVerify]::IsWindowVisible($hwndS) } 5000 120)
    [void](Invoke-TrayMenuCommandViaMenu $hwndS ([uint32]$p2.Id) $script:CmdExit "ContextMenu")
    $quit2 = $p2.WaitForExit(15000)
    [void](Wait-Until { -not (Test-TrayRegisteredOnHwnd $hwndS) } 5000 150)
    $summary.checks["quitFromHiddenStateExitsZeroAndReleasesAll"] = (
        $quit2 -and $p2.ExitCode -eq 0 -and -not [Win32TrayVerify]::IsWindow($hwndS) -and
        -not (Test-TrayRegisteredOnHwnd $hwndS)
    )
    $summary.checks["quitFromHiddenLeavesEnvUnchanged"] = ((Get-KeyCanonicalString $envSubKey) -ceq $envBeforeStartup)

    # ================= Phase 10: Legacy non-opt-in isolation (multi-window, no tray, normal close, --startup ignored) =================
    $lkSeed = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($legacyEnvSubKey, $true)
    $lkSeed.SetValue("HTTP_PROXY", "http://legacy-sentinel.invalid:1234", [Microsoft.Win32.RegistryValueKind]::String)
    $lkSeed.Dispose()
    $legacyEnvBefore = Get-KeyCanonicalString $legacyEnvSubKey

    $l1 = Start-IsolatedInstance $legacyDataDir $legacyEnvSubKey $false $false "Legacy1"
    $l2 = Start-IsolatedInstance $legacyDataDir $legacyEnvSubKey $false $false "Legacy2"
    $legacyBothVisible = Wait-Until {
        $h1 = Find-MainHwndForPid ([uint32]$l1.Id) $true $false
        $h2 = Find-MainHwndForPid ([uint32]$l2.Id) $true $false
        if ($h1 -ne [IntPtr]::Zero -and $h2 -ne [IntPtr]::Zero -and $h1 -ne $h2) {
            $script:hwndL1 = $h1; $script:hwndL2 = $h2; return $true
        }
        return $false
    } ($StartupTimeoutSec * 1000) 300 -Abort { $l1.HasExited -or $l2.HasExited }
    Start-Sleep -Milliseconds 1500
    $hwndL1Val = [IntPtr]$script:hwndL1; $hwndL2Val = [IntPtr]$script:hwndL2
    $summary.checks["legacyIsolatedTwoWindowsBothVisible"] = ($legacyBothVisible -and -not $l1.HasExited -and -not $l2.HasExited -and $hwndL1Val -ne $hwndL2Val -and [Win32TrayVerify]::IsWindowVisible($hwndL1Val) -and [Win32TrayVerify]::IsWindowVisible($hwndL2Val))
    $summary.checks["legacyIsolatedHasNoTrayIcons"] = (-not (Test-TrayRegisteredOnHwnd $hwndL1Val) -and -not (Test-TrayRegisteredOnHwnd $hwndL2Val))
    $summary.checks["legacyIsolatedStartupEnvUntouched"] = ((Get-KeyCanonicalString $legacyEnvSubKey) -ceq $legacyEnvBefore)

    $null = $l1.CloseMainWindow()
    $l1Exited = $l1.WaitForExit(10000)
    $null = $l2.CloseMainWindow()
    $l2Exited = $l2.WaitForExit(10000)
    $summary.checks["legacyCloseMainWindowExitsNormally"] = ($l1Exited -and $l2Exited)

    $l3 = Start-IsolatedInstance $legacyDataDir $legacyEnvSubKey $false $true "LegacyStartupArg"
    $l3Shown = Wait-Until {
        $h = Find-MainHwndForPid ([uint32]$l3.Id) $true $false
        return ($h -ne [IntPtr]::Zero -and [Win32TrayVerify]::IsWindowVisible($h))
    } ($StartupTimeoutSec * 1000) 300 -Abort { $l3.HasExited }
    $summary.checks["legacyWithoutTrayOptInStartupArgStillShowsWindow"] = $l3Shown
    $null = $l3.CloseMainWindow()
    $l3Exited = $l3.WaitForExit(10000)
    $summary.checks["legacyStartupArgCloseExitsNormally"] = $l3Exited

    $summary.completedNormalFlow = $true
} catch {
    $summary.error = $_.Exception.Message
    $summary.errorDetail = $_.ToString()
    try {
        # Non-secret UI diagnostics only (Status/Banner are masked by app design).
        $diag = @()
        foreach ($t in $script:tracked) {
            try {
                if (-not $t.Process.HasExited) {
                    $hh = Find-MainHwndForPid ([uint32]$t.Id) $false $false
                    if ($hh -ne [IntPtr]::Zero) {
                        $r = Get-RootFromHwnd $hh
                        $diag += ("pid=" + $t.Id + " visible=" + [Win32TrayVerify]::IsWindowVisible($hh) + " status=" + (Get-TextBlockName $r "Status") + " banner=" + (Get-TextBlockName $r "Banner"))
                    }
                }
            } catch { }
        }
        $summary.observations.errorDiagnostics = $diag
    } catch { }
} finally {
    Stop-ExactTrackedProcesses

    # Delete ONLY our two exact GUID leaf subkeys (each contains its own Environment and Run subkeys).
    # Never delete shared parent Software\ProxyEnv2.IsolatedTests even if empty (other tests/user may own/use it).
    foreach ($rk in @($rootKeyPath, $legacyRootKeyPath)) {
        try { [Microsoft.Win32.Registry]::CurrentUser.DeleteSubKeyTree($rk, $false) } catch { }
    }

    # Delete ONLY exact GUID leaf dirs directly under <TEMP>\ProxyEnv2.IsolatedTests.
    # Never delete the shared <TEMP>\ProxyEnv2.IsolatedTests root itself, even if empty.
    foreach ($dir in @($dataDir, $legacyDataDir)) {
        try {
            $parent = [System.IO.Path]::GetDirectoryName($dir)
            $leaf = [System.IO.Path]::GetFileName($dir)
            if (([IO.Path]::GetFullPath($parent)) -eq ([IO.Path]::GetFullPath($isoDataRoot)) -and ($leaf -like "*-$guid")) {
                if (Test-Path -LiteralPath $dir) { Remove-Item -LiteralPath $dir -Recurse -Force -ErrorAction SilentlyContinue }
            }
        } catch { }
    }

    # Global side-effect & cleanup checks (always run and written to summary).
    $realEnvAfterHashes = @(Get-RegistryValueHashes $realEnvKeyPath)
    $realEnvAfterWriteTicks = Get-RegistryKeyWriteTimeTicks $realEnvKeyPath
    $realRunAfterHashes = @(Get-RegistryValueHashes $realRunKeyPath)
    $realRunAfterWriteTicks = Get-RegistryKeyWriteTimeTicks $realRunKeyPath
    $realRunProxyEnv2After = Read-ValueInfo $realRunKeyPath "ProxyEnv2"
    $prodDirAfter = Get-ProdDirSnapshot

    $summary.checks["realHkcuEnvironmentValuesUnchanged"] = (($realEnvAfterHashes -join "`n") -eq ($realEnvBeforeHashes -join "`n"))
    $summary.checks["realHkcuEnvironmentKeyWriteTimeUnchanged"] = ($realEnvAfterWriteTicks -eq $realEnvBeforeWriteTicks)
    $summary.checks["realRunAllValuesUnchanged"] = (($realRunAfterHashes -join "`n") -eq ($realRunBeforeHashes -join "`n"))
    $summary.checks["realRunProxyEnv2Unchanged"] = (
        $realRunProxyEnv2After.Exists -eq $realRunProxyEnv2Before.Exists -and
        $realRunProxyEnv2After.Kind -eq $realRunProxyEnv2Before.Kind -and
        ([string]$realRunProxyEnv2After.Value -ceq [string]$realRunProxyEnv2Before.Value)
    )
    $summary.checks["realRunKeyWriteTimeUnchanged"] = ($realRunAfterWriteTicks -eq $realRunBeforeWriteTicks)
    $summary.checks["prodDataDirUnchanged"] = (
        $prodDirAfter.Exists -eq $prodDirBefore.Exists -and $prodDirAfter.FileNames -eq $prodDirBefore.FileNames -and
        $prodDirAfter.ConfigHash -eq $prodDirBefore.ConfigHash -and $prodDirAfter.StateHash -eq $prodDirBefore.StateHash
    )
    $summary.checks["isolatedRegistryTreesRemoved"] = (
        -not (Test-RegistrySubKeyExists $rootKeyPath) -and -not (Test-RegistrySubKeyExists $legacyRootKeyPath)
    )
    $summary.checks["isolatedDataDirectoriesRemoved"] = (-not (Test-Path -LiteralPath $dataDir) -and -not (Test-Path -LiteralPath $legacyDataDir))

    $allExited = $true
    $anyPidAlive = $false
    foreach ($t in $script:tracked) {
        try {
            $t.Process.Refresh()
            if (-not $t.Process.HasExited) { $allExited = $false }
        } catch { $allExited = $false }
        if ($null -ne (Get-Process -Id $t.Id -ErrorAction SilentlyContinue)) { $anyPidAlive = $true }
    }
    $summary.checks["allStartedProcessesExitedAndPidsGone"] = ($allExited -and -not $anyPidAlive)

    # Only check icon rect for HWNDs observed during THIS run; never assert about other/pre-existing ProxyEnv tray icons.
    $anyHwndTrayLeft = $false
    foreach ($h in $script:observedTrayHwnds) {
        $r = New-Object Win32TrayVerify+RECT
        if ([Win32TrayVerify]::GetTrayIconRect($h, [ref]$r) -eq 0) { $anyHwndTrayLeft = $true }
    }
    $summary.checks["noTrayIconsLeftBehindOnObservedHwnds"] = (-not $anyHwndTrayLeft)

    $summary.uiaMenuItemCounts = @($script:uiaMenuCounts)
    $summary.screenshots = @($script:screenshots)
    $summary.screenshotNotes = @($script:screenshotNotes)
    $summary | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath (Join-Path $OutputDir "tray-summary.json") -Encoding UTF8
}

$summary | ConvertTo-Json -Depth 6
$failed = @($summary.checks.GetEnumerator() | Where-Object { $_.Value -ne $true } | ForEach-Object { $_.Key })
if (-not [string]::IsNullOrEmpty($summary.error) -or -not $summary.completedNormalFlow -or $failed.Count -gt 0) {
    throw ("Tray UI verification failed. error='" + $summary.error + "' failedChecks=[" + ($failed -join ", ") + "]")
}
