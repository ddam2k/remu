#!/bin/busybox sh
set -eu
bb=/bin/busybox
"$bb" mount -t devtmpfs devtmpfs /dev
exec </dev/console >/dev/console 2>&1
trap 'echo REMU_CONTAINER_BOOT_FAILED; /bin/busybox poweroff -f' EXIT
"$bb" mount -t proc proc /proc
"$bb" mount -t sysfs sysfs /sys
tries=0
while [ ! -b /dev/vda2 ]; do
    [ "$tries" -lt 15 ]
    "$bb" sleep 1
    tries=$((tries + 1))
done
"$bb" mount -t ext4 /dev/vda2 /guest
for dir in dev proc sys run etc; do
    [ ! -L "/guest/$dir" ] && [ -d "/guest/$dir" ]
done
"$bb" mkdir -p /dev/pts /dev/shm
"$bb" mount -t devpts devpts /dev/pts
"$bb" mount -t tmpfs -o mode=1777 tmpfs /dev/shm
"$bb" ln -sf /proc/self/fd /dev/fd
"$bb" ln -sf /proc/self/fd/0 /dev/stdin
"$bb" ln -sf /proc/self/fd/1 /dev/stdout
"$bb" ln -sf /proc/self/fd/2 /dev/stderr
"$bb" mount -o rbind /dev /guest/dev
"$bb" mount -o bind /proc /guest/proc
"$bb" mount -o bind /sys /guest/sys
"$bb" mount -t tmpfs -o mode=0755 tmpfs /guest/run
"$bb" hostname remu-container
"$bb" rm -f /guest/etc/hostname /guest/etc/hosts /guest/etc/resolv.conf
printf 'remu-container\n' > /guest/etc/hostname
printf '127.0.0.1 localhost\n127.0.1.1 remu-container\n::1 localhost\n' > /guest/etc/hosts
: > /guest/etc/resolv.conf
"$bb" ip link set lo up
for device in /sys/class/net/*; do
    interface=${device##*/}
    if [ "$interface" != lo ]; then
        "$bb" ip link set "$interface" up
        "$bb" udhcpc -b -t 3 -T 1 -i "$interface" -O mtu -s /bin/remu-dhcp
        break
    fi
done
/bin/remu-console prepare || echo REMU_CONTAINER_CONSOLE_PREPARE_FAILED
trap - EXIT
exec "$bb" init
