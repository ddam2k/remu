# The guest service reads this script only once per boot. Keep the original
# arguments across attempts and forward a service stop to the active child.
report() {
    printf '\nREMU_VM_EVENT %s\n' "$1" 2>/dev/null > /dev/ttyS0 || true
}

stop() {
    kill "$child" 2>/dev/null
    wait "$child" 2>/dev/null
    exit 0
}
trap stop TERM INT HUP

run() {
    exec "$@" <&0 &
    child=$!
    wait "$child"
}

report boot_complete
report program_start
while :; do
    run "$@"
    status=$?
    report "program_exit $status"
    if [ "$restart" -eq 0 ]; then
        report autostart_poweroff
        if [ -d /run/systemd/system ]; then
            systemctl --no-block poweroff
        else
            poweroff
        fi
        exit $?
    fi
    [ "$status" -eq 0 ] && exit 0
    printf 'REMu autostart exited with status %s, restarting in 5 seconds\n' "$status" >&2
    run sleep 5 || exit 0
    report program_restart
done
