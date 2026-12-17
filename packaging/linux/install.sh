#!/bin/sh
# Install Rustbird for the current user (no root needed):
#   ./install.sh               -> ~/.local/{bin,share/applications,share/icons}
#   PREFIX=/usr/local sudo -E ./install.sh   system-wide
# Uninstall: ./install.sh --uninstall
set -eu
cd "$(dirname "$0")"
PREFIX="${PREFIX:-$HOME/.local}"
BIN="$PREFIX/bin"
APPS="$PREFIX/share/applications"
ICONS="$PREFIX/share/icons/hicolor/512x512/apps"
ID=org.rustbird.Rustbird

if [ "${1:-}" = "--uninstall" ]; then
    rm -f "$BIN/rustbird-gui" "$BIN/rustbird" "$APPS/$ID.desktop" "$ICONS/$ID.png"
    echo "Removed Rustbird from $PREFIX (your mail profile in ~/.rustbird is kept)"
    exit 0
fi

mkdir -p "$BIN" "$APPS" "$ICONS"
install -m 755 rustbird-gui rustbird "$BIN/"
install -m 644 "$ID.png" "$ICONS/$ID.png"
sed "s|^Exec=rustbird-gui|Exec=$BIN/rustbird-gui|" "$ID.desktop" > "$APPS/$ID.desktop"
chmod 644 "$APPS/$ID.desktop"
command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database -q "$APPS" || true
command -v gtk-update-icon-cache >/dev/null 2>&1 && gtk-update-icon-cache -q -t "$PREFIX/share/icons/hicolor" || true
echo "Installed Rustbird to $PREFIX (launch it from your app menu, or run rustbird-gui)"
case ":$PATH:" in *":$BIN:"*) ;; *) echo "note: $BIN is not on your PATH" ;; esac
