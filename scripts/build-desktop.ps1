$ErrorActionPreference = "Stop"

$Root = Resolve-Path (Join-Path $PSScriptRoot "..")
$Triple = (rustc -vV | Select-String "host:").ToString().Split(" ")[1].Trim()

Write-Host "Building onedesktopd release binary for $Triple..."
cargo build --release -p onedesktop-daemon --manifest-path (Join-Path $Root "Cargo.toml")

$BinDir = Join-Path $Root "apps/desktop/src-tauri/binaries"
New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
Copy-Item (Join-Path $Root "target/release/onedesktopd.exe") (Join-Path $BinDir "onedesktopd-$Triple.exe")

Write-Host "Building OneDesktop Windows installer..."
Set-Location (Join-Path $Root "apps/desktop")
npm install --no-audit --no-fund
npm run tauri build -- --config src-tauri/tauri.bundle.conf.json
