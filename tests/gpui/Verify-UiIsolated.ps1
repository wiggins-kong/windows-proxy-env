# Isolated end-to-end Rust GPUI (AccessKit UIA) verification for ProxyEnv.exe. Never touches real HKCU\Environment, legacy config, or existing windows.
[CmdletBinding()]
param(
    [string]$ExePath = (Join-Path (Split-Path (Split-Path $PSScriptRoot -Parent) -Parent) "target\release\ProxyEnv.exe"),
    [string]$OutputDir = (Join-Path (Split-Path (Split-Path $PSScriptRoot -Parent) -Parent) "dist\rust-proof\isolated")
)

$ErrorActionPreference = "Stop"
if ($PSVersionTable.PSVersion.Major -lt 7) { throw "请使用 pwsh (PowerShell 7+) 运行本脚本（SHA256.HashData / Convert.ToHexString 需要 .NET 5+）。" }
$OutputEncoding = [System.Text.Encoding]::UTF8
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$env:DOTNET_CLI_TELEMETRY_OPTOUT = "1"
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
Add-Type -AssemblyName System.Drawing
Add-Type -AssemblyName System.Windows.Forms

Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class Win32Shot {
    [StructLayout(LayoutKind.Sequential)]
    public struct RECT { public int Left; public int Top; public int Right; public int Bottom; }
    [StructLayout(LayoutKind.Sequential)]
    public struct POINT { public int X; public int Y; }
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT rect);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hWnd, int nCmdShow);
    [DllImport("user32.dll")] public static extern bool MoveWindow(IntPtr hWnd, int x, int y, int w, int h, bool repaint);
    [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr hwnd, IntPtr hdcBlt, uint nFlags);
    [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr hWnd, IntPtr hWndInsertAfter, int X, int Y, int cx, int cy, uint uFlags);
    [DllImport("user32.dll")] public static extern IntPtr WindowFromPoint(POINT pt);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint processId);
    [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr hWnd);


    // --- GPUI / AccessKit adaptation helpers (input, wheel scroll, top-level HWND enumeration) ---
    private delegate bool EnumWindowsProcT7(IntPtr hWnd, IntPtr lParam);
    [DllImport("user32.dll")] private static extern bool EnumWindows(EnumWindowsProcT7 cb, IntPtr lParam);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern int GetClassNameW(IntPtr hWnd, System.Text.StringBuilder lpClassName, int nMaxCount);
    [DllImport("user32.dll")] public static extern bool IsWindow(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool PostMessageW(IntPtr hWnd, uint Msg, IntPtr wParam, IntPtr lParam);
    [DllImport("user32.dll")] public static extern bool SetFocus(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int X, int Y);
    [DllImport("user32.dll")] public static extern void mouse_event(uint dwFlags, uint dx, uint dy, int dwData, UIntPtr dwExtraInfo);

    [StructLayout(LayoutKind.Sequential)]
    public struct KEYBDINPUT {
        public ushort wVk;
        public ushort wScan;
        public uint dwFlags;
        public uint time;
        public IntPtr dwExtraInfo;
    }
    [StructLayout(LayoutKind.Sequential)]
    public struct MOUSEINPUT {
        public int dx;
        public int dy;
        public uint mouseData;
        public uint dwFlags;
        public uint time;
        public IntPtr dwExtraInfo;
    }
    // x64 Win32 INPUT: DWORD type (4) + 4 pad + union{MOUSEINPUT(32), KEYBDINPUT(24), HARDWAREINPUT(8)}(32) = 40 bytes.
    [StructLayout(LayoutKind.Explicit, Size = 40)]
    public struct INPUT {
        [FieldOffset(0)] public uint type;
        [FieldOffset(8)] public MOUSEINPUT mi;
        [FieldOffset(8)] public KEYBDINPUT ki;
    }
    [DllImport("user32.dll", SetLastError = true)] public static extern uint SendInput(uint nInputs, INPUT[] pInputs, int cbSize);

    public static string GetClassNameOf(IntPtr hWnd) {
        var sb = new System.Text.StringBuilder(256);
        int n = GetClassNameW(hWnd, sb, sb.Capacity);
        return n > 0 ? sb.ToString(0, n) : "";
    }

    public static IntPtr[] GetAllTopLevelWindowsForPid(uint pid) {
        var list = new System.Collections.Generic.List<IntPtr>();
        EnumWindowsProcT7 cb = (h, l) => {
            uint p; GetWindowThreadProcessId(h, out p);
            if (p == pid) list.Add(h);
            return true;
        };
        EnumWindows(cb, IntPtr.Zero);
        GC.KeepAlive(cb);
        return list.ToArray();
    }

    public static void PostWheel(IntPtr hwnd, int screenX, int screenY, int delta) {
        IntPtr wp = (IntPtr)(uint)((delta & 0xFFFF) << 16);
        IntPtr lp = (IntPtr)(uint)((screenX & 0xFFFF) | ((screenY & 0xFFFF) << 16));
        PostMessageW(hwnd, 0x020A, wp, lp); // WM_MOUSEWHEEL
    }

    public static void MouseClick(int x, int y) {
        SetCursorPos(x, y);
        System.Threading.Thread.Sleep(25);
        mouse_event(0x0002, 0, 0, 0, UIntPtr.Zero); // MOUSEEVENTF_LEFTDOWN
        System.Threading.Thread.Sleep(35);
        mouse_event(0x0004, 0, 0, 0, UIntPtr.Zero); // MOUSEEVENTF_LEFTUP
        System.Threading.Thread.Sleep(25);
    }

    private static void SendKeyInput(ushort vk, ushort scan, uint flags) {
        INPUT[] arr = new INPUT[1];
        arr[0].type = 1; // INPUT_KEYBOARD
        arr[0].ki.wVk = vk;
        arr[0].ki.wScan = scan;
        arr[0].ki.dwFlags = flags;
        arr[0].ki.time = 0;
        arr[0].ki.dwExtraInfo = IntPtr.Zero;
        uint sent = SendInput(1, arr, Marshal.SizeOf(typeof(INPUT)));
        if (sent != 1) { throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error(), "SendInput failed"); }
    }

    public static void PressKey(ushort vk) {
        SendKeyInput(vk, 0, 0);
        System.Threading.Thread.Sleep(35);
        SendKeyInput(vk, 0, 2); // KEYEVENTF_KEYUP
        System.Threading.Thread.Sleep(35);
    }

    public static void SendCtrlA() {
        SendKeyInput(0x11, 0, 0); System.Threading.Thread.Sleep(45); // VK_CONTROL down
        SendKeyInput(0x41, 0, 0); System.Threading.Thread.Sleep(45); // VK_A down
        SendKeyInput(0x41, 0, 2); System.Threading.Thread.Sleep(30); // VK_A up
        SendKeyInput(0x11, 0, 2); System.Threading.Thread.Sleep(45); // VK_CONTROL up
    }

    public static void SendUnicodeText(string text) {
        if (string.IsNullOrEmpty(text)) return;
        foreach (char ch in text.ToCharArray()) {
            SendKeyInput(0, (ushort)ch, 4);     // KEYEVENTF_UNICODE down
            System.Threading.Thread.Sleep(12);
            SendKeyInput(0, (ushort)ch, 4 | 2); // KEYEVENTF_UNICODE | KEYEVENTF_KEYUP
            System.Threading.Thread.Sleep(12);
        }
    }
    public static bool BelongsToProcessAtCenter(IntPtr hwnd, uint pid) {
        RECT r; GetWindowRect(hwnd, out r);
        POINT pt; pt.X = (r.Left + r.Right) / 2; pt.Y = (r.Top + r.Bottom) / 2;
        IntPtr hit = WindowFromPoint(pt);
        uint owner = 0; GetWindowThreadProcessId(hit, out owner);
        return owner == pid;
    }
}
"@

function Get-RealHkcuFingerprint {
    $base = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment", $false)
    if ($null -eq $base) { return @() }
    try {
        $names = @($base.GetValueNames() | Sort-Object)
        $items = foreach ($n in $names) {
            $kind = [int]$base.GetValueKind($n)
            $raw = $base.GetValue($n, "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
            $bytes = [System.Text.Encoding]::UTF8.GetBytes("$kind|$($n.ToUpperInvariant())|$raw")
            $sha = [System.Security.Cryptography.SHA256]::HashData($bytes)
            "$n=" + [Convert]::ToHexString($sha)
        }
        return @($items)
    } finally { $base.Dispose() }
}

function Find-OptionalById($root, [string]$id) {
    if ($null -eq $root) { return $null }
    try {
        $cond = [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::AutomationIdProperty, $id)
        $el = $root.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $cond)
        if ($null -ne $el) { return $el }
    } catch { }
    # Fallback: a dialog/popup of the same process may be hosted in its own top-level HWND.
    try {
        $pidVal = [int]$root.Current.ProcessId
        if ($pidVal -gt 0) {
            $pidCond = [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ProcessIdProperty, $pidVal)
            $wins = [System.Windows.Automation.AutomationElement]::RootElement.FindAll([System.Windows.Automation.TreeScope]::Children, $pidCond)
            foreach ($w in $wins) {
                try {
                    if ([IntPtr]$w.Current.NativeWindowHandle -ne [IntPtr]::Zero -and [IntPtr]$w.Current.NativeWindowHandle -eq [IntPtr]$root.Current.NativeWindowHandle) { continue }
                    $el2 = $w.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $cond)
                    if ($null -ne $el2) { return $el2 }
                } catch { }
            }
        }
    } catch { }
    return $null
}

function Find-ById($root, [string]$id) {
    $el = Find-OptionalById $root $id
    if ($null -eq $el) { throw "UIAutomation element not found: AutomationId=$id" }
    return $el
}

function Test-ElementVisibleObj($el) {
    if ($null -eq $el) { return $false }
    try {
        if ([bool]$el.Current.IsOffscreen) { return $false }
        $r = $el.Current.BoundingRectangle
        if ($r.Width -le 0 -or $r.Height -le 0) { return $false }
        return $true
    } catch { return $false }
}

function Test-ElementVisible($root, [string]$id) {
    $el = Find-OptionalById $root $id
    return (Test-ElementVisibleObj $el)
}

# Interactive helpers below may bring OUR window forward / scroll / click / send keys.
# Read-only helpers above never move the mouse, change focus, or modify any window.
function Get-WindowHwndFromElement($el) {
    if ($null -eq $el) { return [IntPtr]::Zero }
    try {
        $nh = [IntPtr]$el.Current.NativeWindowHandle
        if ($nh -ne [IntPtr]::Zero) { return $nh }
        $cur = $el
        $walker = [System.Windows.Automation.TreeWalker]::RawViewWalker
        for ($i = 0; $i -lt 30; $i++) {
            if ($null -eq $cur) { break }
            try {
                $h = [IntPtr]$cur.Current.NativeWindowHandle
                if ($h -ne [IntPtr]::Zero) { return $h }
            } catch { }
            try { $cur = $walker.GetParent($cur) } catch { break }
        }
        $pidVal = [uint32]$el.Current.ProcessId
        if ($pidVal -ne 0) { return (Get-MainWindowHandleForPid $pidVal $false) }
    } catch { }
    return [IntPtr]::Zero
}

function Ensure-ElementInView($el) {
    if ($null -eq $el) { return }
    try {
        try {
            $sip = $el.GetCurrentPattern([System.Windows.Automation.ScrollItemPattern]::Pattern)
            if ($null -ne $sip) { try { $sip.ScrollIntoView() } catch { } }
        } catch { }
        $hwnd = Get-WindowHwndFromElement $el
        if ($hwnd -eq [IntPtr]::Zero -or -not [Win32Shot]::IsWindowVisible($hwnd)) { return }
        # Scroll inside the actual ContentScroll viewport rect (never stop behind fixed Bar or Footer).
        $minX = 0; $maxX = 0; $minY = 0; $maxY = 0
        $wx = 0; $wy = 0
        $useCs = $false
        for ($i = 0; $i -lt 30; $i++) {
            $r = $null
            try { $r = $el.Current.BoundingRectangle } catch { return }
            if ($null -eq $r -or $r.Width -le 0 -or $r.Height -le 0) { return }
            $rootNow = [System.Windows.Automation.AutomationElement]::FromHandle($hwnd)
            $cs = Find-OptionalById $rootNow "ContentScroll"
            $wr = New-Object Win32Shot+RECT
            if (-not [Win32Shot]::GetWindowRect($hwnd, [ref]$wr)) { return }
            if ($null -ne $cs) {
                $csr = $cs.Current.BoundingRectangle
                if ($csr.Width -gt 40 -and $csr.Height -gt 40) {
                    $minX = [int]($csr.X) + 16; $maxX = [int]($csr.X + $csr.Width) - 16
                    $minY = [int]($csr.Y) + 16; $maxY = [int]($csr.Y + $csr.Height) - 16
                    $wx = [int]($csr.X + $csr.Width / 2.0); $wy = [int]($csr.Y + $csr.Height / 2.0)
                    $useCs = $true
                }
            }
            if (-not $useCs) {
                $minX = $wr.Left + 24; $maxX = $wr.Right - 24
                $minY = $wr.Top + 56;  $maxY = $wr.Bottom - 24
                $wx = [int]($wr.Left + ($wr.Right - $wr.Left) / 2.0); $wy = [int]($minY + ($maxY - $minY) / 2.0)
            }
            $cx = [int]($r.X + ($r.Width / 2.0))
            $cy = [int]($r.Y + ($r.Height / 2.0))
            if ($cx -ge $minX -and $cx -le $maxX -and $cy -ge $minY -and $cy -le $maxY) { return }
            if ($cy -gt $maxY) { $delta = -120 }
            elseif ($cy -lt $minY) { $delta = 120 }
            else { $delta = 0 }
            if ($delta -ne 0) {
                [Win32Shot]::PostWheel($hwnd, $wx, $wy, $delta)
                Start-Sleep -Milliseconds 130
            } else {
                # Horizontally outside (rare): click-safe fallback stop
                return
            }
        }
    } catch { }
}

function Invoke-MouseClickAt([int]$x, [int]$y) {
    [Win32Shot]::MouseClick($x, $y)
}

function Invoke-ElementByMouse($el) {
    if ($null -eq $el) { return }
    Ensure-ElementInView $el
    $hwnd = Get-WindowHwndFromElement $el
    if ($hwnd -ne [IntPtr]::Zero -and [Win32Shot]::IsWindowVisible($hwnd)) {
        [void][Win32Shot]::SetForegroundWindow($hwnd)
        Start-Sleep -Milliseconds 120
    }
    $r = $el.Current.BoundingRectangle
    $cx = [int]($r.X + ($r.Width / 2.0))
    $cy = [int]($r.Y + ($r.Height / 2.0))
    Invoke-MouseClickAt $cx $cy
    Start-Sleep -Milliseconds 120
}

function Ensure-ElementInputFocus($el) {
    if ($null -eq $el) { return }
    Ensure-ElementInView $el
    $hwnd = Get-WindowHwndFromElement $el
    if ($hwnd -ne [IntPtr]::Zero -and [Win32Shot]::IsWindowVisible($hwnd)) {
        [void][Win32Shot]::SetForegroundWindow($hwnd)
        Start-Sleep -Milliseconds 120
    }
    try { $el.SetFocus() } catch { }
    Start-Sleep -Milliseconds 80
    Invoke-ElementByMouse $el
    Start-Sleep -Milliseconds 80
}

function Set-TextByKeyboard($el, [string]$value) {
    Ensure-ElementInputFocus $el
    [Win32Shot]::SendCtrlA()
    Start-Sleep -Milliseconds 100
    if ([string]::IsNullOrEmpty($value)) {
        [Win32Shot]::PressKey(0x08)
    } else {
        [Win32Shot]::SendUnicodeText($value)
    }
    Start-Sleep -Milliseconds 180
}

function Get-TextValue($el) {
    try {
        $vp = $el.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern)
        if ($null -ne $vp) { return [string]$vp.Current.Value }
    } catch { }
    try {
        $tp = $el.GetCurrentPattern([System.Windows.Automation.TextPattern]::Pattern)
        if ($null -ne $tp) { return [string]$tp.DocumentRange.GetText(-1) }
    } catch { }
    return ""
}

function Set-TextValue($el, [string]$value) {
    try {
        $vp = $el.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern)
        if ($null -ne $vp) {
            $vp.SetValue($value)
            # GPUI AccessKit actions are processed asynchronously on the UI thread: poll for confirmation.
            $d = (Get-Date).AddSeconds(2)
            while ((Get-Date) -lt $d) {
                Start-Sleep -Milliseconds 80
                if ((Get-TextValue $el) -eq $value) { return }
            }
        }
    } catch { }
    # Keyboard fallback: briefly wait for IsEnabled (input may have just been revealed by expanding a panel), up to 2 attempts.
    for ($attempt = 0; $attempt -lt 2; $attempt++) {
        $enDeadline = (Get-Date).AddSeconds(1.5)
        while ((Get-Date) -lt $enDeadline) {
            $isEn = $true
            try { $isEn = [bool]$el.Current.IsEnabled } catch { $isEn = $true }
            if ($isEn) { break }
            Start-Sleep -Milliseconds 100
        }
        Set-TextByKeyboard $el $value
        $d2 = (Get-Date).AddSeconds(1.5)
        while ((Get-Date) -lt $d2) {
            Start-Sleep -Milliseconds 100
            if ((Get-TextValue $el) -eq $value) { return }
        }
    }
    throw "Failed to set text value for AutomationId=$($el.Current.AutomationId)"
}

function Set-PasswordValue($el, [string]$value) {
    # GPUI masked Input intentionally hides value (no UIA ValuePattern). On desktops where OS foreground
    # is locked or injected SendInput goes to another foreground window, deliver keyboard input via Win32
    # WM_KEYDOWN (End + Backspace to clear) and WM_CHAR (UTF-16 code units) posted straight to target HWND:
    # GPUI's own WM_KEYDOWN/WM_CHAR window-proc handlers -> InputHandler::replace_text_in_range (real input path).
    try {
        $vp = $el.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern)
        if ($null -ne $vp) {
            $vp.SetValue($value)
            $d = (Get-Date).AddSeconds(1.5)
            while ((Get-Date) -lt $d) {
                Start-Sleep -Milliseconds 80
                if ((Get-TextValue $el) -eq $value) { return }
            }
        }
    } catch { }

    $aid = [string]$el.Current.AutomationId
    for ($attempt = 0; $attempt -lt 2; $attempt++) {
        Ensure-ElementInView $el
        $hwnd = Get-WindowHwndFromElement $el
        if ($hwnd -eq [IntPtr]::Zero) { throw "Cannot locate HWND for password element" }
        $rootNow = [System.Windows.Automation.AutomationElement]::FromHandle($hwnd)
        $target = Find-ById $rootNow $aid
        $enDeadline = (Get-Date).AddSeconds(2)
        while ((Get-Date) -lt $enDeadline) {
            $isEn = $true
            try { $isEn = [bool]$target.Current.IsEnabled } catch { $isEn = $true }
            if ($isEn) { break }
            Start-Sleep -Milliseconds 100
        }
        try { $target.SetFocus() } catch { }
        Start-Sleep -Milliseconds 200

        # VK_END (scan 0x4F) then 600x VK_BACK (scan 0x0E) WM_KEYDOWN to clear any existing value without Ctrl modifier.
        $lpEnd = [IntPtr](1 + (0x4F -shl 16))
        [void][Win32Shot]::PostMessageW($hwnd, 0x0100, [IntPtr]0x23, $lpEnd)
        $lpBk = [IntPtr](1 + (0x0E -shl 16))
        for ($k = 0; $k -lt 600; $k++) {
            [void][Win32Shot]::PostMessageW($hwnd, 0x0100, [IntPtr]0x08, $lpBk)
        }
        Start-Sleep -Milliseconds 250

        if (-not [string]::IsNullOrEmpty($value)) {
            foreach ($ch in $value.ToCharArray()) {
                [void][Win32Shot]::PostMessageW($hwnd, 0x0102, [IntPtr][int][char]$ch, [IntPtr]1)
            }
        }
        Start-Sleep -Milliseconds 350
        # First attempt should be enough (deterministic direct delivery); loop guard only retries if somehow unreachable.
        break
    }
}

function Get-ToggleState($el) {
    try {
        $tp = $el.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern)
        if ($null -ne $tp) { return $tp.Current.ToggleState }
    } catch { }
    return $null
}

function Get-ToggleOn($el) {
    $st = Get-ToggleState $el
    return ($null -ne $st -and $st -eq [System.Windows.Automation.ToggleState]::On)
}

function Set-Toggle($el, [bool]$on) {

    # Non-throwing readiness wait (up to 1.5s) when toggle has no disabled-throw guard, for controls just revealed.
    $enWaitEnd = (Get-Date).AddSeconds(1.5)
    while ((Get-Date) -lt $enWaitEnd) {
        $isEnT = $true
        try { $isEnT = [bool]$el.Current.IsEnabled } catch { $isEnT = $true }
        if ($isEnT) { break }
        Start-Sleep -Milliseconds 100
    }
    $targetState = if ($on) { [System.Windows.Automation.ToggleState]::On } else { [System.Windows.Automation.ToggleState]::Off }
    $tp = $null
    try { $tp = $el.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern) } catch { $tp = $null }
    if ($null -ne $tp) {
        $cur = $null
        try { $cur = $tp.Current.ToggleState } catch { $cur = $null }
        if ($cur -ne $targetState) {
            Ensure-ElementInView $el
            $toggled = $false
            try { $tp.Toggle(); $toggled = $true } catch { $toggled = $false }
            if ($toggled) {
                $d = (Get-Date).AddSeconds(2.5)
                while ((Get-Date) -lt $d) {
                    Start-Sleep -Milliseconds 100
                    $st = Get-ToggleState $el
                    if ($null -ne $st -and $st -eq $targetState) { return }
                }
            }
        }
        if ((Get-ToggleState $el) -eq $targetState) { return }
    }
    # Safe fallback when TogglePattern is unavailable or did not take effect: never blind double-toggle.
    $stNow = Get-ToggleState $el
    if ($null -ne $stNow -and $stNow -eq $targetState) { return }
    if ($null -eq $tp) {
        $ip = $null
        try { $ip = $el.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern) } catch { $ip = $null }
        if ($null -ne $ip) {
            try {
                $ip.Invoke()
                Start-Sleep -Milliseconds 600
                $stAfterInvoke = Get-ToggleState $el
                if ($null -ne $stAfterInvoke -and $stAfterInvoke -eq $targetState) { return }
            } catch { }
        }
    }
    # Last resort single click (only if state still does not match when readable).
    $stBeforeClick = Get-ToggleState $el
    if ($null -eq $stBeforeClick -or $stBeforeClick -ne $targetState) {
        Invoke-ElementByMouse $el
        $d2 = (Get-Date).AddSeconds(2)
        while ((Get-Date) -lt $d2) {
            Start-Sleep -Milliseconds 100
            $stAfterClick = Get-ToggleState $el
            if ($null -ne $stAfterClick -and $stAfterClick -eq $targetState) { return }
        }
    }
}

function Set-ToggleOn($el) {
    Set-Toggle $el $true
}

function Set-ToggleOff($el) {
    Set-Toggle $el $false
}

function Invoke-Button($el) {

    Ensure-ElementInView $el
    $ip = $null
    try { $ip = $el.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern) } catch { $ip = $null }
    if ($null -ne $ip) {
        $ip.Invoke()
        return
    }
    Invoke-ElementByMouse $el
}

function Ensure-ElementExpanded($root, [string]$containerId, [string]$probeId, [int]$timeoutMs = 8000) {
    # Non-throwing lookup inside: collapsed children (e.g. Auth when AuthPanel collapsed) are NOT in UIA tree,
    # so callers must pass ID strings (never pre-evaluated Find-ById elements).
    $deadline = (Get-Date).AddMilliseconds($timeoutMs)

    # Already expanded & probe visible -> never click again (clicking would collapse it).
    if (Test-ElementVisible $root $probeId) { return }

    # Step 1: try ExpandCollapsePattern.Expand() on container (re-fetch container non-throwingly each time).
    while ((Get-Date) -lt $deadline) {
        $panelEl = Find-OptionalById $root $containerId
        if ($null -ne $panelEl) {
            try {
                $ecp = $panelEl.GetCurrentPattern([System.Windows.Automation.ExpandCollapsePattern]::Pattern)
                if ($null -ne $ecp -and $ecp.Current.ExpandCollapseState -ne [System.Windows.Automation.ExpandCollapseState]::Expanded) {
                    try { $ecp.Expand() } catch { }
                }
            } catch { }
            break
        }
        Start-Sleep -Milliseconds 100
    }

    $d1 = (Get-Date).AddSeconds(2)
    if ($d1 -gt $deadline) { $d1 = $deadline }
    while ((Get-Date) -lt $d1) {
        if (Test-ElementVisible $root $probeId) { return }
        Start-Sleep -Milliseconds 100
    }
    if (Test-ElementVisible $root $probeId) { return }

    # Step 2 fallback: invoke a visible header button child inside the panel (excluding probeId itself, e.g. Auth).
    if ((Get-Date) -lt $deadline) {
        try {
            $panelEl = Find-OptionalById $root $containerId
            if ($null -ne $panelEl) {
                $btnCond = [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ControlTypeProperty, [System.Windows.Automation.ControlType]::Button)
                $btns = $panelEl.FindAll([System.Windows.Automation.TreeScope]::Descendants, $btnCond)
                foreach ($b in $btns) {
                    try {
                        if ([string]$b.Current.AutomationId -eq $probeId) { continue }
                        if (-not (Test-ElementVisibleObj $b)) { continue }
                        Invoke-Button $b
                        break
                    } catch { }
                }
            }
        } catch { }
        $d2 = (Get-Date).AddSeconds(2)
        if ($d2 -gt $deadline) { $d2 = $deadline }
        while ((Get-Date) -lt $d2) {
            if (Test-ElementVisible $root $probeId) { return }
            Start-Sleep -Milliseconds 100
        }
    }
    if (Test-ElementVisible $root $probeId) { return }

    # Step 3 fallback: click header strip of the panel (top row, away from inner controls).
    if ((Get-Date) -lt $deadline) {
        try {
            $panelEl = Find-OptionalById $root $containerId
            if ($null -ne $panelEl) {
                Ensure-ElementInView $panelEl
                $r = $panelEl.Current.BoundingRectangle
                if ($r.Width -gt 0 -and $r.Height -gt 0) {
                    $hwnd = Get-WindowHwndFromElement $panelEl
                    if ($hwnd -ne [IntPtr]::Zero -and [Win32Shot]::IsWindowVisible($hwnd)) { [void][Win32Shot]::SetForegroundWindow($hwnd); Start-Sleep -Milliseconds 100 }
                    $hx = [int]($r.X + [Math]::Min(160.0, $r.Width / 2.0))
                    $hy = [int]($r.Y + [Math]::Min(18.0, $r.Height / 2.0))
                    Invoke-MouseClickAt $hx $hy
                }
            }
        } catch { }
        while ((Get-Date) -lt $deadline) {
            if (Test-ElementVisible $root $probeId) { return }
            Start-Sleep -Milliseconds 100
        }
    }
    # If still not visible after timeoutMs, return quietly; the caller's subsequent original Find-ById($probeId)
    # executes with its original throw (never weaken or bypass the caller's assertions).
}

function Get-ComboSelectedText($combo) {
    try {
        $vp = $combo.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern)
        if ($null -ne $vp) {
            $v = [string]$vp.Current.Value
            if (-not [string]::IsNullOrEmpty($v)) { return $v }
        }
    } catch { }
    try {
        $sp = $combo.GetCurrentPattern([System.Windows.Automation.SelectionPattern]::Pattern)
        if ($null -ne $sp) {
            $sel = $sp.Current.GetSelection()
            if ($null -ne $sel -and $sel.Count -gt 0) { return [string]$sel[0].Current.Name }
        }
    } catch { }
    try {
        $nm = [string]$combo.Current.Name
        if ($nm -in @('SOCKS5', 'SOCKS5h', '跟随系统', '浅色', '深色')) { return $nm }
    } catch { }
    return ""
}

function Close-ComboPopup($combo) {
    $collapsed = $false
    try {
        $ec = $combo.GetCurrentPattern([System.Windows.Automation.ExpandCollapsePattern]::Pattern)
        if ($null -ne $ec -and $ec.Current.ExpandCollapseState -eq [System.Windows.Automation.ExpandCollapseState]::Expanded) {
            try { $ec.Collapse() } catch { }
            $cDeadline = (Get-Date).AddSeconds(2)
            while ((Get-Date) -lt $cDeadline -and $ec.Current.ExpandCollapseState -eq [System.Windows.Automation.ExpandCollapseState]::Expanded) {
                Start-Sleep -Milliseconds 100
            }
            if ($ec.Current.ExpandCollapseState -ne [System.Windows.Automation.ExpandCollapseState]::Expanded) { $collapsed = $true }
        } else {
            $collapsed = $true
        }
    } catch { $collapsed = $true }
    if (-not $collapsed) {
        try {
            $hwnd = Get-WindowHwndFromElement $combo
            if ($hwnd -ne [IntPtr]::Zero) { [void][Win32Shot]::SetForegroundWindow($hwnd) }
            [Win32Shot]::PressKey(0x1B)
        } catch { }
    }
    Start-Sleep -Milliseconds 300
}

function Select-ComboOption($combo, [string]$itemName, [string[]]$Options = $null) {
    if ($null -eq $Options) {
        $aid = ""
        try { $aid = [string]$combo.Current.AutomationId } catch { }
        if ($aid -eq 'Scheme') { $Options = @('SOCKS5', 'SOCKS5h') }
        elseif ($aid -eq 'Theme') { $Options = @('跟随系统', '浅色', '深色') }
        else { $Options = @() }
    }
    $targetIndex = -1
    if ($Options.Count -gt 0) { $targetIndex = [Array]::IndexOf([string[]]$Options, [string]$itemName) }

    $pidVal = [int]$combo.Current.ProcessId
    $pidCond = [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ProcessIdProperty, $pidVal)
    $nameCond = [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::NameProperty, $itemName)
    $typeCond = [System.Windows.Automation.OrCondition]::new(
        [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ControlTypeProperty, [System.Windows.Automation.ControlType]::ListItem),
        [System.Windows.Automation.OrCondition]::new(
            [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ControlTypeProperty, [System.Windows.Automation.ControlType]::MenuItem),
            [System.Windows.Automation.OrCondition]::new(
                [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ControlTypeProperty, [System.Windows.Automation.ControlType]::Button),
                [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ControlTypeProperty, [System.Windows.Automation.ControlType]::Custom)
            )
        )
    )
    $itemCond = [System.Windows.Automation.AndCondition]::new($nameCond, $typeCond)

    $deadline = (Get-Date).AddSeconds(10)
    while ((Get-Date) -lt $deadline) {
        if ((Get-ComboSelectedText $combo) -eq $itemName) {
            Close-ComboPopup $combo
            if ((Get-ComboSelectedText $combo) -eq $itemName) { return }
        }

        $ec = $null
        try { $ec = $combo.GetCurrentPattern([System.Windows.Automation.ExpandCollapsePattern]::Pattern) } catch { $ec = $null }
        if ($null -ne $ec) {
            try {
                if ($ec.Current.ExpandCollapseState -ne [System.Windows.Automation.ExpandCollapseState]::Expanded) { $ec.Expand() }
            } catch { }
            Start-Sleep -Milliseconds 450
        } else {
            Ensure-ElementInputFocus $combo
            Start-Sleep -Milliseconds 450
        }

        $it = $null
        try { $it = $combo.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $itemCond) } catch { }
        if ($null -eq $it) {
            try {
                foreach ($w in [System.Windows.Automation.AutomationElement]::RootElement.FindAll([System.Windows.Automation.TreeScope]::Children, $pidCond)) {
                    if ($null -ne $it) { break }
                    try { $it = $w.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $itemCond) } catch { }
                }
            } catch { }
        }

        if ($null -ne $it) {
            # Pattern 1: SelectionItemPattern.Select() (AccessKit maps it to Click action on the option).
            try {
                $selp = $it.GetCurrentPattern([System.Windows.Automation.SelectionItemPattern]::Pattern)
                if ($null -ne $selp) {
                    try { $selp.Select() } catch { }
                    $d1 = (Get-Date).AddSeconds(1.5)
                    while ((Get-Date) -lt $d1) {
                        if ((Get-ComboSelectedText $combo) -eq $itemName) {
                            Close-ComboPopup $combo
                            if ((Get-ComboSelectedText $combo) -eq $itemName) { return }
                            break
                        }
                        Start-Sleep -Milliseconds 100
                    }
                }
            } catch { }

            # Pattern 2: InvokePattern.Invoke() if exposed.
            try {
                $ip = $it.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern)
                if ($null -ne $ip -and (Get-ComboSelectedText $combo) -ne $itemName) {
                    try { $ip.Invoke() } catch { }
                    $d2 = (Get-Date).AddSeconds(1.5)
                    while ((Get-Date) -lt $d2) {
                        if ((Get-ComboSelectedText $combo) -eq $itemName) {
                            Close-ComboPopup $combo
                            if ((Get-ComboSelectedText $combo) -eq $itemName) { return }
                            break
                        }
                        Start-Sleep -Milliseconds 100
                    }
                }
            } catch { }

            # Pattern 3: physical mouse click at option center (GPUI ListItem on_click handler).
            if ((Get-ComboSelectedText $combo) -ne $itemName) {
                try {
                    $r = $it.Current.BoundingRectangle
                    if ($r.Width -gt 0 -and $r.Height -gt 0) {
                        $hwnd = Get-WindowHwndFromElement $it
                        if ($hwnd -ne [IntPtr]::Zero) { [void][Win32Shot]::SetForegroundWindow($hwnd); Start-Sleep -Milliseconds 80 }
                        Invoke-MouseClickAt ([int]($r.X + $r.Width / 2.0)) ([int]($r.Y + $r.Height / 2.0))
                        $d3 = (Get-Date).AddSeconds(2)
                        while ((Get-Date) -lt $d3) {
                            if ((Get-ComboSelectedText $combo) -eq $itemName) {
                                Close-ComboPopup $combo
                                if ((Get-ComboSelectedText $combo) -eq $itemName) { return }
                                break
                            }
                            Start-Sleep -Milliseconds 100
                        }
                    }
                } catch { }
            }
        }

        # Pattern 4 fallback: keyboard Home -> Down * index -> Enter on focused combo.
        if ($targetIndex -ge 0 -and (Get-ComboSelectedText $combo) -ne $itemName) {
            try {
                $isOpen = $false
                if ($null -ne $ec) {
                    try { $isOpen = ($ec.Current.ExpandCollapseState -eq [System.Windows.Automation.ExpandCollapseState]::Expanded) } catch { }
                }
                if (-not $isOpen) {
                    Ensure-ElementInputFocus $combo
                    Start-Sleep -Milliseconds 300
                    if ($null -ne $ec) {
                        try { $isOpen = ($ec.Current.ExpandCollapseState -eq [System.Windows.Automation.ExpandCollapseState]::Expanded) } catch { }
                    }
                    if (-not $isOpen) { [Win32Shot]::PressKey(0x28); Start-Sleep -Milliseconds 300 }
                }
                [Win32Shot]::PressKey(0x24) # Home -> SelectFirst
                for ($k = 0; $k -lt $targetIndex; $k++) { [Win32Shot]::PressKey(0x28) } # Down
                [Win32Shot]::PressKey(0x0D) # Enter -> Confirm
                Start-Sleep -Milliseconds 400
                if ((Get-ComboSelectedText $combo) -eq $itemName) {
                    Close-ComboPopup $combo
                    if ((Get-ComboSelectedText $combo) -eq $itemName) { return }
                }
            } catch { }
        }
        Start-Sleep -Milliseconds 200
    }
    throw "Combo selection did not reach '$itemName' (current: '$(Get-ComboSelectedText $combo)')"
}

function Select-ComboItemByName($combo, [string]$itemName) {
    Select-ComboOption $combo $itemName
}

function Find-ButtonInProcess([uint32]$processId, [string]$name, [int]$timeoutMs = 8000) {
    $pidCond = [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ProcessIdProperty, [int]$processId)
    $btnCond = [System.Windows.Automation.AndCondition]::new(
        [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ControlTypeProperty, [System.Windows.Automation.ControlType]::Button),
        [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::NameProperty, $name)
    )
    $rootBtnCond = [System.Windows.Automation.AndCondition]::new($pidCond, $btnCond)
    $deadline = (Get-Date).AddMilliseconds($timeoutMs)
    while ((Get-Date) -lt $deadline) {
        # Only inspect top-level windows belonging to OUR process id (never scan other apps' trees).
        $wins = [System.Windows.Automation.AutomationElement]::RootElement.FindAll([System.Windows.Automation.TreeScope]::Children, $pidCond)
        foreach ($w in $wins) {
            $el = $w.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $btnCond)
            if ($null -ne $el -and (Test-ElementVisibleObj $el)) { return $el }
        }
        # Also match owned top-level dialogs/popups of this ProcessId via AndCondition(ProcessId, Button, Name).
        $elRoot = [System.Windows.Automation.AutomationElement]::RootElement.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $rootBtnCond)
        if ($null -ne $elRoot -and (Test-ElementVisibleObj $elRoot)) { return $elRoot }
        Start-Sleep -Milliseconds 200
    }
    throw "Button '$name' not found in process $processId within timeout."
}

function Get-TextBlockName($root, [string]$id) {
    $el = Find-OptionalById $root $id
    if ($null -eq $el) { return "" }
    try {
        $nm = [string]$el.Current.Name
        if (-not [string]::IsNullOrEmpty($nm)) { return $nm }
        # Container fallback: aggregate descendant text names when a status/banner wrapper has no own Name.
        if (-not (Test-ElementVisibleObj $el)) { return $nm }
        $textCond = [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ControlTypeProperty, [System.Windows.Automation.ControlType]::Text)
        $names = @($el.FindAll([System.Windows.Automation.TreeScope]::Descendants, $textCond) | ForEach-Object { try { [string]$_.Current.Name } catch { "" } } | Where-Object { -not [string]::IsNullOrEmpty($_) })
        if ($names.Count -gt 0) { return ($names -join " | ") }
        return $nm
    } catch { return "" }
}

function Get-OptionalErrorText($root, [string]$id) {
    $el = Find-OptionalById $root $id
    if ($null -eq $el) { return "" }
    try {
        if ([bool]$el.Current.IsOffscreen) { return "" }
        $r = $el.Current.BoundingRectangle
        if ($r.Width -le 0 -or $r.Height -le 0) { return "" }
        return [string]$el.Current.Name
    } catch { return "" }
}

function Get-MainWindowHandleForPid([uint32]$processId, [bool]$wantVisible = $true) {
    # Primary: UIA top-level windows with ControlType.Window and exact ProcessId (no ClassName dependency).
    try {
        $pidCond = [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ProcessIdProperty, [int]$processId)
        $ctCond = [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ControlTypeProperty, [System.Windows.Automation.ControlType]::Window)
        $both = [System.Windows.Automation.AndCondition]::new($pidCond, $ctCond)
        $wins = [System.Windows.Automation.AutomationElement]::RootElement.FindAll([System.Windows.Automation.TreeScope]::Children, $both)
        $best = [IntPtr]::Zero
        $bestArea = -1.0
        foreach ($w in $wins) {
            try {
                $hw = [IntPtr]$w.Current.NativeWindowHandle
                if ($hw -eq [IntPtr]::Zero) { continue }
                $vis = [bool][Win32Shot]::IsWindowVisible($hw)
                if ($wantVisible -and -not $vis) { continue }
                $r = $w.Current.BoundingRectangle
                $area = [Math]::Max(0.0, $r.Width) * [Math]::Max(0.0, $r.Height)
                if ($area -gt $bestArea) { $bestArea = $area; $best = $hw }
            } catch { }
        }
        if ($best -ne [IntPtr]::Zero) { return $best }
    } catch { }

    # Fallback: Win32 top-level HWNDs for exact ProcessId (also finds hidden windows).
    $handles = [Win32Shot]::GetAllTopLevelWindowsForPid($processId)
    $best = [IntPtr]::Zero
    $bestArea = -1.0
    foreach ($h in $handles) {
        try {
            $cls = [Win32Shot]::GetClassNameOf($h)
            if ($cls -eq "IME" -or $cls -eq "MSCTFIME UI" -or $cls -eq "#32768" -or $cls -eq "OleMainThreadWndClass" -or $cls -like "*Popup*") { continue }
            $vis = [bool][Win32Shot]::IsWindowVisible($h)
            if ($wantVisible -and -not $vis) { continue }
            $r = New-Object Win32Shot+RECT
            if (-not [Win32Shot]::GetWindowRect($h, [ref]$r)) { continue }
            $w = $r.Right - $r.Left; $ht = $r.Bottom - $r.Top
            if ($w -lt 300 -or $ht -lt 200) { continue }
            $area = [double]$w * [double]$ht
            if ($area -gt $bestArea) { $bestArea = $area; $best = $h }
        } catch { }
    }
    return $best
}

function Close-ProcessMainWindowNoKill($p, [IntPtr]$hwnd = [IntPtr]::Zero) {
    if ($null -eq $p) { return }
    $sent = $false
    try { $sent = [bool]$p.CloseMainWindow() } catch { $sent = $false }
    if (-not $sent) {
        if ($hwnd -eq [IntPtr]::Zero) {
            $hwnd = Get-MainWindowHandleForPid ([uint32]$p.Id) $true
            if ($hwnd -eq [IntPtr]::Zero) { $hwnd = Get-MainWindowHandleForPid ([uint32]$p.Id) $false }
        }
        if ($hwnd -ne [IntPtr]::Zero) {
            try { [void][Win32Shot]::PostMessageW($hwnd, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) } catch { } # WM_CLOSE
        }
    }
}

function Get-UiTextAggregate([System.Windows.Automation.AutomationElement]$root) {
    if ($null -eq $root) { return "" }
    $parts = New-Object System.Collections.Generic.List[string]
    # Read Name (never Edit/ComboBox typed values) from text/button/status/item nodes, mirroring WinUI ControlType.Text aggregation.
    $types = @(
        [System.Windows.Automation.ControlType]::Text,
        [System.Windows.Automation.ControlType]::Button,
        [System.Windows.Automation.ControlType]::StatusBar,
        [System.Windows.Automation.ControlType]::ListItem,
        [System.Windows.Automation.ControlType]::MenuItem
    )
    $conds = @()
    foreach ($ct in $types) { $conds += [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ControlTypeProperty, $ct) }
    $textishCond = [System.Windows.Automation.OrCondition]::new($conds[0], [System.Windows.Automation.OrCondition]::new($conds[1], [System.Windows.Automation.OrCondition]::new($conds[2], [System.Windows.Automation.OrCondition]::new($conds[3], $conds[4]))))

    $addFrom = {
        param($r)
        if ($null -eq $r) { return }
        try {
            $els = $r.FindAll([System.Windows.Automation.TreeScope]::Descendants, $textishCond)
            foreach ($e in $els) {
                try {
                    if ([bool]$e.Current.IsOffscreen) { continue }
                    if ([bool]$e.Current.IsPassword) { continue }
                    $nm = [string]$e.Current.Name
                    if (-not [string]::IsNullOrEmpty($nm)) { $parts.Add($nm) }
                } catch { }
            }
        } catch { }
    }
    & $addFrom $root
    # Include other visible top-level windows of the same test PID (e.g. dialog hosted in own HWND).
    try {
        $pidVal = [int]$root.Current.ProcessId
        if ($pidVal -gt 0) {
            $rootHwnd = [IntPtr]$root.Current.NativeWindowHandle
            $pidCond = [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ProcessIdProperty, $pidVal)
            foreach ($w in [System.Windows.Automation.AutomationElement]::RootElement.FindAll([System.Windows.Automation.TreeScope]::Children, $pidCond)) {
                try {
                    if ($rootHwnd -ne [IntPtr]::Zero -and [IntPtr]$w.Current.NativeWindowHandle -eq $rootHwnd) { continue }
                    & $addFrom $w
                } catch { }
            }
        }
    } catch { }
    return (@($parts) -join " | ")
}

function Export-UiaFailureDump([int[]]$ProcessIds = @(), [string]$Tag = "error") {
    # Strictly read-only UIA diagnostic export: never invokes, clicks, focuses, or changes any window.
    try {
        if (-not (Test-Path -LiteralPath $OutputDir)) { New-Item -ItemType Directory -Path $OutputDir -Force -ErrorAction SilentlyContinue | Out-Null }
        $stamp = Get-Date -Format "yyyyMMdd-HHmmss-fff"
        $safeTag = ($Tag -replace '[^A-Za-z0-9_-]', '_')
        $outFile = Join-Path $OutputDir ("uia-dump-" + $safeTag + "-" + $stamp + ".txt")
        $lines = New-Object System.Collections.Generic.List[string]
        $lines.Add("UIA diagnostic dump " + (Get-Date -Format "o") + " (read-only, max 300 elements per window; labels only, never input values)")

        foreach ($pidVal in @($ProcessIds | Sort-Object -Unique)) {
            if ($null -eq $pidVal -or $pidVal -le 0) { continue }
            $handles = New-Object System.Collections.Generic.List[IntPtr]
            $seen = @{}
            try {
                $pidCond = [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ProcessIdProperty, $pidVal)
                foreach ($w in [System.Windows.Automation.AutomationElement]::RootElement.FindAll([System.Windows.Automation.TreeScope]::Children, $pidCond)) {
                    try {
                        $hw = [IntPtr]$w.Current.NativeWindowHandle
                        $key = $hw.ToInt64().ToString()
                        if ($hw -ne [IntPtr]::Zero -and -not $seen.ContainsKey($key)) { $seen[$key] = $true; $handles.Add($hw) }
                    } catch { }
                }
            } catch { }
            try {
                foreach ($h in [Win32Shot]::GetAllTopLevelWindowsForPid([uint32]$pidVal)) {
                    $key = $h.ToInt64().ToString()
                    if (-not $seen.ContainsKey($key)) { $seen[$key] = $true; $handles.Add($h) }
                }
            } catch { }

            if ($handles.Count -eq 0) { $lines.Add("No top-level windows found for PID=$pidVal"); continue }
            foreach ($h in $handles) {
                try {
                    $vis = [Win32Shot]::IsWindowVisible($h)
                    $cls = [Win32Shot]::GetClassNameOf($h)
                    $lines.Add(("=== PID={0} HWND=0x{1:X} IsWindowVisible={2} ClassName={3} ===" -f $pidVal, $h.ToInt64(), $vis, $cls))
                    $rootEl = [System.Windows.Automation.AutomationElement]::FromHandle($h)
                    if ($null -eq $rootEl) { $lines.Add("<no UIA element from handle>"); continue }
                    $els = @($rootEl) + @($rootEl.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition))
                    $count = [Math]::Min(300, $els.Count)
                    for ($i = 0; $i -lt $count; $i++) {
                        try {
                            $e = $els[$i]
                            $aid = [string]$e.Current.AutomationId
                            $nm = ([string]$e.Current.Name) -replace '[\r\n]+', ' '
                            $ct = [string]$e.Current.ControlType.ProgrammaticName
                            $off = [bool]$e.Current.IsOffscreen
                            $en = [bool]$e.Current.IsEnabled
                            $r = $e.Current.BoundingRectangle
                            $lines.Add(("[{0}] AutomationId={1} | Name={2} | ControlType={3} | IsOffscreen={4} | IsEnabled={5} | Rect={6},{7},{8},{9}" -f $i, $aid, $nm, $ct, $off, $en, $r.X, $r.Y, $r.Width, $r.Height))
                        } catch {
                            $lines.Add("[$i] <element read error>")
                        }
                    }
                } catch {
                    $lines.Add("<window UIA read failed for PID=$pidVal>")
                }
            }
        }
        [System.IO.File]::WriteAllLines($outFile, [string[]]$lines.ToArray(), (New-Object System.Text.UTF8Encoding($false)))
        return $outFile
    } catch {
        return $null
    }
}


function Get-AllTextUnder([System.Windows.Automation.AutomationElement]$root) {
    return (Get-UiTextAggregate $root)
}

function Get-RealRunFingerprint {
    $subKey = "Software\Microsoft\Windows\CurrentVersion\Run"
    $base = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($subKey, $false)
    if ($null -eq $base) { return @("<MISSING_RUN_KEY>") }
    try {
        $names = @($base.GetValueNames() | Sort-Object)
        $items = foreach ($n in $names) {
            $kind = [int]$base.GetValueKind($n)
            $raw = $base.GetValue($n, "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
            $bytes = [System.Text.Encoding]::UTF8.GetBytes("$kind|$($n.ToUpperInvariant())|$raw")
            $sha = [System.Security.Cryptography.SHA256]::HashData($bytes)
            "$n=" + [Convert]::ToHexString($sha)
        }
        if (@($items).Count -eq 0) { return @("<EMPTY_RUN_KEY>") }
        return @($items)
    } finally { $base.Dispose() }
}

function Save-WindowShot([IntPtr]$hwnd, [uint32]$processId, [string]$outFile, [int]$widthPx = 0, [int]$heightPx = 0) {
    [Win32Shot]::ShowWindow($hwnd, 9) | Out-Null
    # Move our own window to top-left of work area (never moves any other window).
    [Win32Shot]::MoveWindow($hwnd, 40, 40, [Math]::Max(380, $(if ($widthPx -gt 0) { $widthPx } else { 960 })), [Math]::Max(640, $(if ($heightPx -gt 0) { $heightPx } else { 660 })), $true) | Out-Null
    Start-Sleep -Milliseconds 800
    $r = New-Object Win32Shot+RECT
    [Win32Shot]::GetWindowRect($hwnd, [ref]$r) | Out-Null
    $w = $r.Right - $r.Left
    $h = $r.Bottom - $r.Top

    # Method 1: PrintWindow renders only our HWND regardless of Z-order.
    $bmp = New-Object System.Drawing.Bitmap($w, $h)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $hdc = $g.GetHdc()
    $ok = $false
    try {
        $ok = [Win32Shot]::PrintWindow($hwnd, $hdc, 2)
        $g.ReleaseHdc($hdc)
        if ($ok) {
            $nonBlack = 0
            for ($x = 20; $x -lt $w - 20; $x += [Math]::Max(20, [int]($w / 20))) {
                for ($y = 20; $y -lt $h - 20; $y += [Math]::Max(20, [int]($h / 20))) {
                    if ($bmp.GetPixel($x, $y).R -gt 12 -or $bmp.GetPixel($x, $y).G -gt 12) { $nonBlack++ }
                }
            }
            if ($nonBlack -lt 20) { $ok = $false }
        }
    } finally { $g.Dispose() }

    # Method 2 (fallback): temporarily set ONLY our window TOPMOST and verify center pixel belongs to our PID.
    if (-not $ok) {
        if ($bmp) { $bmp.Dispose() }
        $HWND_TOPMOST = [IntPtr]::new(-1)
        $HWND_NOTOPMOST = [IntPtr]::new(-2)
        try {
            [Win32Shot]::SetWindowPos($hwnd, $HWND_TOPMOST, $r.Left, $r.Top, $w, $h, 0x0040) | Out-Null
            [Win32Shot]::SetForegroundWindow($hwnd) | Out-Null
            Start-Sleep -Milliseconds 1200
            if (-not [Win32Shot]::BelongsToProcessAtCenter($hwnd, $processId)) {
                throw "Refusing screen capture: window at our center is not owned by our test PID."
            }
            $bmp = New-Object System.Drawing.Bitmap($w, $h)
            $g2 = [System.Drawing.Graphics]::FromImage($bmp)
            try { $g2.CopyFromScreen($r.Left, $r.Top, 0, 0, (New-Object System.Drawing.Size($w, $h))) } finally { $g2.Dispose() }
        } finally {
            [Win32Shot]::SetWindowPos($hwnd, $HWND_NOTOPMOST, $r.Left, $r.Top, $w, $h, 0x0040) | Out-Null
        }
    }
    try { $bmp.Save($outFile, [System.Drawing.Imaging.ImageFormat]::Png) } finally { $bmp.Dispose() }
    return "$w x $h (printWindowOk=$ok)"
}

$prodDefaultDirPath = Join-Path ([Environment]::GetFolderPath([Environment+SpecialFolder]::LocalApplicationData)) "ProxyEnv2"

$summary = [ordered]@{
    exePath = $ExePath
    isolatedEnvSubKey = "HKCU\Software\ProxyEnv2.IsolatedTests\UiVerification.<guid>\Environment"
    observations = [ordered]@{}
    checks = [ordered]@{}
    screenshots = @()
}

$realEnvBefore = Get-RealHkcuFingerprint
$realRunBefore = Get-RealRunFingerprint
$guid = [Guid]::NewGuid().ToString("N")
$rootKeyPath = "Software\ProxyEnv2.IsolatedTests\UiVerification.$guid"
$envSubKey = "$rootKeyPath\Environment"
$summary.isolatedEnvSubKey = "HKCU\$envSubKey"
$isoDataRoot = Join-Path ([System.IO.Path]::GetTempPath()) "ProxyEnv2.IsolatedTests"
$dataDir = Join-Path $isoDataRoot ("UiRun-" + $guid)
New-Item -ItemType Directory -Path $OutputDir -Force | Out-Null

$seedPassword = "SeedSecret_Pass_7788"
$seedUrl = "http://SeedUser_9911:$seedPassword@seed-external.invalid:3128"

$key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($envSubKey, $true)
$key.SetValue("HTTP_PROXY", $seedUrl, [Microsoft.Win32.RegistryValueKind]::String)
$key.SetValue("NO_PROXY", "localhost", [Microsoft.Win32.RegistryValueKind]::String)
$key.Dispose()

$procs = @()
function Start-CustomEnvApp([string]$dataDirVal, [string]$keyVal) {
    $psi = [System.Diagnostics.ProcessStartInfo]::new($ExePath)
    $psi.UseShellExecute = $false
    $null = $psi.Environment.Remove("PROXYENV2_DATA_DIR")
    $null = $psi.Environment.Remove("PROXYENV2_ENV_KEY")
    $null = $psi.Environment.Remove("PROXYENV2_VERIFY_TRAY")
    if (-not [string]::IsNullOrEmpty($dataDirVal)) { $psi.Environment["PROXYENV2_DATA_DIR"] = $dataDirVal }
    if (-not [string]::IsNullOrEmpty($keyVal)) { $psi.Environment["PROXYENV2_ENV_KEY"] = $keyVal }
    $p = [System.Diagnostics.Process]::Start($psi)
    $script:procs += $p
    $deadline = (Get-Date).AddSeconds(45)
    while ((Get-Date) -lt $deadline) {
        $p.Refresh()
        if ($p.HasExited) { throw "Custom-env app exited prematurely (code $($p.ExitCode))" }
        if ((Get-MainWindowHandleForPid ([uint32]$p.Id) $true) -ne [IntPtr]::Zero) {
            Start-Sleep -Milliseconds 3000
            $p.Refresh()
            if (-not $p.HasExited -and (Get-MainWindowHandleForPid ([uint32]$p.Id) $true) -ne [IntPtr]::Zero) { return $p }
        }
        Start-Sleep -Milliseconds 300
    }
    throw "Timed out waiting for custom-env MainWindowHandle"
}

function Start-IsolatedApp {
    $psi = [System.Diagnostics.ProcessStartInfo]::new($ExePath)
    $psi.UseShellExecute = $false
    $null = $psi.Environment.Remove("PROXYENV2_LOOPBACK_TEST_FILE")
    $psi.Environment["PROXYENV2_DATA_DIR"] = $dataDir
    $psi.Environment["PROXYENV2_ENV_KEY"] = $envSubKey
    $null = $psi.Environment.Remove("PROXYENV2_VERIFY_TRAY")
    $p = [System.Diagnostics.Process]::Start($psi)
    $script:procs += $p
    $deadline = (Get-Date).AddSeconds(45)
    while ((Get-Date) -lt $deadline) {
        $p.Refresh()
        if ($p.HasExited) { throw "Isolated app exited prematurely (code $($p.ExitCode))" }
        if ((Get-MainWindowHandleForPid ([uint32]$p.Id) $true) -ne [IntPtr]::Zero) {
            Start-Sleep -Milliseconds 3500
            $p.Refresh()
            if (-not $p.HasExited -and (Get-MainWindowHandleForPid ([uint32]$p.Id) $true) -ne [IntPtr]::Zero) { return $p }
        }
        Start-Sleep -Milliseconds 400
    }
    throw "Timed out waiting for MainWindowHandle"
}

function Stop-IsolatedApp($p) {
    if ($null -ne $p -and -not $p.HasExited) {
        Close-ProcessMainWindowNoKill $p
        if (-not $p.WaitForExit(8000)) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue; $null = $p.WaitForExit(5000) }
        $p.Refresh()
    }
}

try {
    # --- Launch 1: startup read-only proof ---
    $p1 = Start-IsolatedApp
    $p1.Refresh()
    $hwnd1 = Get-MainWindowHandleForPid ([uint32]$p1.Id) $true
    if ($hwnd1 -eq [IntPtr]::Zero) { $hwnd1 = $p1.MainWindowHandle }
    $root1 = [System.Windows.Automation.AutomationElement]::FromHandle($hwnd1)

    $k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($envSubKey, $false)
    $envHttpAfterStartup = $k.GetValue("HTTP_PROXY")
    $envNoProxyAfterStartup = $k.GetValue("NO_PROXY")
    $k.Dispose()

    $filesInDataDir = @(Get-ChildItem $dataDir -ErrorAction SilentlyContinue).Count
    $summary.checks["startupNoEnvWrite"] = ($envHttpAfterStartup -eq $seedUrl -and $envNoProxyAfterStartup -eq "localhost")
    $summary.checks["startupNoFilesCreated"] = ($filesInDataDir -eq 0)
    $summary.checks["startupDidNotCreateDataDir"] = (-not (Test-Path $dataDir))

    $portEl1 = Find-ById $root1 "Port"
    $initialPort = Get-TextValue $portEl1
    $summary.checks["draftUsesDefaultConfigNotExternalPort"] = ($initialPort -eq "7890")

    # 640 DIP minimum window height rule still enforced on the real window.
    $scale = [Win32Shot]::GetDpiForWindow($hwnd1) / 96.0
    # C# MainWindow.xaml.cs SetMinimumSize (L149-151): Math.Min(workArea.Height, (int)Math.Ceiling(640 * scale))
    $workAreaHeightPx = [System.Windows.Forms.Screen]::FromHandle($hwnd1).WorkingArea.Height
    $expectedMinPx = [Math]::Min($workAreaHeightPx, [int][Math]::Ceiling(640 * $scale))
    $r0 = New-Object Win32Shot+RECT
    [Win32Shot]::GetWindowRect($hwnd1, [ref]$r0) | Out-Null
    [Win32Shot]::MoveWindow($hwnd1, $r0.Left, $r0.Top, ($r0.Right - $r0.Left), 300, $true) | Out-Null
    Start-Sleep -Milliseconds 500
    $rMin = New-Object Win32Shot+RECT
    [Win32Shot]::GetWindowRect($hwnd1, [ref]$rMin) | Out-Null
    $minHeightPx = $rMin.Bottom - $rMin.Top
    $summary.observations["minHeightScale"] = $scale
    $summary.observations["minHeightWorkAreaPx"] = $workAreaHeightPx
    $summary.observations["minHeightExpectedPx"] = $expectedMinPx
    $summary.observations["minHeightActualPx"] = $minHeightPx
    $summary.checks["minimumWindowHeight640DipEnforced"] = (($minHeightPx -ge ($expectedMinPx - 2)) -and ($minHeightPx -le ($expectedMinPx + 2)) -and ($minHeightPx -gt 300))

    $shot1 = Join-Path $OutputDir "01-startup-readonly.png"
    $size1 = Save-WindowShot $hwnd1 ([uint32]$p1.Id) $shot1
    $summary.screenshots += $shot1

    # --- Draft edit does NOT write env until Apply; Discard restores ---
    Set-TextValue $portEl1 "6555"
    Start-Sleep -Milliseconds 500
    $k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($envSubKey, $false)
    $afterDraftEdit = $k.GetValue("HTTP_PROXY")
    $k.Dispose()
    $summary.checks["draftEditWithoutApplyWritesNothing"] = ($afterDraftEdit -eq $seedUrl)

    Invoke-Button (Find-ById $root1 "Discard")
    Start-Sleep -Milliseconds 600
    $summary.checks["discardRestoresSavedDraft"] = ((Get-TextValue (Find-ById $root1 "Port")) -eq "7890")

    # --- Real auth input + Apply ---
    Ensure-ElementExpanded $root1 "AuthPanel" "Auth"
    Start-Sleep -Milliseconds 900
    Set-ToggleOn (Find-ById $root1 "Auth")
    Start-Sleep -Milliseconds 400
    $uiUser = "uiuser@name"
    $uiPass = "UIPass_中文:@1"
    Set-TextValue (Find-ById $root1 "Username") $uiUser
    Set-PasswordValue (Find-ById $root1 "Password") $uiPass
    Set-TextValue (Find-ById $root1 "Port") "8080"
    Start-Sleep -Milliseconds 500
    Invoke-Button (Find-ById $root1 "Apply")
    Start-Sleep -Milliseconds 2000

    $expectedAuth = [Uri]::EscapeDataString($uiUser) + ":" + [Uri]::EscapeDataString($uiPass) + "@"
    $expectedHttp = "http://$expectedAuth" + "127.0.0.1:8080"
    $expectedSocks = "socks5h://$expectedAuth" + "127.0.0.1:8080"

    $k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($envSubKey, $false)
    $gotHttp = $k.GetValue("HTTP_PROXY")
    $gotHttps = $k.GetValue("HTTPS_PROXY")
    $gotAll = $k.GetValue("ALL_PROXY")
    $gotNoProxy = $k.GetValue("NO_PROXY")
    $k.Dispose()

    $summary.checks["uiApplyWritesEncodedAuthToIsolatedKey"] = ($gotHttp -eq $expectedHttp -and $gotHttps -eq $expectedHttp -and $gotAll -eq $expectedSocks)
    $summary.checks["uiApplyWritesNoProxy"] = ($gotNoProxy -eq "localhost,127.0.0.1")

    $cfgPath = Join-Path $dataDir "config.json"
    $statePath = Join-Path $dataDir "state.json"
    $cfgRaw = Get-Content $cfgPath -Raw -Encoding UTF8
    $stateRaw = Get-Content $statePath -Raw -Encoding UTF8
    $summary.checks["uiConfigAndStatePersisted"] = ($cfgRaw.Length -gt 0 -and $stateRaw.Length -gt 0)
    $summary.checks["noPlaintextSecretInConfigOrStateFiles"] = (
        -not $cfgRaw.Contains("UIPass") -and -not $cfgRaw.Contains($uiUser) -and -not $cfgRaw.Contains([Uri]::EscapeDataString($uiPass)) -and
        -not $stateRaw.Contains("UIPass") -and -not $stateRaw.Contains($seedPassword) -and -not $stateRaw.Contains("SeedUser_9911")
    )

    $wa = [System.Windows.Forms.Screen]::FromHandle($hwnd1).WorkingArea
    $targetW = [Math]::Min(1120, $wa.Width - 40)
    $targetH = [Math]::Min(1020, $wa.Height - 40)
    $shot2 = Join-Path $OutputDir "02-applied-auth-and-current.png"
    $size2 = Save-WindowShot $hwnd1 ([uint32]$p1.Id) $shot2 $targetW $targetH
    $summary.screenshots += $shot2

    # Close and relaunch (restart persistence check)
    Stop-IsolatedApp $p1
    $summary.checks["appClosedCleanly"] = $p1.HasExited

    $p2 = Start-IsolatedApp
    $p2.Refresh()
    $hwnd2 = Get-MainWindowHandleForPid ([uint32]$p2.Id) $true
    if ($hwnd2 -eq [IntPtr]::Zero) { $hwnd2 = $p2.MainWindowHandle }
    $root2 = [System.Windows.Automation.AutomationElement]::FromHandle($hwnd2)

    $restoredPort = Get-TextValue (Find-ById $root2 "Port")
    $restoredUser = Get-TextValue (Find-ById $root2 "Username")
    $restoredPass = Get-TextValue (Find-ById $root2 "Password")
    $authToggleState = $null
    $authReadDeadline = (Get-Date).AddSeconds(3)
    while ((Get-Date) -lt $authReadDeadline) {
        $authElCur = Find-OptionalById $root2 "Auth"
        if ($null -ne $authElCur -and (Test-ElementVisibleObj $authElCur)) {
            $stCur = Get-ToggleState $authElCur
            if ($null -ne $stCur) { $authToggleState = $stCur; break }
        }
        Start-Sleep -Milliseconds 100
    }
    if ($null -eq $authToggleState) { $authToggleState = Get-ToggleState (Find-ById $root2 "Auth") }

    $k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($envSubKey, $false)
    $envHttpAfterRestart = $k.GetValue("HTTP_PROXY")
    $k.Dispose()

    $summary.checks["restartRestoresSavedFields"] = (
        $restoredPort -eq "8080" -and $restoredUser -eq $uiUser -and
        $authToggleState -eq [System.Windows.Automation.ToggleState]::On
    )
    $summary.checks["restartStartupNoEnvWrites"] = ($envHttpAfterRestart -eq $expectedHttp)

    $shot3 = Join-Path $OutputDir "03-restart-restored.png"
    $size3 = Save-WindowShot $hwnd2 ([uint32]$p2.Id) $shot3 $targetW $targetH
    $summary.screenshots += $shot3

    # Functional proof exact password was restored (not just dots): change port, Apply, read isolated env URL.
    Set-TextValue (Find-ById $root2 "Port") "8090"
    Start-Sleep -Milliseconds 300
    Invoke-Button (Find-ById $root2 "Apply")
    Start-Sleep -Milliseconds 1500
    $expectedHttp2 = "http://$expectedAuth" + "127.0.0.1:8090"
    $k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($envSubKey, $false)
    $reAppliedHttp = $k.GetValue("HTTP_PROXY")
    $k.Dispose()
    $summary.checks["restartReappliedExactDecryptedPassword"] = ($reAppliedHttp -eq $expectedHttp2)

    # --- Two real windows on same isolated dir/key: B edit -> A apply -> B refresh -> B Apply rejected -> B reload ---
    $p3 = Start-IsolatedApp
    $p3.Refresh()
    $hwnd3 = Get-MainWindowHandleForPid ([uint32]$p3.Id) $true
    if ($hwnd3 -eq [IntPtr]::Zero) { $hwnd3 = $p3.MainWindowHandle }
    $root3 = [System.Windows.Automation.AutomationElement]::FromHandle($hwnd3)
    [Win32Shot]::MoveWindow($hwnd3, 600, 60, 960, 660, $true) | Out-Null

    Set-TextValue (Find-ById $root2 "Port") "8123"   # B's unsaved draft
    Set-TextValue (Find-ById $root3 "Port") "8456"   # A's draft
    Start-Sleep -Milliseconds 400
    Invoke-Button (Find-ById $root3 "Apply")         # A commits
    Start-Sleep -Milliseconds 1500

    Invoke-Button (Find-ById $root2 "RefreshCurrent") # B refreshes view/preview (must not adopt baseline)
    Start-Sleep -Milliseconds 400
    Invoke-Button (Find-ById $root2 "Apply")         # B tries Apply -> must be refused by revision check

    $reloadBtn = Find-ButtonInProcess ([uint32]$p2.Id) "重新加载" 8000
    Start-Sleep -Milliseconds 400
    $allTextDuringDialog = Get-AllTextUnder ([System.Windows.Automation.AutomationElement]::FromHandle($hwnd2))
    $k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($envSubKey, $false)
    $httpWhileRejected = $k.GetValue("HTTP_PROXY")
    $k.Dispose()
    $summary.checks["twoWindowStaleBApplyRejectedAndDialogShown"] = ($allTextDuringDialog.Contains("其他实例已修改状态") -and $httpWhileRejected -eq ("http://$expectedAuth" + "127.0.0.1:8456"))

    Invoke-Button $reloadBtn                          # B explicitly clicks Reload
    Start-Sleep -Milliseconds 1000
    $bPortAfterReload = Get-TextValue (Find-ById $root2 "Port")
    $summary.checks["twoWindowExplicitReloadAdoptsLatestSaved"] = ($bPortAfterReload -eq "8456")

    Set-TextValue (Find-ById $root2 "Port") "8123"
    Start-Sleep -Milliseconds 300
    Invoke-Button (Find-ById $root2 "Apply")
    Start-Sleep -Milliseconds 1500
    $k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($envSubKey, $false)
    $httpAfterBReloadApply = $k.GetValue("HTTP_PROXY")
    $k.Dispose()
    $summary.checks["twoWindowBCanApplyAfterReload"] = ($httpAfterBReloadApply -eq ("http://$expectedAuth" + "127.0.0.1:8123"))
    Stop-IsolatedApp $p3

    # --- External-only conflict when draft NOT dirty: Apply enabled, dialog cancel preserves external value ---
    # Draft already equals saved config right after B's successful Apply above (Discard intentionally disabled).
    $summary.checks["draftCleanAfterApplyForConflictTest"] = ((Get-TextValue (Find-ById $root2 "Port")) -eq "8123")
    $extPass = "ExternalSecret_5544"
    $extUrl = "http://UiExtUser_778899:$extPass@changed.external.invalid:7777"
    $k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($envSubKey, $true)
    $k.SetValue("HTTPS_PROXY", $extUrl, [Microsoft.Win32.RegistryValueKind]::String)
    $k.Dispose()

    Invoke-Button (Find-ById $root2 "RefreshCurrent")
    Start-Sleep -Milliseconds 1200
    $applyEl = Find-ById $root2 "Apply"
    $applyEnabledForExternalOnly = [bool]$applyEl.Current.IsEnabled
    $discardDisabledMeansClean = -not [bool](Find-ById $root2 "Discard").Current.IsEnabled
    $summary.checks["externalOnlyConflictApplyEnabledWhenDraftClean"] = ($applyEnabledForExternalOnly -and $discardDisabledMeansClean)

    Invoke-Button $applyEl
    $cancelBtn = Find-ButtonInProcess ([uint32]$p2.Id) "取消" 8000
    Start-Sleep -Milliseconds 400
    $allTextConflictDialog = Get-AllTextUnder $root2
    $summary.checks["externalConflictDialogShownWithChoices"] = ($allTextConflictDialog.Contains("保留外部值") -or ($allTextConflictDialog.Contains("外部修改")))
    Invoke-Button $cancelBtn
    Start-Sleep -Milliseconds 1000

    $allText = Get-AllTextUnder $root2
    $summary.checks["externalValueMaskedInRealWindowText"] = ($allText.Contains("changed.external.invalid:7777") -and $allText.Contains("••••") -and -not $allText.Contains($extPass) -and -not $allText.Contains("UiExtUser_778899"))
    $summary.checks["externalConflictBannerShown"] = ($allText.Contains("HTTPS_PROXY") -and $allText.Contains("外部修改"))

    $k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($envSubKey, $false)
    $extAfterRefresh = $k.GetValue("HTTPS_PROXY")
    $k.Dispose()
    $summary.checks["conflictCancelAndRefreshNeverOverwriteExternalValue"] = ($extAfterRefresh -eq $extUrl -and $extAfterRefresh -ne ("http://$expectedAuth" + "127.0.0.1:8123"))

    $shot4 = Join-Path $OutputDir "04-external-change-masked-warning.png"
    $size4 = Save-WindowShot $hwnd2 ([uint32]$p2.Id) $shot4 $targetW $targetH
    $summary.screenshots += $shot4

    # --- Item 2 real window token binding: dialog shows HTTPS conflict -> mid-dialog HTTP external change -> confirm Overwrite refused & re-prompts ---
    Invoke-Button (Find-ById $root2 "Apply")
    $overwriteBtn1 = Find-ButtonInProcess ([uint32]$p2.Id) "覆盖外部修改" 8000
    Start-Sleep -Milliseconds 300

    $midDialogExtHttp = "http://MidDialogHttpExt.invalid:6666"
    $k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($envSubKey, $true)
    $k.SetValue("HTTP_PROXY", $midDialogExtHttp, [Microsoft.Win32.RegistryValueKind]::String)
    $k.Dispose()

    Invoke-Button $overwriteBtn1   # confirms stale dialog (originally listed HTTPS only)
    Start-Sleep -Milliseconds 1500

    $k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($envSubKey, $false)
    $httpAfterStaleConfirm = $k.GetValue("HTTP_PROXY")
    $httpsAfterStaleConfirm = $k.GetValue("HTTPS_PROXY")
    $k.Dispose()
    $allTextRePrompt = Get-AllTextUnder ([System.Windows.Automation.AutomationElement]::FromHandle($hwnd2))
    $summary.checks["uiStaleConflictConfirmRefusedAndReprompted"] = ($allTextRePrompt.Contains("已变化") -and $allTextRePrompt.Contains("HTTP_PROXY"))
    $summary.checks["uiUnconfirmedHttpValueNotOverwrittenByStaleDialog"] = ($httpAfterStaleConfirm -eq $midDialogExtHttp -and $httpsAfterStaleConfirm -eq $extUrl)

    $cancelReprompt = Find-ButtonInProcess ([uint32]$p2.Id) "取消" 8000
    Invoke-Button $cancelReprompt
    Start-Sleep -Milliseconds 800
    $k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($envSubKey, $false)
    $httpAfterCancelReprompt = $k.GetValue("HTTP_PROXY")
    $k.Dispose()
    $summary.checks["uiRepromptCancelKeepsAllExternalValues"] = ($httpAfterCancelReprompt -eq $midDialogExtHttp)

    Stop-IsolatedApp $p2

    # --- Item 1 real window lockout on misconfigured env vars (4 cases) ---
    $badDirOnly = Join-Path $isoDataRoot "BadOnlyDir-$guid"
    $badDirExplicitEnv = Join-Path $isoDataRoot "BadExplicitEnv-$guid"
    $prodDefaultDir = $prodDefaultDirPath
    $prodExistedBefore = Test-Path $prodDefaultDir

    $outsideRootDir = Join-Path ([System.IO.Path]::GetTempPath()) "ProxyEnv2OutsideRoot-$guid"
    $misconfigs = @(
        @{ Name = "onlyDataDir"; Dir = $badDirOnly; Key = $null },
        @{ Name = "onlyKey"; Dir = $null; Key = "Software\ProxyEnv2.IsolatedTests\LockCheck\Environment" },
        @{ Name = "explicitEnvironment"; Dir = $badDirExplicitEnv; Key = "Environment" },
        @{ Name = "outsideDedicatedRoot"; Dir = $outsideRootDir; Key = "Software\ProxyEnv2.IsolatedTests\LockCheck\Environment" }
    )
    foreach ($mc in $misconfigs) {
        $pm = Start-CustomEnvApp $mc.Dir $mc.Key
        $pmHwnd = Get-MainWindowHandleForPid ([uint32]$pm.Id) $true
        if ($pmHwnd -eq [IntPtr]::Zero) { $pmHwnd = $pm.MainWindowHandle }
        $rm = [System.Windows.Automation.AutomationElement]::FromHandle($pmHwnd)
        $txt = Get-AllTextUnder $rm
        $badge = (Find-ById $rm "ModeBadge").Current.Name
        $applyDisabled = -not [bool](Find-ById $rm "Apply").Current.IsEnabled
        $summary.checks["misconfig_$($mc.Name)_lockedUiAndApplyDisabled"] = (
            $badge -eq "参数错误 · 已锁定" -and $applyDisabled -and $txt.Contains("锁定") -and
            ([string]::IsNullOrEmpty($mc.Dir) -or -not (Test-Path $mc.Dir))
        )
        Stop-IsolatedApp $pm
    }
    $summary.checks["misconfigProdDataDirNeverCreatedOrPolluted"] = (
        (Test-Path $prodDefaultDir) -eq $prodExistedBefore -and -not (Test-Path $badDirOnly) -and
        -not (Test-Path $badDirExplicitEnv) -and -not (Test-Path $outsideRootDir)
    )
} catch {
    $dumpPids = @($procs | ForEach-Object { try { [int]$_.Id } catch { } })
    $dumpPath = Export-UiaFailureDump -ProcessIds $dumpPids -Tag "isolated-error"
    if ($dumpPath) { $summary["uiaDump"] = $dumpPath }
    throw
}
finally {
    foreach ($p in $procs) { Stop-IsolatedApp $p }
    try { [Microsoft.Win32.Registry]::CurrentUser.DeleteSubKeyTree($rootKeyPath, $false) } catch { }
    # Never delete shared parent Software\ProxyEnv2.IsolatedTests even if empty (concurrent isolated tests may use it).
    if (Test-Path $dataDir) { Remove-Item $dataDir -Recurse -Force -ErrorAction SilentlyContinue }
    # Never delete shared parent <TEMP>\ProxyEnv2.IsolatedTests directory even if empty.
    $realEnvAfter = Get-RealHkcuFingerprint
    $summary.checks["isolatedTestKeyRemoved"] = ($null -eq [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($rootKeyPath, $false))
    $summary.checks["realHkcuEnvironmentUnchanged"] = (($realEnvBefore -join "`n") -eq ($realEnvAfter -join "`n"))
    $realRunAfter = Get-RealRunFingerprint
    $summary.checks["realHkcuRunUnchanged"] = (($realRunBefore -join "`n") -eq ($realRunAfter -join "`n"))
    $summary.realHkcuValueCount = $realEnvBefore.Count
    $summary | ConvertTo-Json -Depth 4 | Set-Content (Join-Path $OutputDir "summary.json") -Encoding UTF8
}

$summary | ConvertTo-Json -Depth 4
$failed = @($summary.checks.GetEnumerator() | Where-Object { $_.Value -ne $true })
if ($failed.Count -gt 0) {
    throw ("UI verification checks failed: " + (($failed | ForEach-Object { $_.Key }) -join ", "))
}
