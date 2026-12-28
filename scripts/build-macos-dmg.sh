#!/usr/bin/env bash
# Builds the CardBox macOS disk image for Intel Macs into dist/:
#   - CardBox-<ver>-macOS-x86_64.dmg  (CardBox.app + a link to /Applications)
#
# The app bundle holds the manager (cardbox-gui), the VM window (cardbox-vm)
# and the command line (cardbox), all in Contents/MacOS so they find each
# other. Every binary gets a free ad-hoc signature with the hypervisor
# entitlement, which Hypervisor.framework requires; nothing is notarized (no
# paid certificate), so the first launch needs a right-click > Open.
#
# The HVF backend stays opt-in in the code (CARDBOX_HVF=1): the bundle's
# Info.plist sets it through LSEnvironment, so the app opened from Finder is
# accelerated while plain cargo builds are not.
#
# Needs: macOS with Xcode command line tools (hdiutil, iconutil, codesign)
# and a Rust toolchain. Run from the repo root:
#   bash scripts/build-macos-dmg.sh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
export PATH="$HOME/.cargo/bin:$PATH"

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
ARCH="$(uname -m)"
APP="dist/macos/CardBox.app"
DMG="dist/CardBox-$VERSION-macOS-$ARCH.dmg"
ENT="packaging/macos/cardbox.entitlements"

echo "==> Building release binaries ($VERSION, $ARCH)"
if [ "${CARDBOX_SKIP_BUILD:-0}" != "1" ]; then
    cargo build --release -p cardbox -p cardbox-gui
fi

echo "==> Assembling $APP"
rm -rf dist/macos
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
for b in cardbox-gui cardbox-vm cardbox; do
    cp -f "target/release/$b" "$APP/Contents/MacOS/$b"
    strip -x "$APP/Contents/MacOS/$b" 2>/dev/null || true
done

echo "==> Icon"
ICONSET="dist/macos/CardBox.iconset"
mkdir -p "$ICONSET"
for s in 16 32 128 256 512; do
    if command -v rsvg-convert >/dev/null; then
        rsvg-convert -w $s -h $s docs/img/logo.svg -o "$ICONSET/icon_${s}x${s}.png"
        rsvg-convert -w $((s * 2)) -h $((s * 2)) docs/img/logo.svg -o "$ICONSET/icon_${s}x${s}@2x.png"
    else
        sips -s format png -z $s $s assets/cardbox.ico --out "$ICONSET/icon_${s}x${s}.png" >/dev/null
    fi
done
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/CardBox.icns"
rm -rf "$ICONSET"

cat > "$APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>CardBox</string>
    <key>CFBundleDisplayName</key><string>CardBox</string>
    <key>CFBundleIdentifier</key><string>io.github.lorenzomontorsi.cardbox</string>
    <key>CFBundleVersion</key><string>$VERSION</string>
    <key>CFBundleShortVersionString</key><string>$VERSION</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleExecutable</key><string>cardbox-gui</string>
    <key>CFBundleIconFile</key><string>CardBox</string>
    <key>LSMinimumSystemVersion</key><string>10.15</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSHumanReadableCopyright</key><string>CardBox contributors</string>
    <key>LSEnvironment</key>
    <dict>
        <key>CARDBOX_HVF</key><string>1</string>
    </dict>
</dict>
</plist>
EOF

echo "==> Ad-hoc signing (hypervisor entitlement)"
for b in cardbox cardbox-vm cardbox-gui; do
    codesign --sign - --entitlements "$ENT" --force "$APP/Contents/MacOS/$b"
done
codesign --sign - --entitlements "$ENT" --force "$APP"
codesign --verify --deep --strict "$APP"

echo "==> Disk image"
STAGE="dist/macos/dmg"
mkdir -p "$STAGE"
cp -R "$APP" "$STAGE/"
ln -s /Applications "$STAGE/Applications"
rm -f "$DMG"
hdiutil create -volname "CardBox $VERSION" -srcfolder "$STAGE" -fs HFS+ -format UDZO -ov "$DMG" >/dev/null
rm -rf "$STAGE"
ls -lh "$DMG"
echo "== done: $DMG"
