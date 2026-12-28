param(
    [switch]$SyncWebUi,
    [switch]$SkipInstaller
)

$ErrorActionPreference = "Stop"

$root = Split-Path -Parent $PSScriptRoot
$cargoToml = Get-Content (Join-Path $root "Cargo.toml") -Raw
$versionMatch = [regex]::Match($cargoToml, '(?ms)\[workspace\.package\].*?version\s*=\s*"([^"]+)"')
$version = if ($versionMatch.Success) { $versionMatch.Groups[1].Value } else { "0.2.0" }

$releaseDir = Join-Path $root "target\release"
$distRoot = Join-Path $root "dist"
$distDir = Join-Path $distRoot "Pi-Wm-Rust-windows-x64"

if ($SyncWebUi) {
    $webDist = Join-Path (Split-Path -Parent $root) "wuming-web\apps\web\dist"
    $webTarget = Join-Path $root "assets\web-ui"
    if (-not (Test-Path (Join-Path $webDist "index.html"))) {
        throw "未找到前端构建产物：$webDist（请先在 wuming-web 中运行 npm run build --workspace @wuming/web）"
    }
    if (Test-Path $webTarget) {
        Remove-Item -LiteralPath $webTarget -Recurse -Force
    }
    New-Item -ItemType Directory -Force -Path $webTarget | Out-Null
    Copy-Item -Path (Join-Path $webDist "*") -Destination $webTarget -Recurse -Force
    Write-Host "已清空并同步干净的前端静态资源到: $webTarget"
}

if (Test-Path $distDir) {
    Remove-Item -LiteralPath $distDir -Recurse -Force
}
New-Item -ItemType Directory -Force -Path $distDir | Out-Null

Copy-Item (Join-Path $releaseDir "wuming-desktop.exe") (Join-Path $distDir "wuming-desktop.exe") -Force
Copy-Item (Join-Path $releaseDir "wuming.exe") (Join-Path $distDir "wuming.exe") -Force
Copy-Item (Join-Path $root "README.md") (Join-Path $distDir "README.md") -Force
foreach ($extra in @("LICENSE", "THIRD_PARTY_NOTICES.md")) {
    $src = Join-Path $root $extra
    if (Test-Path $src) {
        Copy-Item $src (Join-Path $distDir $extra) -Force
    }
}
$legacyNotice = Join-Path $root "crates\wuming-pi-dive\THIRD_PARTY_NOTICES.md"
if (-not (Test-Path (Join-Path $distDir "THIRD_PARTY_NOTICES.md")) -and (Test-Path $legacyNotice)) {
    Copy-Item $legacyNotice (Join-Path $distDir "THIRD_PARTY_NOTICES.md") -Force
}

$shortcutScript = @'
$ErrorActionPreference = "Stop"
$dir = Split-Path -Parent $MyInvocation.MyCommand.Path
$exe = Join-Path $dir "wuming-desktop.exe"
$desktop = [Environment]::GetFolderPath("Desktop")
$lnk = Join-Path $desktop "Pi-Wm Rust.lnk"

$wsh = New-Object -ComObject WScript.Shell
$sc = $wsh.CreateShortcut($lnk)
$sc.TargetPath = $exe
$sc.WorkingDirectory = $dir
$sc.Description = "Pi-Wm 纯 Rust 本地优先 AI 编程工作台"
$sc.Save()
Write-Host "已创建桌面快捷方式: $lnk"
'@
Set-Content -Path (Join-Path $distDir "create-desktop-shortcut.ps1") -Value $shortcutScript -Encoding UTF8

$portableZip = Join-Path $distRoot "Pi-Wm-$version-windows-x64-portable.zip"
if (Test-Path $portableZip) {
    Remove-Item -LiteralPath $portableZip -Force
}
Compress-Archive -Path (Join-Path $distDir "*") -DestinationPath $portableZip -CompressionLevel Optimal

$files = Get-ChildItem $distDir | Select-Object Name, @{N='SizeMB';E={[math]::Round($_.Length/1MB,2)}}
Write-Host "=== Windows 便携发行包已生成: $distDir ==="
$files | Format-Table -AutoSize
Write-Host "便携压缩包: $portableZip ($([math]::Round((Get-Item $portableZip).Length/1MB,2)) MB)"

$hashTargets = @($portableZip)
$installerScript = Join-Path $PSScriptRoot "build-installer.ps1"
if (-not $SkipInstaller -and (Test-Path $installerScript)) {
    & $installerScript -SourceDir $distDir
    $setupExe = Join-Path $distRoot "Pi-Wm-$version-Setup-x64.exe"
    if (Test-Path $setupExe) {
        $hashTargets = @($setupExe, $portableZip)
    }
}

$shaFile = Join-Path $distRoot "Pi-Wm-$version-windows-x64.sha256"
$shaLines = foreach ($f in $hashTargets) {
    $h = (Get-FileHash -Path $f -Algorithm SHA256).Hash.ToLowerInvariant()
    "$h  $(Split-Path -Leaf $f)"
}
Set-Content -Path $shaFile -Value $shaLines -Encoding ASCII
Write-Host "=== SHA-256 校验文件已生成: $shaFile ==="
$shaLines | ForEach-Object { Write-Host "  $_" }
