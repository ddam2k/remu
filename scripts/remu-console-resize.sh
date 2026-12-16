#!/bin/sh
set -eu

size=/sys/firmware/qemu_fw_cfg/by_name/opt/remu/console-size/raw
tty=/dev/ttyS0

if [ ! -r "$size" ] || [ ! -c "$tty" ]; then
    echo 'remu console resize requires qemu_fw_cfg and /dev/ttyS0.' >&2
    exit 1
fi

applied=
while :; do
    dimensions=$(cat "$size")
    if [ "$dimensions" != "$applied" ]; then
        read -r rows cols <<EOF
$dimensions
EOF
        if [ "$rows" -gt 0 ] && [ "$cols" -gt 0 ]; then
            stty -F "$tty" rows "$rows" cols "$cols"
        fi
        applied=$dimensions
    fi
    sleep 1
done
