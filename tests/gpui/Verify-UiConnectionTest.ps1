# Isolated real-window Rust GPUI (AccessKit UIA) verification for "测试连接". Loopback fixture only; never writes real HKCU\Environment.
[CmdletBinding()]
param(
    [string]$ExePath = (Join-Path (Split-Path (Split-Path $PSScriptRoot -Parent) -Parent) "target\release\ProxyEnv.exe"),
    [string]$OutputDir = (Join-Path (Split-Path (Split-Path $PSScriptRoot -Parent) -Parent) "dist\rust-proof\connection")
)

$ErrorActionPreference = "Stop"
if ($PSVersionTable.PSVersion.Major -lt 7) { throw "请使用 pwsh (PowerShell 7+) 运行本脚本（SHA256.HashData / Convert.ToHexString 需要 .NET 5+）。" }
$OutputEncoding = [System.Text.Encoding]::UTF8
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$env:DOTNET_CLI_TELEMETRY_OPTOUT = "1"
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
Add-Type -AssemblyName System.Drawing

Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class Win32ConnShot {
    [StructLayout(LayoutKind.Sequential)]
    public struct RECT { public int Left; public int Top; public int Right; public int Bottom; }
    [StructLayout(LayoutKind.Sequential)]
    public struct POINT { public int X; public int Y; }
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT rect);
    [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr hwnd, IntPtr hdcBlt, uint nFlags);
    [DllImport("user32.dll")] public static extern IntPtr WindowFromPoint(POINT pt);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint processId);

    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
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
}
"@

function Get-Sha256([string]$path) {
    if (-not (Test-Path $path)) { return $null }
    return [Convert]::ToHexString([System.Security.Cryptography.SHA256]::HashData([System.IO.File]::ReadAllBytes($path)))
}

function Get-RealHkcuFingerprint {
    $base = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment", $false)
    if ($null -eq $base) { return @() }
    try {
        $out = foreach ($n in @($base.GetValueNames() | Sort-Object)) {
            $kind = [int]$base.GetValueKind($n)
            $raw = $base.GetValue($n, "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
            $hash = [System.Security.Cryptography.SHA256]::HashData([System.Text.Encoding]::UTF8.GetBytes("$kind|$n|$raw"))
            "$n=$([Convert]::ToHexString($hash))"
        }
        return @($out)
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
    if ($null -eq $el) { throw "UIAutomation element not found: $id" }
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
        if ($hwnd -eq [IntPtr]::Zero -or -not [Win32ConnShot]::IsWindowVisible($hwnd)) { return }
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
            $wr = New-Object Win32ConnShot+RECT
            if (-not [Win32ConnShot]::GetWindowRect($hwnd, [ref]$wr)) { return }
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
                [Win32ConnShot]::PostWheel($hwnd, $wx, $wy, $delta)
                Start-Sleep -Milliseconds 130
            } else {
                # Horizontally outside (rare): click-safe fallback stop
                return
            }
        }
    } catch { }
}

function Invoke-MouseClickAt([int]$x, [int]$y) {
    [Win32ConnShot]::MouseClick($x, $y)
}

function Invoke-ElementByMouse($el) {
    if ($null -eq $el) { return }
    Ensure-ElementInView $el
    $hwnd = Get-WindowHwndFromElement $el
    if ($hwnd -ne [IntPtr]::Zero -and [Win32ConnShot]::IsWindowVisible($hwnd)) {
        [void][Win32ConnShot]::SetForegroundWindow($hwnd)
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
    if ($hwnd -ne [IntPtr]::Zero -and [Win32ConnShot]::IsWindowVisible($hwnd)) {
        [void][Win32ConnShot]::SetForegroundWindow($hwnd)
        Start-Sleep -Milliseconds 120
    }
    try { $el.SetFocus() } catch { }
    Start-Sleep -Milliseconds 80
    Invoke-ElementByMouse $el
    Start-Sleep -Milliseconds 80
}

function Set-TextByKeyboard($el, [string]$value) {
    Ensure-ElementInputFocus $el
    [Win32ConnShot]::SendCtrlA()
    Start-Sleep -Milliseconds 100
    if ([string]::IsNullOrEmpty($value)) {
        [Win32ConnShot]::PressKey(0x08)
    } else {
        [Win32ConnShot]::SendUnicodeText($value)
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
        [void][Win32ConnShot]::PostMessageW($hwnd, 0x0100, [IntPtr]0x23, $lpEnd)
        $lpBk = [IntPtr](1 + (0x0E -shl 16))
        for ($k = 0; $k -lt 600; $k++) {
            [void][Win32ConnShot]::PostMessageW($hwnd, 0x0100, [IntPtr]0x08, $lpBk)
        }
        Start-Sleep -Milliseconds 250

        if (-not [string]::IsNullOrEmpty($value)) {
            foreach ($ch in $value.ToCharArray()) {
                [void][Win32ConnShot]::PostMessageW($hwnd, 0x0102, [IntPtr][int][char]$ch, [IntPtr]1)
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
                    if ($hwnd -ne [IntPtr]::Zero -and [Win32ConnShot]::IsWindowVisible($hwnd)) { [void][Win32ConnShot]::SetForegroundWindow($hwnd); Start-Sleep -Milliseconds 100 }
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
            if ($hwnd -ne [IntPtr]::Zero) { [void][Win32ConnShot]::SetForegroundWindow($hwnd) }
            [Win32ConnShot]::PressKey(0x1B)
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
                        if ($hwnd -ne [IntPtr]::Zero) { [void][Win32ConnShot]::SetForegroundWindow($hwnd); Start-Sleep -Milliseconds 80 }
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
                    if (-not $isOpen) { [Win32ConnShot]::PressKey(0x28); Start-Sleep -Milliseconds 300 }
                }
                [Win32ConnShot]::PressKey(0x24) # Home -> SelectFirst
                for ($k = 0; $k -lt $targetIndex; $k++) { [Win32ConnShot]::PressKey(0x28) } # Down
                [Win32ConnShot]::PressKey(0x0D) # Enter -> Confirm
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

function Find-ButtonInProcess([uint32]$processId, [string]$name, [int]$timeoutMs = 6000, [switch]$OnlyOnscreen) {
    $pidCond = [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ProcessIdProperty, [int]$processId)
    $btnCond = [System.Windows.Automation.AndCondition]::new(
        [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ControlTypeProperty, [System.Windows.Automation.ControlType]::Button),
        [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::NameProperty, $name)
    )
    $rootBtnCond = [System.Windows.Automation.AndCondition]::new($pidCond, $btnCond)
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        foreach ($w in [System.Windows.Automation.AutomationElement]::RootElement.FindAll([System.Windows.Automation.TreeScope]::Children, $pidCond)) {
            $el = $w.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $btnCond)
            if ($null -ne $el) {
                if ($OnlyOnscreen -and -not (Test-ElementVisibleObj $el)) { continue }
                if (-not $OnlyOnscreen -and [bool]$el.Current.IsOffscreen) { continue }
                return $el
            }
        }
        $elRoot = [System.Windows.Automation.AutomationElement]::RootElement.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $rootBtnCond)
        if ($null -ne $elRoot) {
            if ($OnlyOnscreen -and -not (Test-ElementVisibleObj $elRoot)) { continue }
            if (-not $OnlyOnscreen -and [bool]$elRoot.Current.IsOffscreen) { continue }
            return $elRoot
        }
        Start-Sleep -Milliseconds 150
    }
    return $null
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
                $vis = [bool][Win32ConnShot]::IsWindowVisible($hw)
                if ($wantVisible -and -not $vis) { continue }
                $r = $w.Current.BoundingRectangle
                $area = [Math]::Max(0.0, $r.Width) * [Math]::Max(0.0, $r.Height)
                if ($area -gt $bestArea) { $bestArea = $area; $best = $hw }
            } catch { }
        }
        if ($best -ne [IntPtr]::Zero) { return $best }
    } catch { }

    # Fallback: Win32 top-level HWNDs for exact ProcessId (also finds hidden windows).
    $handles = [Win32ConnShot]::GetAllTopLevelWindowsForPid($processId)
    $best = [IntPtr]::Zero
    $bestArea = -1.0
    foreach ($h in $handles) {
        try {
            $cls = [Win32ConnShot]::GetClassNameOf($h)
            if ($cls -eq "IME" -or $cls -eq "MSCTFIME UI" -or $cls -eq "#32768" -or $cls -eq "OleMainThreadWndClass" -or $cls -like "*Popup*") { continue }
            $vis = [bool][Win32ConnShot]::IsWindowVisible($h)
            if ($wantVisible -and -not $vis) { continue }
            $r = New-Object Win32ConnShot+RECT
            if (-not [Win32ConnShot]::GetWindowRect($h, [ref]$r)) { continue }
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
            try { [void][Win32ConnShot]::PostMessageW($hwnd, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) } catch { } # WM_CLOSE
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
                foreach ($h in [Win32ConnShot]::GetAllTopLevelWindowsForPid([uint32]$pidVal)) {
                    $key = $h.ToInt64().ToString()
                    if (-not $seen.ContainsKey($key)) { $seen[$key] = $true; $handles.Add($h) }
                }
            } catch { }

            if ($handles.Count -eq 0) { $lines.Add("No top-level windows found for PID=$pidVal"); continue }
            foreach ($h in $handles) {
                try {
                    $vis = [Win32ConnShot]::IsWindowVisible($h)
                    $cls = [Win32ConnShot]::GetClassNameOf($h)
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


function Get-AllText([System.Windows.Automation.AutomationElement]$root) {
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

function Get-FixtureStats([string]$fixtureDir) {
    for ($i = 0; $i -lt 20; $i++) {
        try {
            $p = Join-Path $fixtureDir "stats.json"
            if (Test-Path $p) { return (Get-Content $p -Raw -Encoding UTF8 | ConvertFrom-Json) }
        } catch { Start-Sleep -Milliseconds 100 }
    }
    throw "Cannot read fixture stats.json"
}

# Win32 MoveWindow helper (only on our own window handle)
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class Win32ConnMove {
    [DllImport("user32.dll")] public static extern bool MoveWindow(IntPtr hWnd, int X, int Y, int nWidth, int nHeight, bool bRepaint);
}
"@

function Capture-OwnWindow([IntPtr]$hwnd, [uint32]$processId, [string]$outFile, [int]$w, [int]$h) {
    [Win32ConnMove]::MoveWindow($hwnd, 40, 40, $w, $h, $true) | Out-Null
    Start-Sleep -Milliseconds 1500
    $r = New-Object Win32ConnShot+RECT
    [Win32ConnShot]::GetWindowRect($hwnd, [ref]$r) | Out-Null
    $width = $r.Right - $r.Left; $height = $r.Bottom - $r.Top
    # Verify center belongs to our own process before any screen fallback.
    $bmp = New-Object System.Drawing.Bitmap($width, $height)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    try {
        $hdc = $g.GetHdc()
        $ok = [Win32ConnShot]::PrintWindow($hwnd, $hdc, 2)
        $g.ReleaseHdc($hdc)
        if (-not $ok) { throw "PrintWindow failed for own window" }
        $bmp.Save($outFile, [System.Drawing.Imaging.ImageFormat]::Png)
    } finally { $g.Dispose(); $bmp.Dispose() }
}

function Read-IsolatedEnv([string]$subKey) {
    $k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($subKey, $false)
    if ($null -eq $k) { return @{} }
    try {
        $map = @{}
        foreach ($n in $k.GetValueNames()) {
            $map[$n] = [string]$k.GetValue($n, "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        }
        return $map
    } finally { $k.Dispose() }
}

function Write-Control([string]$fixtureDir, [hashtable]$obj) {
    $p = Join-Path $fixtureDir "control.json"
    $json = $obj | ConvertTo-Json -Compress
    [System.IO.File]::WriteAllText($p, $json, [System.Text.Encoding]::UTF8)
    Start-Sleep -Milliseconds 350 # fixture polls every 50ms
}

function Wait-TestIdle($root, [int]$timeoutMs = 15000) {
    $deadline = (Get-Date).AddMilliseconds($timeoutMs)
    while ((Get-Date) -lt $deadline) {
        $btnLabel = ""
        $btnElCur = Find-OptionalById $root "TestLabel"
        if ($null -ne $btnElCur) { try { $btnLabel = [string]$btnElCur.Current.Name } catch { $btnLabel = "" } }
        if ($btnLabel -eq "测试连接") { return }
        Start-Sleep -Milliseconds 150
    }
    throw "Timed out waiting for test to return to idle"
}

function Run-TestAndWaitIdle($root, [int]$timeoutMs = 20000) {
    Invoke-Button (Find-ById $root "Test")
    $deadline = (Get-Date).AddMilliseconds($timeoutMs)
    while ((Get-Date) -lt $deadline) {
        $lbl = ""; $res = ""
        $lblElCur = Find-OptionalById $root "TestLabel"
        if ($null -ne $lblElCur) { try { $lbl = [string]$lblElCur.Current.Name } catch { $lbl = "" } }
        $resElCur = Find-OptionalById $root "TestResult"
        if ($null -ne $resElCur) { try { $res = [string]$resElCur.Current.Name } catch { $res = "" } }
        if ($lbl -eq "测试连接" -and ($res -like "测试完成*" -or $res -like "测试已取消*" -or $res -like "已取消本次测试*")) {
            Start-Sleep -Milliseconds 250
            return
        }
        Start-Sleep -Milliseconds 80
    }
    throw "Timed out waiting for current test completion (label=$(Find-ById $root 'TestLabel').Current.Name, result=$(Find-ById $root 'TestResult').Current.Name)"
}

function Wait-ElementName([System.Windows.Automation.AutomationElement]$root, [string]$id, [string]$expected, [int]$timeoutMs = 3000) {
    $deadline = (Get-Date).AddMilliseconds($timeoutMs)
    $last = ""
    while ((Get-Date) -lt $deadline) {
        $last = ""
        $nameElCur = Find-OptionalById $root $id
        if ($null -ne $nameElCur) { try { $last = [string]$nameElCur.Current.Name } catch { $last = "" } }
        if ($last -eq $expected) { return $true }
        Start-Sleep -Milliseconds 100
    }
    return ($last -eq $expected)
}

$realBefore = Get-RealHkcuFingerprint
$realRunBefore = Get-RealRunFingerprint
$runId = [Guid]::NewGuid().ToString("N")
$isoRoot = Join-Path ([System.IO.Path]::GetTempPath()) "ProxyEnv2.IsolatedTests"
$fixtureDir = Join-Path $isoRoot ("Fixture-" + $runId)
$dataDir = Join-Path $isoRoot ("ConnAppData-" + $runId)
$envSubKey = "Software\ProxyEnv2.IsolatedTests\ConnUi.$runId\Environment"
$loopbackJson = Join-Path $fixtureDir "loopback-target.json"
$rootKeyPath = "Software\ProxyEnv2.IsolatedTests\ConnUi.$runId"

# Pre-seed isolated HKCU key with a sentinel env proxy unrelated to draft/fixture.
$k = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($envSubKey, $true)
$k.SetValue("HTTP_PROXY", "http://sentinel-env-proxy.invalid:1111", [Microsoft.Win32.RegistryValueKind]::String)
$k.Dispose()

New-Item -ItemType Directory -Force -Path $OutputDir -ErrorAction SilentlyContinue | Out-Null

$fixtureProc = $null
$appProc = $null
$procs = @()

$summary = [ordered]@{ checks = [ordered]@{}; screenshots = @() }

try {
    # 1) Start loopback fixture host process (loopback 127.0.0.1 only).
    $fxCandidate = Join-Path $PSScriptRoot "Run-LoopbackFixture.cs"
    if (-not (Test-Path -LiteralPath $fxCandidate)) { $fxCandidate = Join-Path (Split-Path $PSScriptRoot -Parent) "Run-LoopbackFixture.cs" }
    $fxScript = (Resolve-Path $fxCandidate).Path
    $fpsi = [System.Diagnostics.ProcessStartInfo]::new("dotnet")
    $fpsi.UseShellExecute = $false
    $fpsi.Environment["DOTNET_CLI_TELEMETRY_OPTOUT"] = "1"
    foreach ($a in @("run", "--file", $fxScript, "--", $fixtureDir, $loopbackJson)) { $fpsi.ArgumentList.Add($a) }
    $fixtureProc = [System.Diagnostics.Process]::Start($fpsi)
    $procs += $fixtureProc

    $readyPath = Join-Path $fixtureDir "ready.json"
    $deadline = (Get-Date).AddSeconds(120)
    while (-not (Test-Path $readyPath) -and (Get-Date) -lt $deadline) {
        if ($fixtureProc.HasExited) { throw "Fixture process exited early (code $($fixtureProc.ExitCode))" }
        Start-Sleep -Milliseconds 300
    }
    if (-not (Test-Path $readyPath)) { throw "Fixture ready.json timed out" }
    $ready = Get-Content $readyPath -Raw -Encoding UTF8 | ConvertFrom-Json
    $creds = Get-Content (Join-Path $fixtureDir "creds.json") -Raw -Encoding UTF8 | ConvertFrom-Json
    $fxUser = [string]$creds.u
    $fxPass = [string]$creds.p
    $wrongPw = "wrong-" + [Guid]::NewGuid().ToString("N")
    $httpProxyPort = [int]$ready.httpProxyPort
    $socksProxyPort = [int]$ready.socksProxyPort
    $closedPortListener = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0)
    $closedPortListener.Start()
    $closedPort = $closedPortListener.LocalEndpoint.Port
    $closedPortListener.Stop()

    # 2) Launch real WinUI app in strict paired isolation + loopback target override.
    $psi = [System.Diagnostics.ProcessStartInfo]::new((Resolve-Path $ExePath).Path)
    $psi.UseShellExecute = $false
    $null = $psi.Environment.Remove("PROXYENV2_LOOPBACK_TEST_FILE")
    $null = $psi.Environment.Remove("PROXYENV2_VERIFY_TRAY")
    $psi.Environment["PROXYENV2_DATA_DIR"] = $dataDir
    $psi.Environment["PROXYENV2_ENV_KEY"] = $envSubKey
    $psi.Environment["PROXYENV2_LOOPBACK_TEST_FILE"] = $loopbackJson
    $appProc = [System.Diagnostics.Process]::Start($psi)
    $procs += $appProc

    $d2 = (Get-Date).AddSeconds(45)
    $hwnd = [IntPtr]::Zero
    while ((Get-Date) -lt $d2 -and $hwnd -eq [IntPtr]::Zero -and -not $appProc.HasExited) {
        Start-Sleep -Milliseconds 300; $appProc.Refresh()
        $hwnd = Get-MainWindowHandleForPid ([uint32]$appProc.Id) $true
    }
    if ($hwnd -eq [IntPtr]::Zero) { throw "App main window did not appear" }
    Start-Sleep -Milliseconds 3500
    $appProc.Refresh()
    $hwndFound = Get-MainWindowHandleForPid ([uint32]$appProc.Id) $true
    if ($hwndFound -ne [IntPtr]::Zero) { $hwnd = $hwndFound }
    $root = [System.Windows.Automation.AutomationElement]::FromHandle($hwnd)

    # Startup must have made zero network connections to proxy or target.
    Start-Sleep -Milliseconds 500
    $st0 = Get-FixtureStats $fixtureDir
    $summary.checks["startupNoConnectionTestNetwork"] = ($st0.httpAccepted -eq 0 -and $st0.socksAccepted -eq 0 -and $st0.targetRequests -eq 0)

    $targetNote = (Find-ById $root "TestTargetNote").Current.Name
    $summary.checks["uiShowsLoopbackTestTargetExplicitly"] = ($targetNote -match "localhost" -and $targetNote -match "回环")
    $summary.checks["buttonLabelIsRealTestConnection"] = ((Find-ById $root "TestLabel").Current.Name -eq "测试连接")

    # Expand Auth expander and set working HTTP proxy credentials, then Apply once to establish saved config & env.
    Ensure-ElementExpanded $root "AuthPanel" "Auth"
    Start-Sleep -Milliseconds 600
    Set-Toggle (Find-ById $root "Socks") $false   # HTTP only for initial draft
    Set-Toggle (Find-ById $root "Auth") $true
    Set-TextValue (Find-ById $root "Username") $fxUser
    Set-PasswordValue (Find-ById $root "Password") $fxPass
    Set-TextValue (Find-ById $root "Host") "127.0.0.1"
    Set-TextValue (Find-ById $root "Port") ([string]$httpProxyPort)
    Start-Sleep -Milliseconds 500
    Invoke-Button (Find-ById $root "Apply")
    Start-Sleep -Milliseconds 1800

    $cfgPath = Join-Path $dataDir "config.json"
    $statePath = Join-Path $dataDir "state.json"
    $cfgHashSaved = Get-Sha256 $cfgPath
    $stateHashSaved = Get-Sha256 $statePath
    $envSnapshotSaved = Read-IsolatedEnv $envSubKey
    $summary.checks["applySavedWorkingConfigAndEnvInIsolatedKey"] = (
        $null -ne $cfgHashSaved -and $envSnapshotSaved["HTTP_PROXY"] -match ":$httpProxyPort$"
    )

    # 3) Edit DRAFT port to CLOSED port (not applied) -> test must FAIL by draft while saved/env still point to working proxy.
    Set-TextValue (Find-ById $root "Port") ([string]$closedPort)
    Start-Sleep -Milliseconds 500
    Run-TestAndWaitIdle $root
    $draftHttpText = (Find-ById $root "HttpTestResult").Current.Name
    $socksOffscreen = -not (Test-ElementVisible $root "SocksTestResult")

    $stDraftClosed = Get-FixtureStats $fixtureDir
    $summary.checks["draftClosedPortFailsDespiteSavedAndEnvWorking"] = ($draftHttpText -match "连接失败")
    $summary.checks["onlyEnabledHttpChannelHasResultRow"] = $socksOffscreen
    $summary.checks["failedDraftProxyNoDirectFallbackToTarget"] = ($stDraftClosed.targetRequests -eq 0 -and $stDraftClosed.httpTunnels -eq 0)
    $summary.checks["testDidNotModifySavedConfigOrEnvFilesAfterDraftTest"] = (
        (Get-Sha256 $cfgPath) -eq $cfgHashSaved -and (Get-Sha256 $statePath) -eq $stateHashSaved
    )

    $shot1 = Join-Path $OutputDir "conn-01-draft-closed-port-fails.png"
    Capture-OwnWindow $hwnd ([uint32]$appProc.Id) $shot1 1120 780
    $summary.screenshots += $shot1

    # 4) Restore draft Port to working HTTP proxy port (still not applied) -> test passes from draft!
    Set-TextValue (Find-ById $root "Port") ([string]$httpProxyPort)
    Start-Sleep -Milliseconds 300
    Run-TestAndWaitIdle $root
    $draftHttpText2 = (Find-ById $root "HttpTestResult").Current.Name
    $summary.checks["draftWorkingPortPasses"] = ($draftHttpText2 -match "通过" -and $draftHttpText2 -match "ms")
    $summary.checks["passingTestStillNoEnvOrConfigWrites"] = (
        (Get-Sha256 $cfgPath) -eq $cfgHashSaved -and (Get-Sha256 $statePath) -eq $stateHashSaved -and
        (Read-IsolatedEnv $envSubKey)["HTTP_PROXY"] -eq $envSnapshotSaved["HTTP_PROXY"]
    )

    # 5) Wrong draft password -> AuthFailed shown, secret never in window text; restore password.
    Set-PasswordValue (Find-ById $root "Password") $wrongPw
    Start-Sleep -Milliseconds 300
    Run-TestAndWaitIdle $root
    $authFailText = (Find-ById $root "HttpTestResult").Current.Name
    $uiAllAfterAuthFail = Get-AllText $root
    $summary.checks["uiDraftWrongPasswordShowsAuthFailure"] = ($authFailText -match "认证失败")
    $summary.checks["uiWindowTextNeverShowsPassword"] = (-not $uiAllAfterAuthFail.Contains($wrongPw) -and -not $uiAllAfterAuthFail.Contains($fxPass))
    Set-PasswordValue (Find-ById $root "Password") $fxPass
    Start-Sleep -Milliseconds 300

    # 6) Both channels enabled independently (HTTP via HttpProxyPort, SOCKS via SocksProxyPort + UserPass auth).
    Write-Control $fixtureDir @{ socksAuthMode = "UserPass" }
    Set-Toggle (Find-ById $root "Socks") $true
    Start-Sleep -Milliseconds 400
    Set-Toggle (Find-ById $root "Reuse") $false
    Start-Sleep -Milliseconds 400
    Set-TextValue (Find-ById $root "SocksHost") "127.0.0.1"
    Set-TextValue (Find-ById $root "SocksPort") ([string]$socksProxyPort)
    Start-Sleep -Milliseconds 400
    Run-TestAndWaitIdle $root
    $bothHttpText = (Find-ById $root "HttpTestResult").Current.Name
    $bothSocksText = (Find-ById $root "SocksTestResult").Current.Name
    $stBoth = Get-FixtureStats $fixtureDir
    $summary.checks["uiBothEnabledChannelsPassIndependently"] = ($bothHttpText -match "通过" -and $bothSocksText -match "通过")
    $summary.checks["uiSocksAuthSucceededOnFixture"] = ($stBoth.socksAuthOk -ge 1 -and $stBoth.socksTunnels -ge 1)

    $shot2 = Join-Path $OutputDir "conn-02-both-pass-with-auth.png"
    Capture-OwnWindow $hwnd ([uint32]$appProc.Id) $shot2 1120 780
    $summary.screenshots += $shot2

    # Independent failure: only SOCKS port broken -> HTTP still passes, SOCKS fails.
    Set-TextValue (Find-ById $root "SocksPort") ([string]$closedPort)
    Start-Sleep -Milliseconds 300
    Run-TestAndWaitIdle $root
    $indHttp = (Find-ById $root "HttpTestResult").Current.Name
    $indSocks = (Find-ById $root "SocksTestResult").Current.Name
    $summary.checks["uiChannelIndependenceHttpPassSocksFail"] = ($indHttp -match "通过" -and $indSocks -match "连接失败")

    $shot3 = Join-Path $OutputDir "conn-03-http-pass-socks-fail.png"
    Capture-OwnWindow $hwnd ([uint32]$appProc.Id) $shot3 1120 780
    $summary.screenshots += $shot3

    # SOCKS5 local vs SOCKS5h proxy resolution in real UI Scheme ComboBox.
    Set-TextValue (Find-ById $root "SocksPort") ([string]$socksProxyPort)
    Select-ComboOption (Find-ById $root "Scheme") "SOCKS5" -Options @("SOCKS5", "SOCKS5h")
    Start-Sleep -Milliseconds 300
    Run-TestAndWaitIdle $root
    $socks5Text = (Find-ById $root "SocksTestResult").Current.Name
    $stLocal5 = Get-FixtureStats $fixtureDir
    $socks5LastAtyp = $stLocal5.socksAtyps[-1]

    Select-ComboOption (Find-ById $root "Scheme") "SOCKS5h" -Options @("SOCKS5", "SOCKS5h")
    Start-Sleep -Milliseconds 300
    Run-TestAndWaitIdle $root
    $st5h = Get-FixtureStats $fixtureDir
    $summary.checks["uiSocks5LocalVsSocks5hAtypSemantics"] = (
        $socks5Text -match "通过" -and $socks5LastAtyp -eq 1 -and $st5h.socksAtyps[-1] -eq 3
    )

    # 6b) Real window: draft proxy host set to public/non-loopback IP -> blocked by loopback fixture policy, no secrets shown, SOCKS can continue if loopback.
    Set-Toggle (Find-ById $root "Socks") $true
    Start-Sleep -Milliseconds 300
    Set-Toggle (Find-ById $root "Reuse") $false
    Set-TextValue (Find-ById $root "Host") "192.0.2.1"          # non-loopback draft HTTP proxy -> must be blocked before network
    Set-TextValue (Find-ById $root "Port") "8080"
    Set-TextValue (Find-ById $root "SocksHost") "127.0.0.1"     # loopback SOCKS stays valid
    Set-TextValue (Find-ById $root "SocksPort") ([string]$socksProxyPort)
    Start-Sleep -Milliseconds 300
    Run-TestAndWaitIdle $root
    $blockHttpRow = (Find-ById $root "HttpTestResult").Current.Name
    $continueSocksRow = (Find-ById $root "SocksTestResult").Current.Name
    $allTextAfterBlock = Get-AllText $root
    $summary.checks["uiNonLoopbackProxyBlockedFriendlyAndOtherChannelRuns"] = (
        $blockHttpRow -match "回环代理" -and $blockHttpRow -match "已阻止" -and $continueSocksRow -match "通过" -and
        -not $allTextAfterBlock.Contains($fxPass) -and -not $allTextAfterBlock.Contains($fxUser)
    )
    Set-TextValue (Find-ById $root "Host") "127.0.0.1"
    Start-Sleep -Milliseconds 300

    # 7) Edit during running cancels without stale write-back; button cancel works; close window exits promptly.
    Set-Toggle (Find-ById $root "Socks") $false
    Start-Sleep -Milliseconds 300
    Set-TextValue (Find-ById $root "Port") "7890"
    Start-Sleep -Milliseconds 300
    Write-Control $fixtureDir @{ httpDelayMs = 8000 }
    Set-TextValue (Find-ById $root "Port") ([string]$httpProxyPort)
    Start-Sleep -Milliseconds 300
    Invoke-Button (Find-ById $root "Test")
    $sawCancel = Wait-ElementName $root "TestLabel" "取消测试" 3000
    $runningLabel = (Find-ById $root "TestLabel").Current.Name
    $summary.checks["uiShowsCancelButtonWhileTestingAsync"] = ($sawCancel -and $runningLabel -eq "取消测试")

    Set-TextValue (Find-ById $root "Port") "7890"  # edit draft during running test -> cancels
    Start-Sleep -Milliseconds 1200
    $afterEditLabel = (Find-ById $root "TestLabel").Current.Name
    $afterEditResult = (Find-ById $root "TestResult").Current.Name
    $summary.checks["uiEditDuringTestCancelsWithoutStaleOverwrite"] = ($afterEditLabel -eq "测试连接" -and $afterEditResult -match "取消")

    Write-Control $fixtureDir @{ httpDelayMs = 15000 }
    Set-TextValue (Find-ById $root "Port") "7890"
    Start-Sleep -Milliseconds 200
    Set-TextValue (Find-ById $root "Port") ([string]$httpProxyPort)
    Start-Sleep -Milliseconds 300
    Invoke-Button (Find-ById $root "Test")
    $null = Wait-ElementName $root "TestLabel" "取消测试" 3000
    Close-ProcessMainWindowNoKill $appProc
    $exitedFast = $appProc.WaitForExit(5000)
    $summary.checks["uiCloseWindowCancelsAndExitsPromptly"] = $exitedFast

    # 8) Global side-effect check across entire test session (files, env, real HKCU).
    $envSnapshotFinal = Read-IsolatedEnv $envSubKey
    $sameEnv = ($envSnapshotFinal.Count -eq $envSnapshotSaved.Count)
    if ($sameEnv) {
        foreach ($kName in $envSnapshotSaved.Keys) { if ($envSnapshotFinal[$kName] -ne $envSnapshotSaved[$kName]) { $sameEnv = $false } }
    }
    $summary.checks["allTestsNeverChangedIsolatedEnvVariables"] = $sameEnv
    $summary.checks["allTestsNeverRewroteConfigOrStateFiles"] = ((Get-Sha256 $cfgPath) -eq $cfgHashSaved -and (Get-Sha256 $statePath) -eq $stateHashSaved)
    $stFinal = Get-FixtureStats $fixtureDir
    $summary.checks["proxyCredentialsNeverSentInsideTlsToTarget"] = ($stFinal.targetSawProxyAuth -eq 0)

    # 9) Isolated mode WITHOUT loopback target file: Test disabled to prevent accidental public requests.
    $dataDir2 = Join-Path $isoRoot ("ConnNoLoopData-" + $runId)
    $envSubKey2 = "Software\ProxyEnv2.IsolatedTests\ConnUiNoLoop.$runId\Environment"
    [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($envSubKey2, $true).Dispose()
    $p2psi = [System.Diagnostics.ProcessStartInfo]::new((Resolve-Path $ExePath).Path)
    $p2psi.UseShellExecute = $false
    $null = $p2psi.Environment.Remove("PROXYENV2_LOOPBACK_TEST_FILE")
    $null = $p2psi.Environment.Remove("PROXYENV2_VERIFY_TRAY")
    $p2psi.Environment["PROXYENV2_DATA_DIR"] = $dataDir2
    $p2psi.Environment["PROXYENV2_ENV_KEY"] = $envSubKey2
    $p2 = [System.Diagnostics.Process]::Start($p2psi)
    $procs += $p2
    $d3 = (Get-Date).AddSeconds(45)
    $h2Hwnd = [IntPtr]::Zero
    while ((Get-Date) -lt $d3 -and $h2Hwnd -eq [IntPtr]::Zero -and -not $p2.HasExited) {
        Start-Sleep -Milliseconds 300; $p2.Refresh()
        $h2Hwnd = Get-MainWindowHandleForPid ([uint32]$p2.Id) $true
    }
    Start-Sleep -Milliseconds 3500
    $p2.Refresh()
    $h2Found = Get-MainWindowHandleForPid ([uint32]$p2.Id) $true
    if ($h2Found -ne [IntPtr]::Zero) { $h2Hwnd = $h2Found }
    if ($h2Hwnd -ne [IntPtr]::Zero -and -not $p2.HasExited) {
        $r2 = [System.Windows.Automation.AutomationElement]::FromHandle($h2Hwnd)
        $tDisabled = -not [bool](Find-ById $r2 "Test").Current.IsEnabled
        $t2Text = Get-AllText $r2
        $summary.checks["isolatedWithoutLoopbackDisablesTestToPreventPublicRequests"] = ($tDisabled -and $t2Text.Contains("防止误发公网请求"))
        Close-ProcessMainWindowNoKill $p2 $h2Hwnd
        $null = $p2.WaitForExit(5000)
    } else { $summary.checks["isolatedWithoutLoopbackDisablesTestToPreventPublicRequests"] = $false }

    $fxStopPath = Join-Path $fixtureDir "stop.signal"
    [System.IO.File]::WriteAllText($fxStopPath, "stop")
    $null = $fixtureProc.WaitForExit(10000)
} catch {
    $dumpPids = @($procs | ForEach-Object { try { [int]$_.Id } catch { } })
    $dumpPath = Export-UiaFailureDump -ProcessIds $dumpPids -Tag "conn-error"
    if ($dumpPath) { $summary["uiaDump"] = $dumpPath }
    throw
}
finally {
    foreach ($p in $procs) {
        try {
            if ($null -ne $p -and -not $p.HasExited) {
                $null = $p.CloseMainWindow()
                if (-not $p.WaitForExit(3000)) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue }
            }
        } catch { }
    }
    try { [Microsoft.Win32.Registry]::CurrentUser.DeleteSubKeyTree($rootKeyPath, $false) } catch { }
    try { [Microsoft.Win32.Registry]::CurrentUser.DeleteSubKeyTree("Software\ProxyEnv2.IsolatedTests\ConnUiNoLoop.$runId", $false) } catch { }
    foreach ($dir in @($dataDir, $fixtureDir, (Join-Path $isoRoot ("ConnNoLoopData-" + $runId)))) {
        try { if (Test-Path $dir) { Remove-Item $dir -Recurse -Force -ErrorAction SilentlyContinue } } catch { }
    }
    # Never delete shared parent <TEMP>\ProxyEnv2.IsolatedTests directory even if empty.
    # Never delete shared parent Software\ProxyEnv2.IsolatedTests even if empty.

    $realAfter = Get-RealHkcuFingerprint
    $summary.checks["realHkcuEnvironmentUnchanged"] = (($realBefore -join "`n") -eq ($realAfter -join "`n"))
    $realRunAfter = Get-RealRunFingerprint
    $summary.checks["realHkcuRunUnchanged"] = (($realRunBefore -join "`n") -eq ($realRunAfter -join "`n"))
    $summary | ConvertTo-Json -Depth 4 | Set-Content (Join-Path $OutputDir "conn-test-summary.json") -Encoding UTF8
}

$summary | ConvertTo-Json -Depth 4
$failed = @($summary.checks.GetEnumerator() | Where-Object { $_.Value -ne $true })
if ($failed.Count -gt 0) { throw ("UI connection test checks failed: " + (($failed | ForEach-Object { $_.Key }) -join ", ")) }
