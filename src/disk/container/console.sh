#!/bin/busybox sh
set -eu
bb=/bin/busybox
tools=/run/remu-console
if [ "${1-}" = prepare ]; then
    "$bb" mkdir -m 0755 "/guest$tools"
    : > "/guest$tools/busybox"
    "$bb" mount -o bind "$bb" "/guest$tools/busybox"
    "$bb" mount -o remount,bind,ro "/guest$tools/busybox"
    "$bb" chroot /guest "$tools/busybox" --install -s "$tools"
    exit
fi

export HOME=/ TERM=xterm
export PS1='remu-container:\w# '
if [ -x "/guest$tools/busybox" ]; then
    export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:$tools"
    exec "$bb" chroot /guest "$tools/busybox" sh -i
fi
echo 'REMu could not prepare the container shell. The guest disk is mounted at /guest.'
cd /guest
exec "$bb" sh -i
