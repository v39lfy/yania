#!/usr/bin/env bash
# Package a compiled `yania` binary as a macOS .app bundle inside a compressed .dmg.
#
# Usage: package-macos-app.sh <version> <binary-path> <dmg-name>
#   version       bundle version string (e.g. 0.1.0, or 0.1.0-rc.1)
#   binary-path   path to the compiled `yania` executable
#   dmg-name      target dmg name inside dist/
set -euo pipefail

version="${1:?usage: package-macos-app.sh <version> <binary-path> <dmg-name>}"
binary="${2:?usage: package-macos-app.sh <version> <binary-path> <dmg-name>}"
dmg_name="${3:?usage: package-macos-app.sh <version> <binary-path> <dmg-name>}"

if [[ ! -f "$binary" ]]; then
    echo "error: binary not found: $binary" >&2
    exit 1
fi

icon="assets/AppIcon.icns"
if [[ ! -f "$icon" ]]; then
    echo "error: app icon not found: $icon" >&2
    exit 1
fi

# Clean previous artifacts so a failed partial run cannot linger in dist/.
rm -rf Yania.app dist dmg-staging
mkdir -p Yania.app/Contents/MacOS Yania.app/Contents/Resources dist
cp "$binary" Yania.app/Contents/MacOS/yania
chmod +x Yania.app/Contents/MacOS/yania

# The Finder/Dock icon. CFBundleIconFile below refers to this file without its extension.
cp "$icon" Yania.app/Contents/Resources/AppIcon.icns

cat > Yania.app/Contents/Info.plist <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key>
  <string>Yania</string>
  <key>CFBundleDisplayName</key>
  <string>Yania</string>
  <key>CFBundleIdentifier</key>
  <string>app.yania.desktop</string>
  <key>CFBundleExecutable</key>
  <string>yania</string>
  <key>CFBundleIconFile</key>
  <string>AppIcon</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>${version}</string>
  <key>CFBundleVersion</key>
  <string>${version}</string>
  <key>LSMinimumSystemVersion</key>
  <string>13.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
</dict>
</plist>
PLIST

# Ad-hoc signature (no Developer ID required for an unsigned distribution).
codesign --force --deep --sign - Yania.app

# Stage a clean mount source: the app plus a symlink to /Applications, so the mounted
# volume supports the usual drag-Yania.app-to-Applications install gesture.
mkdir -p dmg-staging
cp -R Yania.app dmg-staging/
ln -s /Applications dmg-staging/Applications

# Native compressed read-only disk image; no third-party tooling involved.
hdiutil create \
  -volname "Yania ${version}" \
  -srcfolder dmg-staging \
  -ov \
  -format UDZO \
  "dist/${dmg_name}"

# Do not leave the staging tree behind.
rm -rf dmg-staging

echo "packaged: dist/${dmg_name}"
