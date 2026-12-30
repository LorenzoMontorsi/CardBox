#!/bin/sh
# Mounts the shared folders in /media/cardbox and installs the clipboard
# agent from the packages of the distribution (the virtio drivers are
# already in Linux).
# Monta le cartelle condivise in /media/cardbox e installa l'agente per gli
# appunti dai pacchetti della distribuzione.
set -e
if [ "$(id -u)" != 0 ]; then
    exec sudo sh "$0" "$@"
fi
# Now and at every start; without shared folders nothing happens.
dir=/media/cardbox
mkdir -p "$dir"
if ! grep -q "^cardbox[[:space:]]" /etc/fstab; then
    echo "cardbox $dir virtiofs defaults,nofail 0 0" >>/etc/fstab
fi
mountpoint -q "$dir" || mount "$dir" 2>/dev/null || true

# Sets the clock after the machine was suspended, or the computer asleep.
# Regola l'orologio dopo una sospensione della macchina, o lo stop del computer.
clock=/usr/local/sbin/cardbox-clock
mkdir -p "${clock%/*}"
cp "$(dirname "$0")/cardbox-clock" "$clock"
chmod 755 "$clock"
if command -v systemctl >/dev/null; then
    cat >/etc/systemd/system/cardbox-clock.service <<EOF
[Unit]
Description=CardBox: clock after a pause of the machine

[Service]
ExecStart=$clock
Restart=on-failure

[Install]
WantedBy=multi-user.target
EOF
    systemctl daemon-reload
    systemctl enable cardbox-clock.service
    systemctl restart cardbox-clock.service
elif command -v rc-update >/dev/null; then
    cat >/etc/init.d/cardbox-clock <<EOF
#!/sbin/openrc-run
description="CardBox: clock after a pause of the machine"
command=$clock
command_background=yes
pidfile=/run/cardbox-clock.pid
EOF
    chmod 755 /etc/init.d/cardbox-clock
    rc-update add cardbox-clock default
    rc-service cardbox-clock restart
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
