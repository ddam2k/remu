#!/bin/busybox sh
echo REMU_CONTAINER_READY
if /bin/busybox stty -F /dev/ttyS1 115200 -echo 2>/dev/null; then
    exec >/dev/ttyS1 2>&1
fi
trap 'exit 0' TERM INT HUP
while :; do
    /bin/remu-workload </dev/null
    status=$?
    printf 'REMu container process exited with status %s\n' "$status"
    /bin/busybox sync
    [ "$status" -eq 0 ] && exit 0
    [ -f /remu-container-restart ] || exit "$status"
    echo 'REMu container restarting in 5 seconds'
    /bin/busybox sleep 5 || exit 0
done
