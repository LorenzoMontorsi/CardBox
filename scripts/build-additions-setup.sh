#!/bin/sh
# Rebuilds the setup on the Guest Additions CD, for the system it runs on.
# Windows: guest-additions/Setup.exe, 32-bit, so that it runs on every
# Windows, and with the C runtime inside, because a guest may not have it.
# Linux: guest-additions/Setup-Linux, for glibc 2.28 and later; it needs
# cargo-zigbuild.
set -e
cd "$(dirname "$0")/.."
build() { "$@" --locked --profile setup -p cardbox-additions-setup; }
case "$(uname -s)" in
Linux)
    export RUST_FONTCONFIG_DLOPEN=1
    target=x86_64-unknown-linux-gnu
    build cargo zigbuild --target $target.2.28
    cp "${CARGO_TARGET_DIR:-target}/$target/setup/Setup" guest-additions/Setup-Linux
    ;;
*)
    export RUSTFLAGS="-C target-feature=+crt-static"
    target=i686-pc-windows-msvc
    build cargo build --target $target
    cp "${CARGO_TARGET_DIR:-target}/$target/setup/Setup.exe" guest-additions/Setup.exe
    ;;
esac
