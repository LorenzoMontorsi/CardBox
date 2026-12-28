#!/usr/bin/env bash
# Cargo runner on macOS (see .cargo/config.toml): signs the program ad hoc
# with the hypervisor entitlement, which Hypervisor.framework requires, then
# runs it. Test programs also get CARDBOX_HVF=1, so the hardware tests use
# the HVF backend instead of being refused.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
codesign --sign - --entitlements "$root/packaging/macos/cardbox.entitlements" --force "$1" 2>/dev/null
# Test programs are named after their crate with a hash: name-0123456789abcdef.
if [[ "$(basename "$1")" =~ -[0-9a-f]{16}$ ]]; then
    export CARDBOX_HVF="${CARDBOX_HVF:-1}"
fi
exec "$@"
