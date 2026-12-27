#!/usr/bin/env zsh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${ROOT}/target/notarize"
ARCHIVE="${OUT}/DeskSplice.xcarchive"
APP_SRC="${ROOT}/apps/desktop/src-tauri/target/release/bundle/macos/DeskSplice.app"
VERSION="${1:-0.1.1}"
TEAM_ID="4GAP4FSZZS"

if [[ "${2:-}" != "--resume" ]]; then
  export PATH="$HOME/.cargo/bin:$PATH"
  "${ROOT}/scripts/build-desktop.sh"

  rm -rf "${OUT}"
  mkdir -p "${ARCHIVE}/Products/Applications"
  cp -R "${APP_SRC}" "${ARCHIVE}/Products/Applications/DeskSplice.app"

  # Sign nested sidecar and app with local Apple Development identity first so xcarchive is valid for re-signing.
  cat > "${ARCHIVE}/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>ApplicationProperties</key>
  <dict>
    <key>ApplicationPath</key>
    <string>Applications/DeskSplice.app</string>
    <key>Architectures</key>
    <array>
      <string>arm64</string>
    </array>
    <key>CFBundleIdentifier</key>
    <string>com.desksplice.app</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${VERSION}</string>
    <key>SigningIdentity</key>
    <string>Apple Development: Md Shajib Sharir (${TEAM_ID})</string>
    <key>Team</key>
    <string>${TEAM_ID}</string>
  </dict>
  <key>ArchiveVersion</key>
  <integer>2</integer>
  <key>CreationDate</key>
  <date>$(date -u +"%Y-%m-%dT%H:%M:%SZ")</date>
  <key>Name</key>
  <string>DeskSplice</string>
  <key>SchemeName</key>
  <string>DeskSplice</string>
</dict>
</plist>
PLIST

  echo "Signing with Appentium LLC Developer ID (${TEAM_ID}) and uploading to Apple Notary Service..."
  xcodebuild -exportArchive \
    -archivePath "${ARCHIVE}" \
    -exportOptionsPlist "${ROOT}/scripts/ExportOptions.plist" \
    -exportPath "${OUT}/upload" \
    -allowProvisioningUpdates
fi

echo "Waiting for Apple notarization..."
for attempt in {1..120}; do
  if xcodebuild -exportNotarizedApp -archivePath "${ARCHIVE}" -exportPath "${OUT}/notarized" > "${OUT}/notarize.log" 2>&1; then
    break
  fi
  grep -qE "is processing|timed out|NSURLErrorDomain" "${OUT}/notarize.log" || { cat "${OUT}/notarize.log"; exit 1; }
  sleep 15
done

NOTARIZED_APP="${OUT}/notarized/DeskSplice.app"
[[ -d "${NOTARIZED_APP}" ]] || { echo "Notarization did not complete; check ${OUT}/notarize.log"; exit 1; }

xcrun stapler validate "${NOTARIZED_APP}"
spctl --assess --type execute --verbose "${NOTARIZED_APP}"

DMG_PATH="${OUT}/DeskSplice_${VERSION}_aarch64.dmg"
rm -f "${DMG_PATH}"
hdiutil create -volname "DeskSplice" -srcfolder "${NOTARIZED_APP}" -ov -format UDZO "${DMG_PATH}"
echo "Notarized DMG ready: ${DMG_PATH}"
