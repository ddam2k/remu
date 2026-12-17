#!/bin/busybox sh
set -eu
bb=$1
root=$2
gid=$3
login=$4
shift 4
etc=$root/etc
passwd=$etc/passwd
group=$etc/group

[ -d "$etc" ] && [ ! -L "$etc" ]
[ ! -L "$passwd" ] && [ ! -L "$group" ]
# Numeric OCI users need not have a passwd entry. The launcher handles their groups.
[ -f "$passwd" ] || passwd=/dev/null
case "$login" in
    ''|*[!A-Za-z0-9_.\$-]*) accounts= ;;
    *) accounts=$("$bb" awk -F: -v login="$login" '
        (login ~ /^[0-9]+$/ ? ($3 ~ /^[0-9]+$/ && $3 + 0 == login + 0) : $1 == login) {
            print $1; exit
        }
    ' "$passwd") ;;
esac
case "$accounts" in *[!A-Za-z0-9_.\$-]*) accounts= ;; esac
for account do
    case "$account" in ''|*[!A-Za-z0-9_.\$-]*) continue ;; esac
    if "$bb" awk -F: -v login="$account" '$1 == login { found = 1; exit } END { exit !found }' "$passwd"; then
        accounts="${accounts:+$accounts }$account"
    else
        printf 'REMU_SHARE_GROUP_SKIPPED: user %s not found\n' "$account" >&2
    fi
done
[ -n "$accounts" ] || exit 0

tmp=$("$bb" mktemp "$etc/.remu-group.XXXXXX")
trap '"$bb" rm -f -- "$tmp"' EXIT
input=/dev/null
if [ -f "$group" ]; then
    "$bb" cp -p "$group" "$tmp"
    input=$group
else
    "$bb" chmod 0644 "$tmp"
fi
"$bb" awk -F: -v gid="$gid" -v accounts="$accounts" '
    BEGIN {
        OFS = ":"
        count = split(accounts, users, " ")
    }
    function append_members(list,    members, present, n, i, user) {
        n = split(list, members, ",")
        for (i = 1; i <= n; i++) present[members[i]] = 1
        for (i = 1; i <= count; i++) {
            user = users[i]
            if (user in present) continue
            list = (list == "" ? user : list "," user)
            present[user] = 1
        }
        return list
    }
    {
        names[$1] = 1
        if (!found && NF == 4 && $3 ~ /^[0-9]+$/ && $3 + 0 == gid + 0) {
            found = 1
            $4 = append_members($4)
        }
        print
    }
    END {
        if (!found) {
            base = "remu-share-" gid
            name = base
            for (i = 1; name in names; i++) name = base "-" i
            print name, "x", gid, append_members("")
        }
    }
' "$input" > "$tmp"
if ! "$bb" cmp -s "$input" "$tmp"; then
    "$bb" mv -f -- "$tmp" "$group"
fi
