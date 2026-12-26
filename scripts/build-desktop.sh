#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TRIPLE="$(rustc -vV | awk '/host:/ { print $2 }')"

echo "Building onedesktopd release binary for ${TRIPLE}..."
cargo build --release -p onedesktop-daemon --manifest-path "${ROOT}/Cargo.toml"

mkdir -p "${ROOT}/apps/desktop/src-tauri/binaries"
cp "${ROOT}/target/release/onedesktopd" "${ROOT}/apps/desktop/src-tauri/binaries/onedesktopd-${TRIPLE}"

echo "Building OneDesktop installer..."
cd "${ROOT}/apps/desktop"
npm install --no-audit --no-fund
npm run tauri build -- --config src-tauri/tauri.bundle.conf.json
