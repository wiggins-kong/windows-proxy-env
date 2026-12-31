# Isolated real-window verification for real "测试连接". Loopback fixture only; never writes real HKCU\Environment.
[CmdletBinding()]
param(
    [string]$ExePath = (Join-Path (Split-Path $PSScriptRoot -Parent) "dist\winui2\ProxyEnv.App.exe"),
    [string]$OutputDir = (Join-Path (Split-Path $PSScriptRoot -Parent) "dist\winui2-proof")
)

$ErrorActionPreference = "Stop"
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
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

function Find-ById([System.Windows.Automation.AutomationElement]$root, [string]$id) {
    $cond = [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::AutomationIdProperty, $id)
    $el = $root.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $cond)
    if ($null -eq $el) { throw "UIAutomation element not found: $id" }
    return $el
}

function Find-OptionalById([System.Windows.Automation.AutomationElement]$root, [string]$id) {
    $cond = [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::AutomationIdProperty, $id)
    return $root.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $cond)
}

function Set-TextValue($el, [string]$value) {
    $vp = $el.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern)
    $vp.SetValue($value)
}
function Get-TextValue($el) {
    return [string]$el.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern).Current.Value
}
function Set-Toggle($el, [bool]$on) {
    $tp = $el.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern)
    $curOn = ($tp.Current.ToggleState -eq [System.Windows.Automation.ToggleState]::On)
    if ($curOn -ne $on) { $tp.Toggle() }
}
function Invoke-Button($el) {
    $el.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
}
function Get-ComboSelectedText($combo) {
    try {
        $sp = $combo.GetCurrentPattern([System.Windows.Automation.SelectionPattern]::Pattern)
        $sel = $sp.Current.GetSelection()
        if ($null -ne $sel -and $sel.Count -gt 0) { return [string]$sel[0].Current.Name }
    } catch { }
    return ""
}

function Select-ComboItemByName($combo, [string]$itemName) {
    $sp = $combo.GetCurrentPattern([System.Windows.Automation.SelectionPattern]::Pattern)
    $ec = $combo.GetCurrentPattern([System.Windows.Automation.ExpandCollapsePattern]::Pattern)
    if ($ec.Current.ExpandCollapseState -ne [System.Windows.Automation.ExpandCollapseState]::Expanded) { $ec.Expand() }
    Start-Sleep -Milliseconds 600

    $deadline = (Get-Date).AddSeconds(4)
    while ((Get-Date) -lt $deadline) {
        # Prefer items directly inside the expanded ComboBox subtree.
        $cond = [System.Windows.Automation.AndCondition]::new(
            [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ControlTypeProperty, [System.Windows.Automation.ControlType]::ListItem),
            [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::NameProperty, $itemName)
        )
        $it = $combo.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $cond)
        if ($null -eq $it) {
            $wins = [System.Windows.Automation.AutomationElement]::RootElement.FindAll([System.Windows.Automation.TreeScope]::Children,
                [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ProcessIdProperty, $combo.Current.ProcessId))
            foreach ($w in $wins) { if ($null -eq $it) { $it = $w.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $cond) } }
        }
        if ($null -ne $it) {
            try { $it.GetCurrentPattern([System.Windows.Automation.SelectionItemPattern]::Pattern).Select() } catch { }
        }
        Start-Sleep -Milliseconds 250
        if ((Get-ComboSelectedText $combo) -eq $itemName) {
            # Programmatic Select() leaves WinUI popup open; collapse AFTER selection is confirmed so button Invoke isn't swallowed.
            $ec.Collapse()
            $cDeadline = (Get-Date).AddSeconds(2)
            while ((Get-Date) -lt $cDeadline -and $ec.Current.ExpandCollapseState -eq [System.Windows.Automation.ExpandCollapseState]::Expanded) {
                Start-Sleep -Milliseconds 100
            }
            Start-Sleep -Milliseconds 300
            if ((Get-ComboSelectedText $combo) -eq $itemName) { return }
        }
    }
    throw "Combo selection did not reach '$itemName' (current: '$(Get-ComboSelectedText $combo)')"
}

function Get-AllText([System.Windows.Automation.AutomationElement]$root) {
    $cond = [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ControlTypeProperty, [System.Windows.Automation.ControlType]::Text)
    return (@($root.FindAll([System.Windows.Automation.TreeScope]::Descendants, $cond) | ForEach-Object { $_.Current.Name }) -join " | ")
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
        $btnLabel = (Find-ById $root "TestLabel").Current.Name
        if ($btnLabel -eq "测试连接") { return }
        Start-Sleep -Milliseconds 150
    }
    throw "Timed out waiting for test to return to idle"
}

function Run-TestAndWaitIdle($root, [int]$timeoutMs = 20000) {
    Invoke-Button (Find-ById $root "Test")
    $deadline = (Get-Date).AddMilliseconds($timeoutMs)
    while ((Get-Date) -lt $deadline) {
        $lbl = (Find-ById $root "TestLabel").Current.Name
        $res = (Find-ById $root "TestResult").Current.Name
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
        $last = (Find-ById $root $id).Current.Name
        if ($last -eq $expected) { return $true }
        Start-Sleep -Milliseconds 100
    }
    return ($last -eq $expected)
}

$realBefore = Get-RealHkcuFingerprint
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
    $fxScript = (Resolve-Path (Join-Path $PSScriptRoot "Run-LoopbackFixture.cs")).Path
    $fpsi = [System.Diagnostics.ProcessStartInfo]::new("dotnet")
    $fpsi.UseShellExecute = $false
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
    $psi.Environment["PROXYENV2_DATA_DIR"] = $dataDir
    $psi.Environment["PROXYENV2_ENV_KEY"] = $envSubKey
    $psi.Environment["PROXYENV2_LOOPBACK_TEST_FILE"] = $loopbackJson
    $appProc = [System.Diagnostics.Process]::Start($psi)
    $procs += $appProc

    $d2 = (Get-Date).AddSeconds(45)
    while ((Get-Date) -lt $d2 -and $appProc.MainWindowHandle -eq [IntPtr]::Zero -and -not $appProc.HasExited) {
        Start-Sleep -Milliseconds 300; $appProc.Refresh()
    }
    if ($appProc.MainWindowHandle -eq [IntPtr]::Zero) { throw "App main window did not appear" }
    Start-Sleep -Milliseconds 3500
    $appProc.Refresh()
    $hwnd = $appProc.MainWindowHandle
    $root = [System.Windows.Automation.AutomationElement]::FromHandle($hwnd)

    # Startup must have made zero network connections to proxy or target.
    Start-Sleep -Milliseconds 500
    $st0 = Get-FixtureStats $fixtureDir
    $summary.checks["startupNoConnectionTestNetwork"] = ($st0.httpAccepted -eq 0 -and $st0.socksAccepted -eq 0 -and $st0.targetRequests -eq 0)

    $targetNote = (Find-ById $root "TestTargetNote").Current.Name
    $summary.checks["uiShowsLoopbackTestTargetExplicitly"] = ($targetNote -match "localhost" -and $targetNote -match "回环")
    $summary.checks["buttonLabelIsRealTestConnection"] = ((Find-ById $root "TestLabel").Current.Name -eq "测试连接")

    # Expand Auth expander and set working HTTP proxy credentials, then Apply once to establish saved config & env.
    $authExp = Find-ById $root "AuthPanel"
    $ecp = $authExp.GetCurrentPattern([System.Windows.Automation.ExpandCollapsePattern]::Pattern)
    if ($ecp.Current.ExpandCollapseState -ne [System.Windows.Automation.ExpandCollapseState]::Expanded) { $ecp.Expand() }
    Start-Sleep -Milliseconds 600
    Set-Toggle (Find-ById $root "Socks") $false   # HTTP only for initial draft
    Set-Toggle (Find-ById $root "Auth") $true
    Set-TextValue (Find-ById $root "Username") $fxUser
    Set-TextValue (Find-ById $root "Password") $fxPass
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
    $socksOpt = Find-OptionalById $root "SocksTestResult"
    $socksOffscreen = ($null -eq $socksOpt) -or [bool]$socksOpt.Current.IsOffscreen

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
    Set-TextValue (Find-ById $root "Password") $wrongPw
    Start-Sleep -Milliseconds 300
    Run-TestAndWaitIdle $root
    $authFailText = (Find-ById $root "HttpTestResult").Current.Name
    $uiAllAfterAuthFail = Get-AllText $root
    $summary.checks["uiDraftWrongPasswordShowsAuthFailure"] = ($authFailText -match "认证失败")
    $summary.checks["uiWindowTextNeverShowsPassword"] = (-not $uiAllAfterAuthFail.Contains($wrongPw) -and -not $uiAllAfterAuthFail.Contains($fxPass))
    Set-TextValue (Find-ById $root "Password") $fxPass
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
    Select-ComboItemByName (Find-ById $root "Scheme") "SOCKS5"
    Start-Sleep -Milliseconds 300
    Run-TestAndWaitIdle $root
    $socks5Text = (Find-ById $root "SocksTestResult").Current.Name
    $stLocal5 = Get-FixtureStats $fixtureDir
    $socks5LastAtyp = $stLocal5.socksAtyps[-1]

    Select-ComboItemByName (Find-ById $root "Scheme") "SOCKS5h"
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
    $null = $appProc.CloseMainWindow()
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
    $p2psi.Environment["PROXYENV2_DATA_DIR"] = $dataDir2
    $p2psi.Environment["PROXYENV2_ENV_KEY"] = $envSubKey2
    $p2 = [System.Diagnostics.Process]::Start($p2psi)
    $procs += $p2
    $d3 = (Get-Date).AddSeconds(45)
    while ((Get-Date) -lt $d3 -and $p2.MainWindowHandle -eq [IntPtr]::Zero -and -not $p2.HasExited) {
        Start-Sleep -Milliseconds 300; $p2.Refresh()
    }
    Start-Sleep -Milliseconds 3500
    $p2.Refresh()
    if ($p2.MainWindowHandle -ne [IntPtr]::Zero) {
        $r2 = [System.Windows.Automation.AutomationElement]::FromHandle($p2.MainWindowHandle)
        $tDisabled = -not [bool](Find-ById $r2 "Test").Current.IsEnabled
        $t2Text = Get-AllText $r2
        $summary.checks["isolatedWithoutLoopbackDisablesTestToPreventPublicRequests"] = ($tDisabled -and $t2Text.Contains("防止误发公网请求"))
        $null = $p2.CloseMainWindow()
        $null = $p2.WaitForExit(5000)
    } else { $summary.checks["isolatedWithoutLoopbackDisablesTestToPreventPublicRequests"] = $false }

    $fxStopPath = Join-Path $fixtureDir "stop.signal"
    [System.IO.File]::WriteAllText($fxStopPath, "stop")
    $null = $fixtureProc.WaitForExit(10000)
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
    try {
        if (Test-Path $isoRoot) {
            if (@(Get-ChildItem $isoRoot -Force).Count -eq 0) { Remove-Item $isoRoot -Force -ErrorAction SilentlyContinue }
        }
    } catch { }
    try {
        $pk = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Software\ProxyEnv2.IsolatedTests", $false)
        if ($null -ne $pk) {
            $empty = ($pk.SubKeyCount -eq 0 -and $pk.ValueCount -eq 0)
            $pk.Dispose()
            if ($empty) { [Microsoft.Win32.Registry]::CurrentUser.DeleteSubKey("Software\ProxyEnv2.IsolatedTests", $false) }
        }
    } catch { }

    $realAfter = Get-RealHkcuFingerprint
    $summary.checks["realHkcuEnvironmentUnchanged"] = (($realBefore -join "`n") -eq ($realAfter -join "`n"))
    $summary | ConvertTo-Json -Depth 4 | Set-Content (Join-Path $OutputDir "conn-test-summary.json") -Encoding UTF8
}

$summary | ConvertTo-Json -Depth 4
$failed = @($summary.checks.GetEnumerator() | Where-Object { $_.Value -ne $true })
if ($failed.Count -gt 0) { throw ("UI connection test checks failed: " + (($failed | ForEach-Object { $_.Key }) -join ", ")) }
