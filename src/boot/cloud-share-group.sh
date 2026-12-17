set -eu
path=$1
shift
findmnt -n -t virtiofs -S remu-share -M "$path" >/dev/null || exit 0
case "$path" in /etc|/etc/passwd|/etc/group|/etc/gshadow) exit 0 ;; esac
default_user=$(cloud-init query merged_system_cfg.system_info.default_user.name 2>/dev/null) ||
    default_user=$(cloud-init query merged_cfg.system_info.default_user.name 2>/dev/null) || default_user=
if [ -n "$default_user" ]; then
    set -- "$default_user" "$@"
fi
gid=$(stat -c %g -- "$path") || { echo 'REMU_SHARE_GROUP_FAILED: cannot read GID' >&2; exit 0; }

group_entry() {
    if command -v getent >/dev/null; then
        getent group "$1"
    else
        awk -F: -v key="$1" '$1 == key || $3 == key { print; found = 1; exit } END { exit !found }' /etc/group
    fi
}

join_share_group() {
    group=$(group_entry "$gid" | cut -d: -f1)
    if [ -z "$group" ]; then
        group=remu-share-$gid
        index=0
        while group_entry "$group" >/dev/null; do
            index=$((index + 1))
            group=remu-share-$gid-$index
        done
        if command -v groupadd >/dev/null; then
            groupadd -g "$gid" -- "$group" || return 1
        else
            addgroup -g "$gid" "$group" || return 1
        fi
    fi
    if command -v usermod >/dev/null; then
        usermod -a -G "$group" -- "$1"
    else
        addgroup "$1" "$group"
    fi
}

# Cloud-init can create accounts after bootcmd. The same script retries in runcmd.
for user do
    if ! groups=$(id -G -- "$user" 2>/dev/null); then
        printf 'REMU_SHARE_GROUP_SKIPPED: user %s not found\n' "$user" >&2
        continue
    fi
    case " $groups " in *" $gid "*) continue ;; esac
    join_share_group "$user" || printf 'REMU_SHARE_GROUP_FAILED: user %s, GID %s\n' "$user" "$gid" >&2
done
