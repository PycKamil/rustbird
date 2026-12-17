#!/bin/sh
# Build signed, notarized release artifacts for macOS (Apple Silicon and
# Intel) into target/release/dist/. See docs/RELEASING.md.
#
#   scripts/release.sh [--label alpha] [--arch arm64|x86_64] [--skip-notarize]
#
# Signing and notarization go through Xcode's distribution pipeline with
# the Apple account signed in to Xcode (cloud-managed Developer ID
# certificate; no local certificate or notarytool credentials needed):
# each Cargo-built app is wrapped in an .xcarchive, exported with method
# developer-id (re-signed with the hardened runtime + timestamp) and
# uploaded to Apple's notary service; the stapled app is then fetched
# with -exportNotarizedApp. The `rustbird` CLI ships inside the app
# (Contents/Helpers/rustbird), so it is signed and notarized with it.
# Both architectures are uploaded before waiting, so they notarize in
# parallel. The Intel build is cross-compiled (rustup target
# x86_64-apple-darwin).
#
# Environment:
#   RUSTBIRD_TEAM_ID   Apple Developer team ID; default: read from the
#                      "Apple Development" certificate in the keychain
#
# Produces, for VERSION from Cargo.toml, an optional -LABEL and each
# ARCH (arm64, x86_64; --arch builds only one):
#   Rustbird-VERSION[-LABEL]-macos-ARCH.zip          stapled Rustbird.app
#   rustbird-cli-VERSION[-LABEL]-macos-ARCH.tar.gz   the app's signed CLI
#   SHA256SUMS-macos.txt
# --skip-notarize stops after a local Developer ID export (not uploaded,
# so the artifacts are signed but Gatekeeper still rejects them).
set -eu
cd "$(dirname "$0")/.."

LABEL=""
NOTARIZE=1
ARCHS="arm64 x86_64"
while [ $# -gt 0 ]; do
    case "$1" in
        --label) LABEL="$2"; shift 2 ;;
        --arch)
            case "$2" in
                arm64|x86_64) ARCHS="$2" ;;
                *) echo "error: --arch must be arm64 or x86_64" >&2; exit 2 ;;
            esac
            shift 2 ;;
        --skip-notarize) NOTARIZE=0; shift ;;
        -h|--help) sed -n '2,29p' "$0"; exit 0 ;;
        *) echo "error: unknown argument $1" >&2; exit 2 ;;
    esac
done

rust_target() {
    case "$1" in
        arm64) echo aarch64-apple-darwin ;;
        x86_64) echo x86_64-apple-darwin ;;
    esac
}

[ "$(uname -m)" = "arm64" ] || { echo "error: build on Apple Silicon" >&2; exit 1; }
for ARCH in $ARCHS; do
    T=$(rust_target "$ARCH")
    if ! rustup target list --installed | grep -qx "$T"; then
        echo "error: Rust target $T is not installed; run: rustup target add $T" >&2
        exit 1
    fi
done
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
echo "==> Rustbird $NAME ($ARCHS), team $RUSTBIRD_TEAM_ID"
if [ -n "$(git status --porcelain)" ]; then
    echo "warning: working tree has uncommitted changes" >&2
fi

DIST="target/release/dist"
WORK="target/release/xcode-release"
rm -rf "$DIST" "$WORK"
mkdir -p "$DIST" "$WORK"
if [ "$NOTARIZE" = 1 ]; then DEST=upload; else DEST=export; fi

# Build the app for $1 and wrap it in $WORK/$1/Rustbird.xcarchive.
build_archive() {
    arch=$1
    target=$(rust_target "$arch")
    out="target/$target/release"
    echo "==> Building $arch ($target)"
    cargo build --release -p rustbird-cli --target "$target"   # the app is built by build-app.sh
    RUSTBIRD_TARGET="$target" scripts/build-app.sh

    echo "==> Archiving $arch"
    archive="$WORK/$arch/Rustbird.xcarchive"
    app="$archive/Products/Applications/Rustbird.app"
    mkdir -p "$(dirname "$app")"
    cp -R "$out/Rustbird.app" "$app"
    mkdir -p "$app/Contents/Helpers"
    cp "$out/rustbird" "$app/Contents/Helpers/rustbird"
    sign="${DEV_ID:--}"
    codesign --force --options runtime --timestamp=none --identifier org.rustbird.cli \
        --sign "$sign" "$app/Contents/Helpers/rustbird"
    codesign --force --options runtime --timestamp=none --sign "$sign" "$app"
    cat > "$archive/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>ApplicationProperties</key>
	<dict>
		<key>ApplicationPath</key><string>Applications/Rustbird.app</string>
		<key>Architectures</key><array><string>$arch</string></array>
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
}

# Re-sign $WORK/$1's archive with Developer ID (and upload it).
export_archive() {
    arch=$1
    if [ "$NOTARIZE" = 1 ]; then
        echo "==> Signing $arch with Developer ID and uploading for notarization"
    else
        echo "==> Signing $arch with Developer ID"
    fi
    if ! xcodebuild -exportArchive -archivePath "$WORK/$arch/Rustbird.xcarchive" \
        -exportOptionsPlist "$WORK/ExportOptions.plist" -exportPath "$WORK/$arch/export" \
        -allowProvisioningUpdates > "$WORK/$arch/export.log" 2>&1; then
        tail -20 "$WORK/$arch/export.log" >&2
        echo "error: $arch export failed (full log: $WORK/$arch/export.log)" >&2
        exit 1
    fi
}

# Wait for $1's notarization, verify it, and package it into $DIST.
finish() {
    arch=$1
    archive="$WORK/$arch/Rustbird.xcarchive"
    if [ "$NOTARIZE" = 1 ]; then
        echo "==> Waiting for $arch notarization (usually a few minutes)"
        i=0
        until xcodebuild -exportNotarizedApp -archivePath "$archive" \
            -exportPath "$WORK/$arch/notarized" > "$WORK/$arch/notarized.log" 2>&1; do
            i=$((i + 1))
            if grep -qiE "invalid|rejected" "$WORK/$arch/notarized.log"; then
                tail -20 "$WORK/$arch/notarized.log" >&2
                echo "error: $arch notarization was rejected (log: $WORK/$arch/notarized.log)" >&2
                exit 1
            fi
            if [ "$i" -ge 90 ]; then
                echo "error: $arch still not notarized after 30 minutes; rerun later:" >&2
                echo "  xcodebuild -exportNotarizedApp -archivePath $archive -exportPath $WORK/$arch/notarized" >&2
                exit 1
            fi
            sleep 20
        done
        out="$WORK/$arch/notarized/Rustbird.app"
        xcrun stapler validate "$out"
        echo "==> Gatekeeper assessment ($arch)"
        # spctl assesses the bundle's signature and ticket, not whether
        # this Mac can run it, so it also covers the Intel build here.
        spctl --assess --type execute --verbose=2 "$out"
    else
        out="$WORK/$arch/export/Rustbird.app"
        echo "==> $arch not notarized (--skip-notarize)"
    fi
    codesign --verify --deep --strict "$out"
    codesign -dvv "$out" 2>&1 | grep -m1 "^Authority=" | sed 's/^/    /'
    lipo -archs "$out/Contents/MacOS/rustbird-gui" | sed 's/^/    arch: /'

    echo "==> Packaging $arch"
    ditto -c -k --keepParent "$out" "$DIST/Rustbird-$NAME-macos-$arch.zip"
    tar -C "$out/Contents/Helpers" -czf "$DIST/rustbird-cli-$NAME-macos-$arch.tar.gz" rustbird
}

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

for ARCH in $ARCHS; do build_archive "$ARCH"; done
for ARCH in $ARCHS; do export_archive "$ARCH"; done
for ARCH in $ARCHS; do finish "$ARCH"; done

# -macos: the Linux/Windows CI attaches its own SHA256SUMS-linux-windows.txt
# to the same GitHub release.
(cd "$DIST" && shasum -a 256 ./*.zip ./*.tar.gz | sed 's| \./| |' > SHA256SUMS-macos.txt)
cat "$DIST/SHA256SUMS-macos.txt"
echo "==> Done: $DIST"
