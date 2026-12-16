#!/bin/busybox sh
set -eu
bb=/bin/busybox
case "$1" in
    deconfig)
        "$bb" ip -4 addr flush dev "$interface"
        ;;
    bound|renew)
        "$bb" ip -4 addr replace "$ip/${mask:-24}" dev "$interface"
        if [ -n "${mtu:-}" ]; then
            "$bb" ip link set "$interface" mtu "$mtu"
        fi
        if [ -n "${router:-}" ]; then
            "$bb" ip -4 route replace default via "${router%% *}" dev "$interface"
        fi
        if [ -n "${dns:-}" ]; then
            for server in $dns; do printf 'nameserver %s\n' "$server"; done > /guest/etc/resolv.conf
        fi
        ;;
esac
