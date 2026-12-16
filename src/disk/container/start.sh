#!/bin/busybox sh
echo REMU_CONTAINER_READY
/bin/remu-workload
status=$?
printf 'REMu container process exited with status %s\n' "$status"
/bin/busybox sync
