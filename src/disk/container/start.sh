#!/bin/busybox sh
echo REMU_CONTAINER_READY
echo 'REMU_VM_EVENT boot_complete'
[ ! -f /remu-container-disabled ] || exit 0
if /bin/busybox stty -F /dev/ttyS1 115200 -echo 2>/dev/null; then
    exec >/dev/ttyS1 2>&1
fi
trap 'exit 0' TERM INT HUP
echo 'REMU_VM_EVENT program_start'
while :; do
    /bin/remu-workload </dev/null
    status=$?
    printf '\nREMU_VM_EVENT program_exit %s\n' "$status"
    printf 'REMu container process exited with status %s\n' "$status"
    /bin/busybox sync
    if [ ! -f /remu-container-restart ]; then
        echo 'REMU_VM_EVENT autostart_poweroff'
        /bin/busybox poweroff
        exit $?
    fi
    [ "$status" -eq 0 ] && exit 0
    echo 'REMu container restarting in 5 seconds'
    /bin/busybox sleep 5 || exit 0
    echo 'REMU_VM_EVENT program_restart'
done
