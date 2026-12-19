#!/bin/sh
set -eu
mkdir -p /usr/local/sbin
cat > /usr/local/sbin/remu-transfer-agent <<'EOF'
#!/bin/sh
target=/mnt/remu-transfer
[ ! -L /mnt ] && [ ! -L "$target" ] || exit 1
mkdir -p "$target"
modprobe virtiofs 2>/dev/null || true
while true; do
    if grep -q "^remu-transfer $target virtiofs " /proc/mounts; then
        if [ ! -f "$target/.remu-transfer-attached" ]; then
            sync
            umount "$target" 2>/dev/null || true
        fi
    else
        mount -t virtiofs -o nodev,nosuid remu-transfer "$target" 2>/dev/null || true
    fi
    sleep 2
done
EOF
chmod 0755 /usr/local/sbin/remu-transfer-agent
if [ -d /run/systemd/system ]; then
    cat > /etc/systemd/system/remu-transfer.service <<'EOF'
[Unit]
Description=REmu local file transfer
After=local-fs.target

[Service]
Type=simple
ExecStart=/usr/local/sbin/remu-transfer-agent
Restart=on-failure

[Install]
WantedBy=multi-user.target
EOF
    systemctl daemon-reload
    systemctl enable --now --no-block remu-transfer.service
elif command -v rc-update >/dev/null 2>&1; then
    cat > /etc/init.d/remu-transfer <<'EOF'
#!/sbin/openrc-run
description="REmu local file transfer"
command=/usr/local/sbin/remu-transfer-agent
command_background=true
pidfile=/run/remu-transfer.pid
depend() { need localmount; }
EOF
    chmod 0755 /etc/init.d/remu-transfer
    rc-update add remu-transfer default
    rc-service --nodeps remu-transfer start
else
    echo 'Run /usr/local/sbin/remu-transfer-agent as root to enable file transfer.'
fi
