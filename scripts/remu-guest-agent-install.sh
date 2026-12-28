#!/bin/sh
set -eu
src=$1
bin=/usr/local/sbin/remu-guest-agent
unit=/etc/systemd/system/remu-guest-agent.service
test -d /run/systemd/system
test -f "$src"
test ! -L "$bin" && test ! -L "$unit"
if [ -e "$unit" ] && ! grep -qx '# Managed by REmu' "$unit"; then
    echo 'Existing Guest Agent service is managed by the guest' >&2
    exit 1
fi
if [ -e "$bin" ] && [ ! -e "$unit" ]; then
    echo 'Existing Guest Agent binary is managed by the guest' >&2
    exit 1
fi
install -d -m 0755 /usr/local/sbin
if ! cmp -s "$src" "$bin"; then
    tmp=$(mktemp /usr/local/sbin/.remu-guest-agent.XXXXXX)
    trap 'rm -f "$tmp"' EXIT
    install -m 0755 "$src" "$tmp"
    mv -f "$tmp" "$bin"
    trap - EXIT
fi
tmp=$(mktemp /etc/systemd/system/.remu-guest-agent.XXXXXX)
trap 'rm -f "$tmp"' EXIT
cat > "$tmp" <<'EOF'
# Managed by REmu
[Unit]
Description=REmu Guest Agent
After=local-fs.target

[Service]
Type=simple
ExecStartPre=-/sbin/modprobe vmw_vsock_virtio_transport
ExecStart=/usr/local/sbin/remu-guest-agent serve
Restart=on-failure
RestartSec=3

[Install]
WantedBy=multi-user.target
EOF
chmod 0644 "$tmp"
mv -f "$tmp" "$unit"
trap - EXIT
if command -v restorecon >/dev/null 2>&1; then
    restorecon "$bin" "$unit"
fi
systemctl daemon-reload
systemctl enable remu-guest-agent.service
sync
systemctl start --no-block remu-guest-agent.service
