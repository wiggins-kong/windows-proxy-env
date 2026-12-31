#Requires -Version 5.1
<#
.SYNOPSIS
  Build and package the Rust + GPUI Kit ProxyEnv.exe (Windows x64 native single file) + SHA256.

.DESCRIPTION
  - Reads workspace package version from root Cargo.toml (currently 2.0.0; public tag is v2.0).
  - Builds with `cargo build --release --locked -p proxyenv-app --bin ProxyEnv` into target/release.
  - Produces a single bare ProxyEnv.exe (all icons embedded via resources/proxyenv.rc, manifest from gpui)
    plus ProxyEnv.exe.sha256 ("<HASH>  ProxyEnv.exe`n" ASCII, no BOM, LF). No ZIP, no DLLs, no Assets folder.
  - Overwrites only ProxyEnv.exe and ProxyEnv.exe.sha256 inside -OutputDir (subdirectories such as
    rust-proof are never touched). Never launches the app or touches registry/environment settings.

.EXAMPLE
  powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\package-rust.ps1
.EXAMPLE
  pwsh -NoProfile -File .\scripts\package-rust.ps1 -OutputDir "$env:TEMP\proxyenv-rust-pack" -SkipBuild
#>
[CmdletBinding()]
param(
    [string]$OutputDir = '',
    [switch]$SkipBuild
)

Set-StrictMode -Version 2
$ErrorActionPreference = 'Stop'

if ($PSVersionTable.PSEdition -eq 'Core' -and -not $IsWindows) {
    throw '只能在 Windows 上构建 Windows x64 可执行文件。'
}

$repoRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$manifestPath = Join-Path $repoRoot 'Cargo.toml'
if (-not (Test-Path -LiteralPath $manifestPath -PathType Leaf)) { throw "找不到 Cargo.toml：$manifestPath" }

$tomlText = Get-Content -LiteralPath $manifestPath -Raw -Encoding UTF8
$m = [regex]::Match($tomlText, '(?m)^\s*version\s*=\s*"(\d+\.\d+\.\d+)"')
if (-not $m.Success) { throw '无法从根 Cargo.toml 读取有效的 X.Y.Z 版本号。' }
$version = $m.Groups[1].Value

if ($OutputDir -eq '') { $OutputDir = Join-Path $repoRoot 'dist' }
$outFull = [System.IO.Path]::GetFullPath($OutputDir)
if ($outFull -eq $repoRoot -or $outFull -eq [System.IO.Path]::GetPathRoot($outFull)) {
    throw "OutputDir 不能指向仓库根目录或盘符根：$outFull"
}

# Process-local PATH only (never modifies user/machine PATH).
$cargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
$cmakeBin = Join-Path $env:LOCALAPPDATA 'Programs\CMake\bin'
foreach ($p in @($cargoBin, $cmakeBin)) {
    if ((Test-Path -LiteralPath $p) -and ($env:PATH -split ';') -notcontains $p) {
        $env:PATH = "$p;$env:PATH"
    }
}
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    throw '未找到 cargo（请安装 rustup / stable-x86_64-pc-windows-msvc 工具链）。'
}

if (-not $SkipBuild) {
    Write-Host "正在构建 ProxyEnv v$version（cargo build --release --locked）..."
    $prevEap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        & cargo build --release --locked -p proxyenv-app --bin ProxyEnv --manifest-path $manifestPath
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $prevEap
    }
    if ($code -ne 0) { throw "cargo release 构建失败（退出码 $code）。" }
}

$builtExe = Join-Path $repoRoot 'target\release\ProxyEnv.exe'
if (-not (Test-Path -LiteralPath $builtExe -PathType Leaf)) { throw "找不到构建产物：$builtExe" }

New-Item -ItemType Directory -Path $outFull -Force | Out-Null
$destExe = Join-Path $outFull 'ProxyEnv.exe'
$destSha = Join-Path $outFull 'ProxyEnv.exe.sha256'

$tmpExe = Join-Path $outFull ('.ProxyEnv.' + [guid]::NewGuid().ToString('N') + '.tmp')
Copy-Item -LiteralPath $builtExe -Destination $tmpExe -Force
Move-Item -LiteralPath $tmpExe -Destination $destExe -Force

$hash = (Get-FileHash -LiteralPath $destExe -Algorithm SHA256).Hash.ToUpperInvariant()
$shaText = "$hash  ProxyEnv.exe`n"
$shaBytes = [System.Text.Encoding]::ASCII.GetBytes($shaText)
[System.IO.File]::WriteAllBytes($destSha, $shaBytes)

$fi = [System.Diagnostics.FileVersionInfo]::GetVersionInfo($destExe)
if ($fi.FileVersion -and ($fi.FileVersion.Trim() -notlike "$version*")) {
    throw "内嵌 FileVersion ($($fi.FileVersion)) 与 Cargo.toml 版本 ($version) 不一致。"
}

$sizeBytes = (Get-Item -LiteralPath $destExe).Length
Write-Host ("完成：{0}" -f $destExe)
Write-Host ("大小：{0} 字节（{1:N2} MB）" -f $sizeBytes, ($sizeBytes / 1MB))
Write-Host ("SHA256：{0}" -f $hash)
Write-Host ("校验文件：{0}" -f $destSha)
