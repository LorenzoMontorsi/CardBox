#!/usr/bin/env bash
# Builds the CardBox Linux artifacts into dist/:
#   - cardbox_<ver>_amd64.deb      (Debian/Ubuntu)
#   - cardbox-<ver>.x86_64.rpm     (Fedora/RHEL/openSUSE)
#   - CardBox-<ver>-x86_64.AppImage (portable, runs anywhere recent enough)
#
# Everything is built with nfpm (a single Go binary that writes both .deb and
# .rpm, so no Fedora or dpkg tooling is needed) and linuxdeploy/appimagetool.
# Those three tools are downloaded into ~/.cardbox-tools on first run.
#
# Needs: a Rust toolchain plus the GUI build deps (build-essential pkg-config
# libfontconfig1-dev libxkbcommon-dev libwayland-dev libasound2-dev file).
# Run from the repo root:  bash scripts/build-linux-packages.sh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
export PATH="$HOME/.cargo/bin:$PATH"

VERSION="2.1.0"
TOOLS="$HOME/.cardbox-tools"
mkdir -p "$TOOLS" dist dist/linux
export APPIMAGE_EXTRACT_AND_RUN=1   # run the AppImage tools without FUSE
export ARCH=x86_64

echo "==> Building release binaries"
if [ "${CARDBOX_SKIP_BUILD:-0}" != "1" ]; then
    # Without the folders of who builds it in the programs.
    export RUSTFLAGS="--remap-path-prefix=$ROOT=cardbox --remap-path-prefix=$HOME=home"
    cargo build --release --locked --target-dir target/packages -p cardbox -p cardbox-gui
fi
for b in cardbox cardbox-gui cardbox-vm; do
    cp -f "target/packages/release/$b" "dist/linux/$b"
    strip "dist/linux/$b" 2>/dev/null || true
done

# A program runs only where glibc is at least as new as where it was built:
# those of 0.1.1 and 0.1.2, built on Linux Mint 27, did not start on Ubuntu
# 24.04 or Debian 13. Build on AlmaLinux 9 (glibc 2.34), also under WSL.
echo "==> Oldest glibc that runs them"
newest=2.35
for b in cardbox cardbox-gui cardbox-vm; do
    need="$(objdump -T "dist/linux/$b" | grep -v ' w ' | grep -oE 'GLIBC_2\.[0-9]+' \
            | sed 's/GLIBC_//' | sort -V | tail -1)"
    echo "   $b: $need"
    if [ "$(printf '%s\n' "$need" "$newest" | sort -V | tail -1)" != "$newest" ]; then
        echo "$b needs glibc $need: build on an older system (at most $newest)" >&2
        exit 1
    fi
done

echo "==> Runtime libraries (ldd)"
ldd dist/linux/cardbox-vm  | awk '{print $1}' | sort -u
echo "---"
ldd dist/linux/cardbox-gui | awk '{print $1}' | sort -u

echo "==> Fetching packaging tools (once)"
if [ ! -x "$TOOLS/nfpm" ]; then
    NTAG="$(curl -fsSL https://api.github.com/repos/goreleaser/nfpm/releases/latest \
            | sed -n 's/.*"tag_name": *"v\([^"]*\)".*/\1/p' | head -1)"
    echo "   nfpm v$NTAG"
    curl -fsSL -o "$TOOLS/nfpm.tgz" \
        "https://github.com/goreleaser/nfpm/releases/download/v${NTAG}/nfpm_${NTAG}_Linux_x86_64.tar.gz"
    tar xzf "$TOOLS/nfpm.tgz" -C "$TOOLS" nfpm
    chmod +x "$TOOLS/nfpm"
fi
if [ ! -x "$TOOLS/linuxdeploy" ]; then
    curl -fsSL -o "$TOOLS/linuxdeploy" \
        https://github.com/linuxdeploy/linuxdeploy/releases/download/continuous/linuxdeploy-x86_64.AppImage
    chmod +x "$TOOLS/linuxdeploy"
fi
if [ ! -x "$TOOLS/appimagetool" ]; then
    curl -fsSL -o "$TOOLS/appimagetool" \
        https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage
    chmod +x "$TOOLS/appimagetool"
fi

echo "==> Building .deb and .rpm (nfpm)"
"$TOOLS/nfpm" package -f packaging/linux/nfpm.yaml -p deb -t dist/
"$TOOLS/nfpm" package -f packaging/linux/nfpm.yaml -p rpm -t dist/

echo "==> Building .AppImage"
APPDIR="$ROOT/dist/AppDir"
rm -rf "$APPDIR"
mkdir -p "$APPDIR"
# linuxdeploy matches the icon's basename to the desktop file's Icon= key.
cp -f assets/cardbox-256.png "$ROOT/dist/cardbox.png"
"$TOOLS/linuxdeploy" --appdir "$APPDIR" \
    -e dist/linux/cardbox-gui \
    -e dist/linux/cardbox-vm \
    -e dist/linux/cardbox \
    -d packaging/linux/cardbox.desktop \
    -i "$ROOT/dist/cardbox.png"
"$TOOLS/appimagetool" "$APPDIR" "dist/CardBox-${VERSION}-x86_64.AppImage"

echo "==> Done. Artifacts in dist/ :"
ls -lh dist/*.deb dist/*.rpm dist/*.AppImage 2>/dev/null
