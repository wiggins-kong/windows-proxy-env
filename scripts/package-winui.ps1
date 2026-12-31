#Requires -Version 5.1
<#
.SYNOPSIS
  Build and package ProxyEnv WinUI 3 (Windows x64 self-contained, unpackaged) into a ZIP + SHA256.

.DESCRIPTION
  - Reads <Version> from src/ProxyEnv.App/ProxyEnv.App.csproj (currently 2.0.0); public tag is v2.0.
  - Uses `dotnet build -c Release` (not `dotnet publish`, which omits App.xbf / MainWindow.xbf / ProxyEnv.App.pri here).
  - Builds into a fresh per-run staging directory via --artifacts-path, so src/ProxyEnv.App/bin and obj
    (and dist/winui2 used by local verification) are never touched or overwritten.
  - Produces ProxyEnv-<Version>-win-x64.zip (top folder ProxyEnv/, no .pdb, ordinal-sorted entries and fixed
    timestamps so repacking identical files gives identical bytes) and .zip.sha256 ("<hash>  <file>\n").
  - Never overwrites existing output files (fails if ZIP or .sha256 already exists). Always cleans up its
    own staging directory on success or failure. Never runs the app or touches proxy/autostart settings.

.EXAMPLE
  powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\package-winui.ps1
.EXAMPLE
  pwsh -NoProfile -File .\scripts\package-winui.ps1 -OutputRoot "$env:TEMP\proxyenv-pack-check"
#>
[CmdletBinding()]
param(
    [string]$OutputRoot = ''
)

Set-StrictMode -Version 2
$ErrorActionPreference = 'Stop'

if ($PSVersionTable.PSEdition -eq 'Core' -and -not $IsWindows) {
    throw 'WinUI 3 包只能在 Windows 上构建。'
}

Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem

$repoRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$csprojPath = Join-Path $repoRoot 'src\ProxyEnv.App\ProxyEnv.App.csproj'
if (-not (Test-Path -LiteralPath $csprojPath -PathType Leaf)) { throw "找不到项目文件：$csprojPath" }

$csprojXml = [xml](Get-Content -LiteralPath $csprojPath -Raw -Encoding UTF8)
$versionNodes = @($csprojXml.SelectNodes('/Project/PropertyGroup/Version') | ForEach-Object { $_.InnerText.Trim() } | Where-Object { $_ -ne '' })
if ($versionNodes.Count -eq 0 -or $versionNodes[0] -notmatch '^\d+\.\d+\.\d+$') {
    throw "必须先在 ProxyEnv.App.csproj 中声明有效的 <Version>X.Y.Z</Version>（当前读取结果：$($versionNodes -join ', ')）。"
}
$version = $versionNodes[0]

if ($OutputRoot -eq '') { $OutputRoot = Join-Path $repoRoot 'dist\winui2-release' }
$outFull = [System.IO.Path]::GetFullPath($OutputRoot)
$srcFull = Join-Path $repoRoot 'src'
if ($outFull -eq $repoRoot -or $outFull -eq [System.IO.Path]::GetPathRoot($outFull) -or
    $outFull -eq $srcFull -or $outFull.StartsWith($srcFull + '\', [System.StringComparison]::OrdinalIgnoreCase)) {
    throw "OutputRoot 不能指向仓库根目录、盘符根或 src 目录：$outFull"
}

$zipName = "ProxyEnv-$version-win-x64.zip"
$shaName = "$zipName.sha256"
$destZip = Join-Path $outFull $zipName
$destSha = Join-Path $outFull $shaName
if (Test-Path -LiteralPath $destZip) { throw "输出已存在，拒绝覆盖：$destZip（请换新的 -OutputRoot 或先自行移走旧文件）。" }
if (Test-Path -LiteralPath $destSha) { throw "输出已存在，拒绝覆盖：$destSha（请换新的 -OutputRoot 或先自行移走旧文件）。" }

New-Item -ItemType Directory -Path $outFull -Force | Out-Null
$stagingDir = Join-Path $outFull ('staging-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $stagingDir | Out-Null
$outFullNormalized = $outFull.TrimEnd('\')

try {
    $artifactsDir = Join-Path $stagingDir 'artifacts'
    $buildDir = Join-Path $stagingDir 'build'
    Write-Host "使用 csproj 源版本 $version；隔离构建到本次暂存目录（不影响 src 下 bin/obj 或 dist/winui2）。"

    $prevEap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        & dotnet build $csprojPath -c Release --artifacts-path $artifactsDir -o $buildDir -p:Version=$version -nr:false
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $prevEap
    }
    if ($code -ne 0) { throw "dotnet build 失败（退出码 $code）。" }

    $required = @(
        'ProxyEnv.App.exe',
        'App.xbf',
        'MainWindow.xbf',
        'ProxyEnv.App.pri',
        'ProxyEnv.App.deps.json',
        'ProxyEnv.App.runtimeconfig.json',
        'Microsoft.WindowsAppRuntime.dll',
        'Microsoft.WinUI.dll',
        'Assets\ProxyEnv.ico',
        'Assets\ProxyEnv.TrayOn.ico',
        'Assets\ProxyEnv.TrayOff.ico',
        'Assets\ProxyEnv.png'
    )
    foreach ($rel in $required) {
        if (-not (Test-Path -LiteralPath (Join-Path $buildDir $rel) -PathType Leaf)) {
            throw "构建产物缺少必需文件：$rel"
        }
    }

    $pkgDir = Join-Path (Join-Path $stagingDir 'pkg') 'ProxyEnv'
    $files = @(Get-ChildItem -LiteralPath $buildDir -Recurse -File -Force | Where-Object { $_.Extension -ne '.pdb' })
    foreach ($f in $files) {
        if (($f.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
            throw "构建产物包含重解析点文件，拒绝打包：$($f.FullName)"
        }
        $rel = $f.FullName.Substring($buildDir.Length).TrimStart('\')
        $dest = Join-Path $pkgDir $rel
        $parent = [System.IO.Path]::GetDirectoryName($dest)
        if (-not (Test-Path -LiteralPath $parent)) { New-Item -ItemType Directory -Path $parent -Force | Out-Null }
        Copy-Item -LiteralPath $f.FullName -Destination $dest
    }

    $relPaths = @($files | ForEach-Object { $_.FullName.Substring($buildDir.Length).TrimStart('\').Replace('\', '/') })
    [Array]::Sort($relPaths, [System.StringComparer]::Ordinal)

    $zipInStaging = Join-Path $stagingDir $zipName
    $fixedTime = [System.DateTimeOffset]::new(2026, 1, 1, 0, 0, 0, [System.TimeSpan]::Zero)
    $fs = [System.IO.File]::Open($zipInStaging, [System.IO.FileMode]::CreateNew, [System.IO.FileAccess]::Write)
    try {
        $zip = New-Object System.IO.Compression.ZipArchive($fs, [System.IO.Compression.ZipArchiveMode]::Create)
        try {
            foreach ($rel in $relPaths) {
                $entry = $zip.CreateEntry("ProxyEnv/$rel", [System.IO.Compression.CompressionLevel]::Optimal)
                $entry.LastWriteTime = $fixedTime
                $inStream = [System.IO.File]::OpenRead((Join-Path $buildDir $rel))
                try {
                    $outStream = $entry.Open()
                    try { $inStream.CopyTo($outStream) } finally { $outStream.Dispose() }
                } finally { $inStream.Dispose() }
            }
        } finally { $zip.Dispose() }
    } finally { $fs.Dispose() }

    $hash = (Get-FileHash -LiteralPath $zipInStaging -Algorithm SHA256).Hash.ToLowerInvariant()
    $shaInStaging = Join-Path $stagingDir $shaName
    [System.IO.File]::WriteAllBytes($shaInStaging, [System.Text.Encoding]::ASCII.GetBytes("$hash  $zipName`n"))

    # overwrite=$false: only brand-new destination files are created.
    [System.IO.File]::Copy($zipInStaging, $destZip, $false)
    [System.IO.File]::Copy($shaInStaging, $destSha, $false)

    $placedHash = (Get-FileHash -LiteralPath $destZip -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($placedHash -ne $hash) { throw "落盘 ZIP 哈希校验失败：$destZip" }

    Write-Host ''
    Write-Host '打包完成（未运行应用，未写环境变量或自启项）：'
    Write-Host "  版本        : $version（公开标签 v2.0）"
    Write-Host "  ZIP         : $destZip"
    Write-Host "  SHA256 文件 : $destSha"
    Write-Host "  SHA256      : $hash"
    Write-Host ("  大小 / 文件 : {0:N2} MB / {1} 个文件（不含 .pdb）" -f ((Get-Item -LiteralPath $destZip).Length / 1MB), $relPaths.Count)
} finally {
    $stagingFull = [System.IO.Path]::GetFullPath($stagingDir)
    $leaf = [System.IO.Path]::GetFileName($stagingFull.TrimEnd('\'))
    if ($stagingFull.StartsWith($outFullNormalized + '\', [System.StringComparison]::OrdinalIgnoreCase) -and
        $leaf -match '^staging-[0-9a-f]{32}$' -and (Test-Path -LiteralPath $stagingFull)) {
        Remove-Item -LiteralPath $stagingFull -Recurse -Force -ErrorAction SilentlyContinue
    }
}
