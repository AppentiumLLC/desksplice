#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TRIPLE="$(rustc -vV | awk '/host:/ { print $2 }')"

echo "Building deskspliced release binary for ${TRIPLE}..."
cargo build --release -p desksplice-daemon --manifest-path "${ROOT}/Cargo.toml"

mkdir -p "${ROOT}/apps/desktop/src-tauri/binaries"
cp "${ROOT}/target/release/deskspliced" "${ROOT}/apps/desktop/src-tauri/binaries/deskspliced-${TRIPLE}"

echo "Building DeskSplice installer..."
cd "${ROOT}/apps/desktop"
npm install --no-audit --no-fund
npm run tauri build -- --config src-tauri/tauri.bundle.conf.json
