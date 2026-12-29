#!/usr/bin/env bash
# install-icons.sh -Install app icon and .desktop launcher
# Run this from inside the desktop-icon-manager folder after building.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ASSETS_DIR="$SCRIPT_DIR/assets"
# A release download has the binary next to this script; a source checkout
# has it under target/release after `cargo build --release`.
if [ -f "$SCRIPT_DIR/desktop-icon-manager" ]; then
    BINARY="$SCRIPT_DIR/desktop-icon-manager"
else
    BINARY="$SCRIPT_DIR/target/release/desktop-icon-manager"
fi
INSTALL_DIR="$HOME/.local/bin"
DESKTOP_DIR="$HOME/.local/share/applications"
HICOLOR="$HOME/.local/share/icons/hicolor"
PIXMAPS="$HOME/.local/share/pixmaps"
ICON_NAME="desktop-icon-manager"

echo "➤  Installing icons…"

if [ ! -d "$ASSETS_DIR" ]; then
    echo "✗  assets/ folder not found -make sure you extracted the full tarball."
    exit 1
fi

# Install at every standard size
for SIZE in 16 32 48 64 128 256 512; do
    SRC="$ASSETS_DIR/icon_${SIZE}.png"
    if [ -f "$SRC" ]; then
        DEST="$HICOLOR/${SIZE}x${SIZE}/apps/$ICON_NAME.png"
        mkdir -p "$(dirname "$DEST")"
        cp "$SRC" "$DEST"
    fi
done

# SVG (scales perfectly)
if [ -f "$ASSETS_DIR/icon.svg" ]; then
    mkdir -p "$HICOLOR/scalable/apps"
    cp "$ASSETS_DIR/icon.svg" "$HICOLOR/scalable/apps/$ICON_NAME.svg"
fi

# Pixmaps fallback
mkdir -p "$PIXMAPS"
cp "$ASSETS_DIR/icon_256.png" "$PIXMAPS/$ICON_NAME.png"

# Refresh icon cache
if command -v gtk-update-icon-cache &>/dev/null; then
    gtk-update-icon-cache -f -t "$HICOLOR" 2>/dev/null || true
fi
echo "✓  Icons installed"

# Install binary
echo "➤  Installing binary…"
if [ -f "$BINARY" ]; then
    mkdir -p "$INSTALL_DIR"
    # Copy then rename: copying straight over the binary fails with "Text
    # file busy" while the app is open, which stopped the install here.
    cp "$BINARY" "$INSTALL_DIR/.desktop-icon-manager.new"
    mv -f "$INSTALL_DIR/.desktop-icon-manager.new" "$INSTALL_DIR/desktop-icon-manager"
    echo "✓  Binary copied to $INSTALL_DIR/desktop-icon-manager"
else
    echo "✗  Binary not found at $BINARY -run 'cargo build --release' first"
    exit 1
fi

# Create .desktop launcher
echo "➤  Creating launcher…"
mkdir -p "$DESKTOP_DIR"
# Exec= takes a quoted path, and the desktop entry file has its own escape
# rules on top of that. Step 1 puts a backslash before the characters the
# quoting rules reserve (\ " ` $). Step 2 doubles every backslash, because the
# file's string rules read \\ as one backslash (so a literal $ is written \\$).
# Then % is doubled. A home folder with spaces or special characters still launches.
EXEC_PATH="$(printf '%s' "$INSTALL_DIR/desktop-icon-manager" | sed -e 's/[\\"`$]/\\&/g' -e 's/\\/\\\\/g' -e 's/%/%%/g')"
cat > "$DESKTOP_DIR/$ICON_NAME.desktop" << EOF
[Desktop Entry]
Name=Desktop Icon Manager
Comment=Manage icons for Linux .desktop application entries
Exec="$EXEC_PATH"
Icon=$ICON_NAME
Terminal=false
Type=Application
Categories=Settings;DesktopSettings;Utility;
Keywords=icon;desktop;application;launcher;
StartupNotify=true
StartupWMClass=desktop-icon-manager
EOF
chmod +x "$DESKTOP_DIR/$ICON_NAME.desktop"
update-desktop-database "$DESKTOP_DIR" 2>/dev/null || true
echo "✓  Launcher created: $DESKTOP_DIR/$ICON_NAME.desktop"

echo ""
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
echo "  Done! The app icon should appear in your dock."
echo "  If not, log out and back in once."
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
