#!/usr/bin/env bash
# Local equivalent of the CI (which only runs on demand on GitHub).
# On Windows (Git Bash): Windows build, tests and smoke test, i686 tests,
# cross-checks for Linux and macOS, then the Linux tests in WSL if present.
# On Linux: build, tests and smoke test, plus the cross-checks.
set -euo pipefail
cd "$(dirname "$0")/.."

step() { printf '\n== %s\n' "$*"; }

step "build and test (host)"
# The setup is only checked: antivirus programs may delete its test program,
# new, unsigned and named like an installer.
setup=cardbox-additions-setup
cargo build --workspace --exclude $setup --locked
cargo test --workspace --exclude $setup --locked
cargo check -p $setup --tests --locked

step "smoke test: demo VM on the interpreter"
export CARDBOX_HOME="$(mktemp -d)"
./target/debug/cardbox demo
printf 'ok\r\x1b' | ./target/debug/cardbox start Demo --accel interp --timeout 30
rm -rf "$CARDBOX_HOME"
unset CARDBOX_HOME

host_targets=()
case "$(uname -s)" in
    MINGW*|MSYS*|CYGWIN*)
        step "i686 Windows: tests"
        cargo test -q -p cardbox-core -p cardbox-tpm -p cardbox-vmm -p cardbox-additions --target i686-pc-windows-msvc --locked
        host_targets=(i686-unknown-linux-gnu x86_64-unknown-linux-gnu aarch64-apple-darwin x86_64-apple-darwin)
        ;;
    *)
        host_targets=(i686-unknown-linux-gnu aarch64-apple-darwin x86_64-apple-darwin)
        ;;
esac
for t in "${host_targets[@]}"; do
    step "cross-check $t"
    cargo check -q -p cardbox-core -p cardbox-tpm -p cardbox-vmm -p cardbox --target "$t" --locked
done

if command -v wsl.exe >/dev/null 2>&1 && [ "${CHECK_WSL:-1}" = 1 ]; then
    distro="${WSL_DISTRO:-Ubuntu-26.04}"
    step "Linux (WSL $distro): tests with KVM"
    repo="$(wsl.exe -d "$distro" -- wslpath -a "$(pwd -W)" | tr -d '\r')"
    MSYS_NO_PATHCONV=1 wsl.exe -d "$distro" -- bash -lc \
        "cd '$repo' && CARGO_TARGET_DIR=\$HOME/cardbox-target ~/.cargo/bin/cargo test -q -p cardbox-core -p cardbox-tpm -p cardbox-vmm -p cardbox -p cardbox-additions --locked \
        && if command -v pkg-config >/dev/null; then ~/.cargo/bin/cargo check -q -p cardbox-gui -p cardbox-additions-setup --locked; \
           else echo 'pkg-config missing: GUI not checked'; fi"
fi

# On a Mac the Linux tests run in a VMware Fusion VM with nested KVM, if
# there is one: Ubuntu with Rust, user "cardbox", an SSH key
# named id_ed25519 next to the .vmx. CHECK_LINUX_VM=0 skips it.
vmrun="/Applications/VMware Fusion.app/Contents/Library/vmrun"
vmx="${CHECK_FUSION_VMX:-$HOME/Virtual Machines.localized/CardBoxLinux.vmwarevm/CardBoxLinux.vmx}"
if [ "$(uname -s)" = Darwin ] && [ -x "$vmrun" ] && [ -f "$vmx" ] && [ "${CHECK_LINUX_VM:-1}" = 1 ]; then
    step "Linux (VMware Fusion VM): tests with KVM"
    vmdir="$(dirname "$vmx")"
    "$vmrun" -T fusion start "$vmx" nogui || true  # already running is fine
    trap '"$vmrun" -T fusion stop "$vmx" soft >/dev/null 2>&1 || true' EXIT
    ip="$("$vmrun" -T fusion getGuestIPAddress "$vmx" -wait)"
    vmssh() {
        ssh -i "$vmdir/id_ed25519" -o UserKnownHostsFile="$vmdir/known_hosts" \
            -o StrictHostKeyChecking=accept-new -o ConnectTimeout=10 "cardbox@$ip" "$@"
    }
    for _ in $(seq 60); do vmssh true 2>/dev/null && break; sleep 5; done
    rsync -az --delete --exclude target --exclude .git \
        -e "ssh -i '$vmdir/id_ed25519' -o UserKnownHostsFile='$vmdir/known_hosts' -o StrictHostKeyChecking=accept-new" \
        ./ "cardbox@$ip:CardBox/"
    vmssh "cd CardBox && ~/.cargo/bin/cargo test -q -p cardbox-core -p cardbox-tpm -p cardbox-vmm -p cardbox -p cardbox-additions --locked \
        && ~/.cargo/bin/cargo check -q -p cardbox-gui -p cardbox-additions-setup --locked"
fi

step "all checks passed"
