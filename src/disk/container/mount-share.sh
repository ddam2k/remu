#!/bin/busybox sh
set -eu
bb=/bin/busybox
path=$("$bb" cat /remu-share-path)
trap 'echo "REMU_SHARE_MOUNT_FAILED: $path"' EXIT
if ! "$bb" grep -qw virtiofs /proc/filesystems; then
    "$bb" insmod /remu-virtiofs.ko
fi
# Walk the image's directories without following symlinks out of the guest root.
target=/guest
rest=${path#/}
while [ -n "$rest" ]; do
    part=${rest%%/*}
    target="$target/$part"
    [ ! -L "$target" ]
    [ -d "$target" ] || "$bb" mkdir "$target"
    if [ "$rest" = "$part" ]; then
        break
    fi
    rest=${rest#*/}
done
"$bb" mount -t virtiofs remu-share "$target"
trap - EXIT
printf 'REMU_SHARE_MOUNTED %s\n' "$path"
