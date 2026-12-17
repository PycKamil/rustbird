#!/bin/sh
# Build signed, notarized release artifacts for macOS (Apple Silicon)
# into target/release/dist/. See docs/RELEASING.md.
#
#   scripts/release.sh [--label alpha] [--skip-notarize]
#
# Signing and notarization go through Xcode's distribution pipeline with
# the Apple account signed in to Xcode (cloud-managed Developer ID
# certificate; no local certificate or notarytool credentials needed):
# the Cargo-built app is wrapped in an .xcarchive, exported with method
# developer-id (re-signed with the hardened runtime + timestamp) and
# uploaded to Apple's notary service; the stapled app is then fetched
# with -exportNotarizedApp. The `rustbird` CLI ships inside the app
# (Contents/Helpers/rustbird), so it is signed and notarized with it.
#
# Environment:
#   RUSTBIRD_TEAM_ID   Apple Developer team ID; default: read from the
#                      "Apple Development" certificate in the keychain
#
# Produces, for VERSION from Cargo.toml and an optional -LABEL:
#   Rustbird-VERSION[-LABEL]-macos-arm64.zip          stapled Rustbird.app
#   rustbird-cli-VERSION[-LABEL]-macos-arm64.tar.gz   the app's signed CLI
#   SHA256SUMS.txt
# --skip-notarize stops after a local Developer ID export (not uploaded,
# so the artifacts are signed but Gatekeeper still rejects them).
set -eu
cd "$(dirname "$0")/.."

LABEL=""
NOTARIZE=1
while [ $# -gt 0 ]; do
    case "$1" in
        --label) LABEL="$2"; shift 2 ;;
        --skip-notarize) NOTARIZE=0; shift ;;
        -h|--help) sed -n '2,26p' "$0"; exit 0 ;;
        *) echo "error: unknown argument $1" >&2; exit 2 ;;
    esac
done

[ "$(uname -m)" = "arm64" ] || { echo "error: build on Apple Silicon" >&2; exit 1; }
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
NAME="$VERSION${LABEL:+-$LABEL}"

# Any valid team signature works for the archive; export re-signs it.
DEV_ID=$(security find-identity -v -p codesigning \
    | sed -n 's/.*"\(Apple Development: .*\)"/\1/p' | head -1)
if [ -z "${RUSTBIRD_TEAM_ID:-}" ] && [ -n "$DEV_ID" ]; then
    RUSTBIRD_TEAM_ID=$(security find-certificate -c "$DEV_ID" -p \
        | openssl x509 -noout -subject -nameopt multiline \
        | sed -n 's/^ *organizationalUnitName *= *//p' | head -1)
fi
if [ -z "${RUSTBIRD_TEAM_ID:-}" ]; then
    echo "error: set RUSTBIRD_TEAM_ID, or sign in to Xcode (Settings → Accounts) so an Apple Development certificate exists" >&2
    exit 1
fi
echo "==> Rustbird $NAME, team $RUSTBIRD_TEAM_ID"
if [ -n "$(git status --porcelain)" ]; then
    echo "warning: working tree has uncommitted changes" >&2
fi

DIST="target/release/dist"
WORK="target/release/xcode-release"
rm -rf "$DIST" "$WORK"
mkdir -p "$DIST" "$WORK"

echo "==> Building"
cargo build --release -p rustbird-cli   # the app is built by build-app.sh
scripts/build-app.sh

echo "==> Archiving"
ARCHIVE="$WORK/Rustbird.xcarchive"
APP="$ARCHIVE/Products/Applications/Rustbird.app"
mkdir -p "$(dirname "$APP")"
cp -R target/release/Rustbird.app "$APP"
mkdir -p "$APP/Contents/Helpers"
cp target/release/rustbird "$APP/Contents/Helpers/rustbird"
SIGN="${DEV_ID:--}"
codesign --force --options runtime --timestamp=none --identifier org.rustbird.cli \
    --sign "$SIGN" "$APP/Contents/Helpers/rustbird"
codesign --force --options runtime --timestamp=none --sign "$SIGN" "$APP"
cat > "$ARCHIVE/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>ApplicationProperties</key>
	<dict>
		<key>ApplicationPath</key><string>Applications/Rustbird.app</string>
		<key>Architectures</key><array><string>arm64</string></array>
		<key>CFBundleIdentifier</key><string>org.rustbird.Rustbird</string>
		<key>CFBundleShortVersionString</key><string>$VERSION</string>
		<key>CFBundleVersion</key><string>$VERSION</string>
		<key>Team</key><string>$RUSTBIRD_TEAM_ID</string>
	</dict>
	<key>ArchiveVersion</key><integer>2</integer>
	<key>CreationDate</key><date>$(date -u +%Y-%m-%dT%H:%M:%SZ)</date>
	<key>Name</key><string>Rustbird</string>
	<key>SchemeName</key><string>Rustbird</string>
</dict>
</plist>
EOF
if [ "$NOTARIZE" = 1 ]; then DEST=upload; else DEST=export; fi
cat > "$WORK/ExportOptions.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>method</key><string>developer-id</string>
	<key>destination</key><string>$DEST</string>
	<key>signingStyle</key><string>automatic</string>
	<key>teamID</key><string>$RUSTBIRD_TEAM_ID</string>
</dict>
</plist>
EOF

if [ "$NOTARIZE" = 1 ]; then
    echo "==> Signing with Developer ID and uploading for notarization"
else
    echo "==> Signing with Developer ID"
fi
if ! xcodebuild -exportArchive -archivePath "$ARCHIVE" \
    -exportOptionsPlist "$WORK/ExportOptions.plist" -exportPath "$WORK/export" \
    -allowProvisioningUpdates > "$WORK/export.log" 2>&1; then
    tail -20 "$WORK/export.log" >&2
    echo "error: export failed (full log: $WORK/export.log)" >&2
    exit 1
fi

if [ "$NOTARIZE" = 1 ]; then
    echo "==> Waiting for notarization (usually a few minutes)"
    i=0
    until xcodebuild -exportNotarizedApp -archivePath "$ARCHIVE" \
        -exportPath "$WORK/notarized" > "$WORK/notarized.log" 2>&1; do
        i=$((i + 1))
        if grep -qiE "invalid|rejected" "$WORK/notarized.log"; then
            tail -20 "$WORK/notarized.log" >&2
            echo "error: notarization was rejected (log: $WORK/notarized.log)" >&2
            exit 1
        fi
        if [ "$i" -ge 90 ]; then
            echo "error: still not notarized after 30 minutes; rerun later:" >&2
            echo "  xcodebuild -exportNotarizedApp -archivePath $ARCHIVE -exportPath $WORK/notarized" >&2
            exit 1
        fi
        sleep 20
    done
    OUT="$WORK/notarized/Rustbird.app"
    xcrun stapler validate "$OUT"
    echo "==> Gatekeeper assessment"
    spctl --assess --type execute --verbose=2 "$OUT"
else
    OUT="$WORK/export/Rustbird.app"
    echo "==> Not notarized (--skip-notarize)"
fi
codesign --verify --deep --strict "$OUT"
codesign -dvv "$OUT" 2>&1 | grep -m1 "^Authority=" | sed 's/^/    /'

echo "==> Packaging"
ditto -c -k --keepParent "$OUT" "$DIST/Rustbird-$NAME-macos-arm64.zip"
tar -C "$OUT/Contents/Helpers" -czf "$DIST/rustbird-cli-$NAME-macos-arm64.tar.gz" rustbird
(cd "$DIST" && shasum -a 256 ./*.zip ./*.tar.gz | sed 's| \./| |' > SHA256SUMS.txt)
cat "$DIST/SHA256SUMS.txt"
echo "==> Done: $DIST"
