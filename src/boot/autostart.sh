# The guest service reads this script only once per boot. Keep the original
# arguments across attempts and forward a service stop to the active child.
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

while :; do
    run "$@"
    status=$?
    [ "$status" -eq 0 ] && exit 0
    printf 'REMu autostart exited with status %s, restarting in 5 seconds\n' "$status" >&2
    run sleep 5 || exit 0
done
