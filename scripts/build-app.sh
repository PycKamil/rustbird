#!/bin/sh
# Build Rustbird.app (macOS bundle with the application icon) into
# target/release/Rustbird.app.
#
# Target:
#   RUSTBIRD_TARGET=TRIPLE       cross-build for that Rust target (e.g.
#                                x86_64-apple-darwin); the app then goes to
#                                target/TRIPLE/release/Rustbird.app
#
# Signing:
#   default                      ad-hoc signature, for local use
#   RUSTBIRD_SIGN_IDENTITY=ID    sign with that identity (e.g. "Developer ID
#                                Application: Name (TEAMID)") using the
#                                hardened runtime + secure timestamp, as
#                                notarization requires
#   RUSTBIRD_SIGN_IDENTITY=-     ad-hoc, but with the hardened runtime (to
#                                test that the app runs under it)
#
# The bundle version is taken from the workspace Cargo.toml, so
# packaging/macos/Info.plist never needs a manual bump.
set -eu
cd "$(dirname "$0")/.."

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
[ -n "$VERSION" ] || { echo "error: no version in Cargo.toml" >&2; exit 1; }

if [ -n "${RUSTBIRD_TARGET:-}" ]; then
    cargo build --release -p rustbird-gui --target "$RUSTBIRD_TARGET"
    OUT_DIR="target/$RUSTBIRD_TARGET/release"
else
    cargo build --release -p rustbird-gui
    OUT_DIR="target/release"
fi

APP="$OUT_DIR/Rustbird.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$OUT_DIR/rustbird-gui" "$APP/Contents/MacOS/rustbird-gui"
cp crates/rustbird-gui/assets/icon.icns "$APP/Contents/Resources/icon.icns"
cp LICENSE NOTICE "$APP/Contents/Resources/"
cp packaging/macos/Info.plist "$APP/Contents/Info.plist"
plutil -replace CFBundleShortVersionString -string "$VERSION" "$APP/Contents/Info.plist"
plutil -replace CFBundleVersion -string "$VERSION" "$APP/Contents/Info.plist"
chmod +x "$APP/Contents/MacOS/rustbird-gui"

if [ -n "${RUSTBIRD_SIGN_IDENTITY:-}" ]; then
    # Hardened runtime; the app needs no runtime exceptions (no JIT, no
    # unsigned libraries), so there is no entitlements file.
    # Ad-hoc signatures cannot carry a secure timestamp.
    if [ "$RUSTBIRD_SIGN_IDENTITY" = "-" ]; then TS="--timestamp=none"; else TS="--timestamp"; fi
    codesign --force --options runtime "$TS" --sign "$RUSTBIRD_SIGN_IDENTITY" "$APP"
    codesign --verify --strict --verbose=2 "$APP"
else
    codesign --force --sign - "$APP"
fi
touch "$APP"
echo "Built $APP ($VERSION)"
