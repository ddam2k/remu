#!/bin/busybox sh
# Runs in the OCI initramfs, outside the image's chroot.
bb=/bin/busybox
target=/guest/mnt/remu-transfer
[ ! -L /guest/mnt ] || exit 1
[ ! -L "$target" ] || exit 1
"$bb" mkdir -p "$target"
if ! "$bb" grep -qw virtiofs /proc/filesystems; then
    "$bb" insmod /remu-virtiofs.ko 2>/dev/null || exit 1
fi
while true; do
    if "$bb" grep -q "^remu-transfer $target virtiofs " /proc/mounts; then
        if [ ! -f "$target/.remu-transfer-attached" ]; then
            "$bb" sync
            "$bb" umount "$target" 2>/dev/null || true
        fi
    else
        "$bb" mount -t virtiofs -o nodev,nosuid remu-transfer "$target" 2>/dev/null || true
    fi
    "$bb" sleep 2
done
