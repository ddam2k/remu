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

gid=$("$bb" stat -c %g "$target") || { echo 'REMU_SHARE_GROUP_FAILED: cannot read GID'; exit 0; }
printf '%s\n' "$gid" > /remu-share-gid
login=0
if [ -x /bin/remu-workload ]; then
    login=
    config=/guest/.remu-container/config
    if [ ! -L /guest/.remu-container ] && [ ! -L "$config" ] && [ -f "$config" ]; then
        user=$("$bb" tr '\000' '\n' < "$config" | "$bb" head -n 1) || user=
        login=${user%%:*}
        login=${login:-0}
    fi
fi
set -- "$login"
if [ -f /remu-share-group-users ]; then
    while IFS= read -r account; do
        set -- "$@" "$account"
    done < /remu-share-group-users
fi
case "$path" in
    /etc|/etc/passwd|/etc/group|/etc/gshadow) echo 'REMU_SHARE_GROUP_FAILED: mount covers the account database' ;;
    *) "$bb" sh /bin/remu-share-group "$bb" /guest "$gid" "$@" || echo "REMU_SHARE_GROUP_FAILED: GID $gid" ;;
esac
