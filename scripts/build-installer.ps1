param([string]$SourceDir = "")
$ErrorActionPreference = "Stop"

$root = Split-Path -Parent $PSScriptRoot
$cargoToml = Get-Content (Join-Path $root "Cargo.toml") -Raw
$versionMatch = [regex]::Match($cargoToml, '(?ms)\[workspace\.package\].*?version\s*=\s*"([^"]+)"')
$version = if ($versionMatch.Success) { $versionMatch.Groups[1].Value } else { "0.2.0" }

$sourceDir = if ([string]::IsNullOrWhiteSpace($SourceDir)) { Join-Path $root "dist\Pi-Wm-Rust-windows-x64" } else { $SourceDir }
$iconFile = Join-Path $root "assets\wuming-clover.ico"
$nsiFile = Join-Path $root "installer\pi-wm-setup.nsi"
$outFile = Join-Path $root "dist\Pi-Wm-$version-Setup-x64.exe"

if (-not (Test-Path (Join-Path $sourceDir "wuming-desktop.exe"))) {
    throw "未找到已打包的 wuming-desktop.exe：$sourceDir"
}
if (-not (Test-Path $iconFile)) {
    throw "未找到应用图标：$iconFile"
}

function Find-MakeNsis {
    $cmd = Get-Command makensis -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }

    $candidates = @(
        "C:\Program Files (x86)\NSIS\makensis.exe",
        "C:\Program Files\NSIS\makensis.exe"
    )
    foreach ($p in $candidates) {
        if (Test-Path $p) { return $p }
    }

    $ebCache = Join-Path $env:LOCALAPPDATA "electron-builder\Cache"
    if (Test-Path $ebCache) {
        $found = Get-ChildItem $ebCache -Recurse -Filter "makensis.exe" -ErrorAction SilentlyContinue |
            Sort-Object LastWriteTime -Descending |
            Select-Object -First 1
        if ($found) { return $found.FullName }
    }

    throw "未找到 NSIS (makensis.exe)，请先安装 NSIS 3。"
}

$makensis = Find-MakeNsis
Write-Host "使用 NSIS 编译器: $makensis"
Write-Host "版本: $version"
Write-Host "源目录: $sourceDir"
Write-Host "输出安装包: $outFile"

& $makensis `
    /INPUTCHARSET UTF8 `
    "/DAPP_VERSION=$version" `
    "/DSOURCE_DIR=$sourceDir" `
    "/DICON_FILE=$iconFile" `
    "/DOUTPUT_FILE=$outFile" `
    $nsiFile

if ($LASTEXITCODE -ne 0) {
    throw "NSIS 编译安装包失败，退出码: $LASTEXITCODE"
}

$info = Get-Item $outFile
$sizeMB = [math]::Round($info.Length / 1MB, 2)
Write-Host "=== 标准 Windows 安装包已生成 ==="
Write-Host "路径: $($info.FullName)"
Write-Host "大小: $sizeMB MB"
