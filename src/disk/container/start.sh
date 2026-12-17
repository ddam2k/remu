#!/bin/busybox sh
echo REMU_CONTAINER_READY
if ( : >/dev/ttyS1 ) 2>/dev/null; then
    /bin/busybox stty -F /dev/ttyS1 115200 -echo
    exec >/dev/ttyS1 2>&1
fi
/bin/remu-workload </dev/null
status=$?
printf 'REMu container process exited with status %s\n' "$status"
/bin/busybox sync
