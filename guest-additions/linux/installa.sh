#!/bin/sh
# Installs the clipboard agent from the packages of the distribution (the
# virtio drivers are already in Linux).
# Installa l'agente per gli appunti condivisi dai pacchetti della distribuzione.
set -e
if [ "$(id -u)" != 0 ]; then
    exec sudo sh "$0" "$@"
fi
if command -v apt-get >/dev/null; then
    apt-get update && apt-get install -y spice-vdagent
elif command -v dnf >/dev/null; then
    dnf install -y spice-vdagent
elif command -v zypper >/dev/null; then
    zypper --non-interactive install spice-vdagent
elif command -v pacman >/dev/null; then
    pacman -S --noconfirm --needed spice-vdagent
elif command -v apk >/dev/null; then
    apk add spice-vdagent
else
    echo "Installa il pacchetto 'spice-vdagent' della tua distribuzione." >&2
    echo "Install the package 'spice-vdagent' of your distribution." >&2
    exit 1
fi
# Otherwise it starts with the next boot.
if command -v systemctl >/dev/null; then
    systemctl start spice-vdagentd.socket 2>/dev/null || true
fi
echo "Fatto: esci e rientra nella sessione. / Done: log out and in again."
