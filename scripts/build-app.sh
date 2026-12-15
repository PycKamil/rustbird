#!/bin/sh
# Build Rustbird.app (macOS bundle with the application icon) into
# target/release/Rustbird.app. Ad-hoc signed for local use.
set -eu
cd "$(dirname "$0")/.."

cargo build --release -p rustbird-gui

APP="target/release/Rustbird.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp target/release/rustbird-gui "$APP/Contents/MacOS/rustbird-gui"
cp crates/rustbird-gui/assets/icon.icns "$APP/Contents/Resources/icon.icns"
cp LICENSE NOTICE "$APP/Contents/Resources/"
cp packaging/macos/Info.plist "$APP/Contents/Info.plist"
chmod +x "$APP/Contents/MacOS/rustbird-gui"

codesign --force --deep --sign - "$APP"
touch "$APP"
echo "Built $APP"
