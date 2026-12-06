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
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>LSApplicationCategoryType</key>
  <string>public.app-category.productivity</string>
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

# Gatekeeper blocks an ad-hoc-signed DMG downloaded from the internet. Explain the one-line
# quarantine removal next to the app so a first-time installer is never left guessing.
cat > "dmg-staging/初次打开必读.txt" <<'README'
Yania — 初次打开必读 / First Launch

1. 将 Yania.app 拖入右侧的「应用程序 / Applications」文件夹。
   Drag Yania.app into the Applications folder.

2. 首次打开时，macOS 可能提示「无法验证开发者」或「已损坏」，因为本版本未做 Apple 公证。
   If macOS says the app cannot be verified or is damaged, the build is simply not notarized.

3. 打开「终端 / Terminal」，运行下面一行，然后再次打开 Yania：
   Open Terminal, run the following line, then open Yania again:

   xattr -dr com.apple.quarantine /Applications/Yania.app

4. 首次启动会要求选择一个本地 Markdown 知识库目录；选择你自己的笔记文件夹即可。
   On first launch, choose a local Markdown knowledge-base folder to start indexing.
README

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
