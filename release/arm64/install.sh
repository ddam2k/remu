#!/bin/sh
set -eu

install_deps=false
case "${1:-}" in
    '') ;;
    --install-deps) install_deps=true; shift ;;
    -h|--help)
        echo 'Usage: sudo sh ./install.sh [--install-deps]'
        echo '  --install-deps  Install runtime packages using apt-get.'
        exit 0 ;;
    *) echo 'Usage: sudo sh ./install.sh [--install-deps]' >&2; exit 1 ;;
esac
if [ "$#" -ne 0 ]; then
    echo 'Usage: sudo sh ./install.sh [--install-deps]' >&2
    exit 1
fi

if [ "$(uname -s)" != Linux ] || [ "$(uname -m)" != aarch64 ]; then
    echo "This installer requires ARM64 Linux." >&2
    exit 1
fi
if [ "$(id -u)" -ne 0 ]; then
    echo "Run with sudo sh ./install.sh." >&2
    exit 1
fi

bundle=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
binary=/usr/local/bin/remud-networkonly
unit=/etc/systemd/system/remud-networkonly.service
if [ ! -d /run/systemd/system ]; then
    echo "The installer requires a running systemd instance." >&2
    exit 1
fi
if ! command -v sha256sum >/dev/null 2>&1; then
    echo "Required command is missing: sha256sum" >&2
    exit 1
fi
(cd "$bundle" && sha256sum --check --strict SHA256SUMS)

if [ "$install_deps" = true ]; then
    if ! command -v apt-get >/dev/null 2>&1; then
        echo "The --install-deps option requires apt-get." >&2
        exit 1
    fi
    apt-get update
    apt-get install -y iproute2 kmod libcephfs2 librados2 librbd1 libseccomp2 libcap-ng0
fi

for command in ip bridge systemctl; do
    if ! command -v "$command" >/dev/null 2>&1; then
        echo "Required command is missing: $command" >&2
        exit 1
    fi
done
if [ ! -c /dev/net/tun ] && command -v modprobe >/dev/null 2>&1; then
    modprobe tun || true
fi
if [ ! -c /dev/net/tun ]; then
    echo "Enable the kernel TUN/TAP driver so /dev/net/tun exists." >&2
    exit 1
fi

install -d -m 0755 /usr/local/bin /etc/systemd/system
binary_tmp=$(mktemp /usr/local/bin/.remud-networkonly.XXXXXX)
unit_tmp=
cleanup() {
    rm -f -- "$binary_tmp"
    if [ -n "$unit_tmp" ]; then rm -f -- "$unit_tmp"; fi
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

install -m 0755 "$bundle/remud" "$binary_tmp"
if ! "$binary_tmp" --version; then
    echo "Check the ARM64 runtime libraries listed in INSTALL.ko.md." >&2
    exit 1
fi
unit_tmp=$(mktemp /etc/systemd/system/.remud-networkonly.XXXXXX)
cat > "$unit_tmp" <<'UNIT'
[Unit]
Description=remu network-only cluster node
Wants=network-online.target
After=network-online.target

[Service]
Type=exec
Environment=REMU_NETWORKONLY_LISTEN=127.0.0.1:8080
EnvironmentFile=-/etc/default/remud-networkonly
StateDirectory=remu-networkonly
StateDirectoryMode=0700
ExecStart=/usr/local/bin/remud-networkonly --role networkonly --listen ${REMU_NETWORKONLY_LISTEN} --snapshots /var/lib/remu-networkonly
CapabilityBoundingSet=CAP_NET_ADMIN CAP_NET_BIND_SERVICE CAP_NET_RAW
NoNewPrivileges=yes
Restart=on-failure
RestartSec=3s

[Install]
WantedBy=multi-user.target
UNIT
chmod 0644 "$unit_tmp"
mv -f -- "$binary_tmp" "$binary"
mv -f -- "$unit_tmp" "$unit"

systemctl daemon-reload
systemctl enable remud-networkonly.service
systemctl restart remud-networkonly.service
systemctl is-active remud-networkonly.service
printf '%s\n' 'Node API token: /var/lib/remu-networkonly/api.token'
