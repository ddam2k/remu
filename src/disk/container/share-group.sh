#!/bin/busybox sh
set -eu
bb=$1
root=$2
gid=$3
login=${4:-0}
etc=$root/etc
passwd=$etc/passwd
group=$etc/group

[ -d "$etc" ] && [ ! -L "$etc" ]
[ ! -L "$passwd" ] && [ ! -L "$group" ]
# Numeric OCI users need not have a passwd entry. The launcher handles their groups.
[ -f "$passwd" ] || exit 0
case "$login" in *[!A-Za-z0-9_.\$-]*) exit 1 ;; esac
account=$("$bb" awk -F: -v login="$login" '
    (login ~ /^[0-9]+$/ ? ($3 ~ /^[0-9]+$/ && $3 + 0 == login + 0) : $1 == login) {
        print $1; exit
    }
' "$passwd")
[ -n "$account" ] || exit 0
case "$account" in *[!A-Za-z0-9_.\$-]*) exit 1 ;; esac

tmp=$("$bb" mktemp "$etc/.remu-group.XXXXXX")
trap '"$bb" rm -f -- "$tmp"' EXIT
input=/dev/null
if [ -f "$group" ]; then
    "$bb" cp -p "$group" "$tmp"
    input=$group
else
    "$bb" chmod 0644 "$tmp"
fi
"$bb" awk -F: -v gid="$gid" -v account="$account" '
    BEGIN { OFS = ":" }
    {
        names[$1] = 1
        if (!found && NF == 4 && $3 ~ /^[0-9]+$/ && $3 + 0 == gid + 0) {
            found = 1
            n = split($4, members, ",")
            for (i = 1; i <= n; i++) if (members[i] == account) { print; next }
            $4 = ($4 == "" ? account : $4 "," account)
        }
        print
    }
    END {
        if (!found) {
            base = "remu-share-" gid
            name = base
            for (i = 1; name in names; i++) name = base "-" i
            print name, "x", gid, account
        }
    }
' "$input" > "$tmp"
if ! "$bb" cmp -s "$input" "$tmp"; then
    "$bb" mv -f -- "$tmp" "$group"
fi
