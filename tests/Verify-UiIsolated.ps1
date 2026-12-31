# Isolated end-to-end WinUI verification. Never touches real HKCU\Environment, legacy config, or existing windows.
[CmdletBinding()]
param(
    [string]$ExePath = (Join-Path (Split-Path $PSScriptRoot -Parent) "dist\winui2\ProxyEnv.App.exe"),
    [string]$OutputDir = (Join-Path (Split-Path $PSScriptRoot -Parent) "dist\winui2-proof")
)

$ErrorActionPreference = "Stop"
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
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

function Find-ById([System.Windows.Automation.AutomationElement]$root, [string]$id) {
    $cond = [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::AutomationIdProperty, $id)
    $el = $root.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $cond)
    if ($null -eq $el) { throw "UIAutomation element not found: AutomationId=$id" }
    return $el
}

function Set-TextValue($el, [string]$value) {
    $vp = $el.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern)
    $vp.SetValue($value)
}

function Get-TextValue($el) {
    $vp = $el.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern)
    return [string]$vp.Current.Value
}

function Set-ToggleOn($el) {
    $tp = $el.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern)
    if ($tp.Current.ToggleState -ne [System.Windows.Automation.ToggleState]::On) { $tp.Toggle() }
}

function Invoke-Button($el) {
    $ip = $el.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern)
    $ip.Invoke()
}

function Find-ButtonInProcess([uint32]$processId, [string]$name, [int]$timeoutMs = 8000) {
    $pidCond = [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ProcessIdProperty, [int]$processId)
    $btnCond = [System.Windows.Automation.AndCondition]::new(
        [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ControlTypeProperty, [System.Windows.Automation.ControlType]::Button),
        [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::NameProperty, $name)
    )
    $deadline = (Get-Date).AddMilliseconds($timeoutMs)
    while ((Get-Date) -lt $deadline) {
        # Only inspect top-level windows belonging to OUR process id (never scan other apps' trees).
        $wins = [System.Windows.Automation.AutomationElement]::RootElement.FindAll([System.Windows.Automation.TreeScope]::Children, $pidCond)
        foreach ($w in $wins) {
            $el = $w.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $btnCond)
            if ($null -ne $el) { return $el }
        }
        Start-Sleep -Milliseconds 200
    }
    throw "Button '$name' not found in process $processId within timeout."
}

function Get-AllTextUnder([System.Windows.Automation.AutomationElement]$root) {
    $textCond = [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ControlTypeProperty, [System.Windows.Automation.ControlType]::Text)
    return (@($root.FindAll([System.Windows.Automation.TreeScope]::Descendants, $textCond) | ForEach-Object { $_.Current.Name }) -join " | ")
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
    checks = [ordered]@{}
    screenshots = @()
}

$realEnvBefore = Get-RealHkcuFingerprint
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
    if (-not [string]::IsNullOrEmpty($dataDirVal)) { $psi.Environment["PROXYENV2_DATA_DIR"] = $dataDirVal }
    if (-not [string]::IsNullOrEmpty($keyVal)) { $psi.Environment["PROXYENV2_ENV_KEY"] = $keyVal }
    $p = [System.Diagnostics.Process]::Start($psi)
    $script:procs += $p
    $deadline = (Get-Date).AddSeconds(45)
    while ((Get-Date) -lt $deadline) {
        $p.Refresh()
        if ($p.HasExited) { throw "Custom-env app exited prematurely (code $($p.ExitCode))" }
        if ($p.MainWindowHandle -ne [IntPtr]::Zero) {
            Start-Sleep -Milliseconds 3000
            $p.Refresh()
            if ($p.MainWindowHandle -ne [IntPtr]::Zero) { return $p }
        }
        Start-Sleep -Milliseconds 300
    }
    throw "Timed out waiting for custom-env MainWindowHandle"
}

function Start-IsolatedApp {
    $psi = [System.Diagnostics.ProcessStartInfo]::new($ExePath)
    $psi.UseShellExecute = $false
    $psi.Environment["PROXYENV2_DATA_DIR"] = $dataDir
    $psi.Environment["PROXYENV2_ENV_KEY"] = $envSubKey
    $p = [System.Diagnostics.Process]::Start($psi)
    $script:procs += $p
    $deadline = (Get-Date).AddSeconds(45)
    while ((Get-Date) -lt $deadline) {
        $p.Refresh()
        if ($p.HasExited) { throw "Isolated app exited prematurely (code $($p.ExitCode))" }
        if ($p.MainWindowHandle -ne [IntPtr]::Zero) {
            Start-Sleep -Milliseconds 3500
            $p.Refresh()
            if ($p.MainWindowHandle -ne [IntPtr]::Zero) { return $p }
        }
        Start-Sleep -Milliseconds 400
    }
    throw "Timed out waiting for MainWindowHandle"
}

function Stop-IsolatedApp($p) {
    if ($null -ne $p -and -not $p.HasExited) {
        $null = $p.CloseMainWindow()
        if (-not $p.WaitForExit(8000)) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue; $null = $p.WaitForExit(5000) }
    }
}

try {
    # --- Launch 1: startup read-only proof ---
    $p1 = Start-IsolatedApp
    $hwnd1 = $p1.MainWindowHandle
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
    $minExpectedPx = [int][Math]::Ceiling(640 * $scale)
    $r0 = New-Object Win32Shot+RECT
    [Win32Shot]::GetWindowRect($hwnd1, [ref]$r0) | Out-Null
    [Win32Shot]::MoveWindow($hwnd1, $r0.Left, $r0.Top, ($r0.Right - $r0.Left), 300, $true) | Out-Null
    Start-Sleep -Milliseconds 500
    $rMin = New-Object Win32Shot+RECT
    [Win32Shot]::GetWindowRect($hwnd1, [ref]$rMin) | Out-Null
    $minHeightPx = $rMin.Bottom - $rMin.Top
    $summary.checks["minimumWindowHeight640DipEnforced"] = ($minHeightPx -ge ($minExpectedPx - 2) -and $minHeightPx -lt 640 * $scale + 12)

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
    $authExpander = Find-ById $root1 "AuthPanel"
    $ecp = $authExpander.GetCurrentPattern([System.Windows.Automation.ExpandCollapsePattern]::Pattern)
    if ($ecp.Current.ExpandCollapseState -ne [System.Windows.Automation.ExpandCollapseState]::Expanded) { $ecp.Expand() }
    Start-Sleep -Milliseconds 900
    Set-ToggleOn (Find-ById $root1 "Auth")
    Start-Sleep -Milliseconds 400
    $uiUser = "uiuser@name"
    $uiPass = "UIPass_中文:@1"
    Set-TextValue (Find-ById $root1 "Username") $uiUser
    Set-TextValue (Find-ById $root1 "Password") $uiPass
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
    $hwnd2 = $p2.MainWindowHandle
    $root2 = [System.Windows.Automation.AutomationElement]::FromHandle($hwnd2)

    $restoredPort = Get-TextValue (Find-ById $root2 "Port")
    $restoredUser = Get-TextValue (Find-ById $root2 "Username")
    $restoredPass = Get-TextValue (Find-ById $root2 "Password")
    $authToggleState = (Find-ById $root2 "Auth").GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern).Current.ToggleState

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
    $hwnd3 = $p3.MainWindowHandle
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
        $rm = [System.Windows.Automation.AutomationElement]::FromHandle($pm.MainWindowHandle)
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
}
finally {
    foreach ($p in $procs) { Stop-IsolatedApp $p }
    [Microsoft.Win32.Registry]::CurrentUser.DeleteSubKeyTree($rootKeyPath, $false)
    try {
        $parentKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Software\ProxyEnv2.IsolatedTests", $false)
        if ($null -ne $parentKey) {
            $isEmpty = ($parentKey.SubKeyCount -eq 0 -and $parentKey.ValueCount -eq 0)
            $parentKey.Dispose()
            if ($isEmpty) { [Microsoft.Win32.Registry]::CurrentUser.DeleteSubKey("Software\ProxyEnv2.IsolatedTests", $false) }
        }
    } catch { }
    if (Test-Path $dataDir) { Remove-Item $dataDir -Recurse -Force -ErrorAction SilentlyContinue }
    try {
        if (Test-Path $isoDataRoot) {
            $leftDirs = @(Get-ChildItem $isoDataRoot -Force -ErrorAction SilentlyContinue)
            if ($leftDirs.Count -eq 0) { Remove-Item $isoDataRoot -Force -ErrorAction SilentlyContinue }
        }
    } catch { }
    $realEnvAfter = Get-RealHkcuFingerprint
    $summary.checks["isolatedTestKeyRemoved"] = ($null -eq [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($rootKeyPath, $false))
    $summary.checks["realHkcuEnvironmentUnchanged"] = (($realEnvBefore -join "`n") -eq ($realEnvAfter -join "`n"))
    $summary.realHkcuValueCount = $realEnvBefore.Count
    $summary | ConvertTo-Json -Depth 4 | Set-Content (Join-Path $OutputDir "summary.json") -Encoding UTF8
}

$summary | ConvertTo-Json -Depth 4
$failed = @($summary.checks.GetEnumerator() | Where-Object { $_.Value -ne $true })
if ($failed.Count -gt 0) {
    throw ("UI verification checks failed: " + (($failed | ForEach-Object { $_.Key }) -join ", "))
}
