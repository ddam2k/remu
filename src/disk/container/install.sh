#!/bin/busybox sh
set -eu
bb=/bin/busybox
"$bb" mount -t devtmpfs devtmpfs /dev
exec </dev/console >/dev/console 2>&1
trap 'echo REMU_CONTAINER_INSTALL_FAILED; /bin/busybox poweroff -f' EXIT
tries=0
while [ ! -b /dev/vda2 ] || [ ! -b /dev/vdb ]; do
    [ "$tries" -lt 15 ]
    "$bb" sleep 1
    tries=$((tries + 1))
done
"$bb" mount -t proc proc /proc
"$bb" mount -t ext4 -o ro,noload /dev/vdb /source
"$bb" mount -t ext4 -o noinit_itable /dev/vda2 /target
"$bb" rmdir /target/lost+found
/bin/remu-oci-unpack /source /target
"$bb" mkdir -m 0700 /target/.remu-container
for dir in dev proc sys run etc; do
    [ ! -L "/target/$dir" ]
    "$bb" mkdir -p "/target/$dir"
done
"$bb" cp -p /container-config /target/.remu-container/config
"$bb" cp -p /container-autostart /target/.remu-container/autostart.json
"$bb" sync
"$bb" fstrim /target || echo REMU_CONTAINER_TRIM_UNAVAILABLE
"$bb" umount /target
echo REMU_CONTAINER_INSTALL_COMPLETE
trap - EXIT
"$bb" poweroff -f
