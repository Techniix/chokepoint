#!/bin/sh
# Optional: add Chokepoint to the desktop's application menu for this user.
# Points at wherever this folder is now; run again after moving it.
#   ./install-desktop.sh            install
#   ./install-desktop.sh --remove   undo
set -eu
DIR="$(cd "$(dirname "$0")" && pwd)"
DATA="${XDG_DATA_HOME:-$HOME/.local/share}"
APP="$DATA/applications/chokepoint.desktop"
ICON="$DATA/icons/hicolor/512x512/apps/chokepoint.png"

if [ "${1:-}" = "--remove" ]; then
    rm -f "$APP" "$ICON"
    echo "removed"
    exit 0
fi
mkdir -p "$(dirname "$APP")" "$(dirname "$ICON")"
cp "$DIR/chokepoint.png" "$ICON"
# Exec= is quoted, so spaces in the path are fine. Escape what sed treats specially.
ESC="$(printf '%s' "$DIR" | sed 's/[&|\\]/\\&/g')"
sed "s|@DIR@|$ESC|" "$DIR/chokepoint.desktop" > "$APP"
echo "installed: $APP"
