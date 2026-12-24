#!/bin/sh
# Build the portable tarball: dist/chokepoint-linux-x86_64.tar.gz
#
# A plain `cargo build` links against the build machine's glibc and the result
# refuses to start on anything older (a build on a glibc 2.43 system does not
# run on Ubuntu 24.04). cargo-zigbuild links against an old glibc instead.
#
#   pip install ziglang && cargo install cargo-zigbuild
#   scripts/build-dist.sh
set -eu
cd "$(dirname "$0")/.."
GLIBC="${GLIBC:-2.31}"   # Debian 11 / Ubuntu 20.04 and newer
T=x86_64-unknown-linux-gnu
NAME=chokepoint-linux-x86_64
OUT="dist/$NAME"

rustup target add "$T" >/dev/null 2>&1 || true
cargo zigbuild --release --locked --target "$T.$GLIBC"

mkdir -p "$OUT"
BIN="${CARGO_TARGET_DIR:-target}/$T/release"
cp "$BIN/chokepoint" "$BIN/chokepoint-gui" "$OUT/"
cp dist/run.sh dist/install-desktop.sh dist/chokepoint.desktop dist/README.txt LICENSE "$OUT/"
cp assets/chokepoint-icon-512.png "$OUT/chokepoint.png"

# Fail loudly if something still needs a newer glibc.
for b in chokepoint chokepoint-gui; do
    need="$(objdump -T "$OUT/$b" | grep -v ' w ' | grep -o 'GLIBC_[0-9.]*' | sort -Vu | tail -n1)"
    newest="$(printf '%s\nGLIBC_%s\n' "$need" "$GLIBC" | sort -V | tail -n1)"
    if [ "$newest" != "GLIBC_$GLIBC" ]; then
        echo "error: $b needs $need, wanted at most $GLIBC" >&2
        exit 1
    fi
    echo "$b: needs $need"
done
tar -C dist --owner=0 --group=0 -czf "dist/$NAME.tar.gz" "$NAME"
echo "wrote dist/$NAME.tar.gz"
