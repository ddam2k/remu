set -eu
path=$1
findmnt -n -t virtiofs -S remu-share -M "$path" >/dev/null || exit 0
case "$path" in /etc|/etc/passwd|/etc/group|/etc/gshadow) exit 0 ;; esac
user=$(cloud-init query merged_system_cfg.system_info.default_user.name 2>/dev/null) ||
    user=$(cloud-init query merged_cfg.system_info.default_user.name 2>/dev/null) || exit 0
# Cloud-init may create the default user after bootcmd runs.
groups=$(id -G -- "$user" 2>/dev/null) || exit 0
gid=$(stat -c %g -- "$path")
case " $groups " in *" $gid "*) exit 0 ;; esac

group_entry() {
    if command -v getent >/dev/null; then
        getent group "$1"
    else
        awk -F: -v key="$1" '$1 == key || $3 == key { print; found = 1; exit } END { exit !found }' /etc/group
    fi
}

group=$(group_entry "$gid" | cut -d: -f1)
if [ -z "$group" ]; then
    group=remu-share-$gid
    index=0
    while group_entry "$group" >/dev/null; do
        index=$((index + 1))
        group=remu-share-$gid-$index
    done
    if command -v groupadd >/dev/null; then
        groupadd -g "$gid" -- "$group"
    else
        addgroup -g "$gid" "$group"
    fi
fi
if command -v usermod >/dev/null; then
    usermod -a -G "$group" -- "$user"
else
    addgroup "$user" "$group"
fi
