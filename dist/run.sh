#!/bin/sh
# Chokepoint launcher — portable tarball entry point.
# Runs the zero-X11 CLI/TUI binary by default. GUI needs X11/Wayland (native libs).
DIR="$(cd "$(dirname "$0")" && pwd)"
case "${1:-}" in
    --gui)
        shift
        exec "$DIR/chokepoint-gui" "$@"
        ;;
    *)
        exec "$DIR/chokepoint" "$@"
        ;;
esac
