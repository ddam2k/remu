#!/bin/sh
set -eu

# Read the current command on every boot, including after cloud-init caches
# its initial user-data. An absent command means autostart is disabled.
mkdir -p /usr/local/sbin
cat > /usr/local/sbin/remu-autostart <<'EOF'
#!/bin/sh
modprobe qemu_fw_cfg 2>/dev/null || true
source=/sys/firmware/qemu_fw_cfg/by_name/opt/remu/autostart.sh/raw
state=/run/remu-autostart.started
mkdir "$state" 2>/dev/null || exit 0
if [ ! -r "$source" ]; then
    # The current REmu NoCloud seed also carries the command for kernels
    # whose qemu_fw_cfg driver is unavailable (including Ubuntu cloud).
    device=$(blkid -L CIDATA 2>/dev/null || blkid -L cidata 2>/dev/null || true)
    [ -n "$device" ] || device=/dev/sr1
    [ -b "$device" ] || exit 0
    mkdir "$state/seed"
    mount -t iso9660 -o ro,nosuid,nodev,noexec "$device" "$state/seed" 2>/dev/null || exit 0
    trap 'umount "$state/seed"' EXIT
    for file in remu-startup.sh remu_cmd.sh; do
        if [ -f "$state/seed/$file" ]; then
            umask 077
            cp "$state/seed/$file" "$state/command"
            break
        fi
    done
    umount "$state/seed"
    trap - EXIT
    source=$state/command
    [ -r "$source" ] || exit 0
fi
exec /bin/sh "$source"
EOF
chmod 0755 /usr/local/sbin/remu-autostart

if [ -d /run/systemd/system ]; then
    cat > /etc/systemd/system/remu-autostart.service <<'EOF'
[Unit]
Description=REmu VM autostart program
DefaultDependencies=no
Wants=network-online.target
After=basic.target multi-user.target network-online.target cloud-final.service
Before=shutdown.target
Conflicts=shutdown.target

[Service]
Type=simple
ExecStart=/usr/local/sbin/remu-autostart

[Install]
WantedBy=multi-user.target
EOF
    systemctl daemon-reload
    systemctl enable --now --no-block remu-autostart.service
elif command -v rc-update >/dev/null 2>&1; then
    cat > /etc/init.d/remu-autostart <<'EOF'
#!/sbin/openrc-run
description="REmu VM autostart program"
command=/usr/local/sbin/remu-autostart
command_background=true
pidfile=/run/remu-autostart.pid
depend() {
    need localmount
    after net cloud-final
}
EOF
    chmod 0755 /etc/init.d/remu-autostart
    rc-update add remu-autostart default
    rc-service --nodeps remu-autostart start
else
    echo 'REmu autostart requires systemd or OpenRC' >&2
    exit 1
fi
