# Builds the CardBox binaries and the Windows installers into dist/:
#   - CardBox-Setup.exe : the single-file, per-user graphical installer
#   - CardBox.msi        : the per-machine MSI, for silent/managed installs
#
# Needs the Rust toolchain and, for the MSI, the WiX v5 dotnet tool:
#   dotnet tool install --global wix --version 5.0.2
# Run from anywhere:  powershell -ExecutionPolicy Bypass -File scripts\build-installer.ps1

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$rel  = Join-Path $root "target\release"
$dist = Join-Path $root "dist"
New-Item -ItemType Directory -Force -Path $dist | Out-Null

Write-Host "==> Building binaries (release)"
cargo build --release --manifest-path (Join-Path $root "Cargo.toml") -p cardbox -p cardbox-gui
if ($LASTEXITCODE -ne 0) { throw "building the binaries failed" }

Write-Host "==> Building installer .exe (it embeds the binaries)"
$env:CARDBOX_PAYLOAD_DIR = $rel
cargo build --release --manifest-path (Join-Path $root "Cargo.toml") -p cardbox-installer
if ($LASTEXITCODE -ne 0) { throw "building the installer failed" }
Copy-Item (Join-Path $rel "cardbox-installer.exe") (Join-Path $dist "CardBox-Setup.exe") -Force

Write-Host "==> Building .msi (WiX)"
$wix = Join-Path $env:USERPROFILE ".dotnet\tools\wix.exe"
if (-not (Test-Path $wix)) { $wix = "wix" }
& $wix build (Join-Path $root "packaging\windows\cardbox.wxs") -arch x64 `
    -bindpath $rel -bindpath (Join-Path $root "assets") `
    -o (Join-Path $dist "CardBox.msi")
if ($LASTEXITCODE -ne 0) { throw "wix build failed" }

Write-Host "==> Done. Artifacts in $dist :"
Get-ChildItem $dist | Select-Object Name, @{ N = 'MB'; E = { [math]::Round($_.Length / 1MB, 1) } } | Format-Table -AutoSize
