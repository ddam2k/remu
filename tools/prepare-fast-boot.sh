#!/usr/bin/env bash
# Extract an installed Alpine or Ubuntu kernel and initrd from an ext4 partition.
set -euo pipefail

if (($# < 1 || $# > 2)); then
    echo "Usage: $0 DISK_IMAGE [ROOT_PARTITION_NUMBER]" >&2
    exit 2
fi

disk=$(realpath -- "$1")
partition=${2:-2}
if [[ ! -f $disk || ! $partition =~ ^[1-9][0-9]*$ ]]; then
    echo "Expected a RAW disk image and a positive partition number." >&2
    exit 2
fi

read -r offset length < <(
    sfdisk --json -- "$disk" | python3 -c '
import json, sys
table = json.load(sys.stdin)["partitiontable"]
part = next((p for p in table["partitions"]
             if p["node"].removeprefix(table["device"]).lstrip("p") == sys.argv[1]), None)
if part is None:
    raise SystemExit("Root partition not found")
sector = table.get("sectorsize", 512)
print(part["start"] * sector, part["size"] * sector)
' "$partition"
)

loop=$(losetup --find --show --read-only --offset "$offset" --sizelimit "$length" -- "$disk")
assets=
manifest=
published=false
cleanup() {
    losetup --detach "$loop"
    if [[ -n $manifest ]]; then rm -f -- "$manifest"; fi
    if [[ -n $assets && $published == false ]]; then
        rm -f -- "$assets/vmlinuz" "$assets/initrd"
        rmdir -- "$assets"
    fi
}
trap cleanup EXIT

if [[ $(blkid -p -s TYPE -o value -- "$loop") != ext4 ]]; then
    echo "The selected partition must be ext4 and contain /boot." >&2
    exit 1
fi
uuid=$(blkid -p -s UUID -o value -- "$loop")
boot=$(debugfs -R 'ls -p /boot' "$loop")
read -r kernel initrd < <(
    awk -F/ '
        $6 ~ /^vmlinuz-[A-Za-z0-9.+~-]+$/ && $7 > 0 {k[substr($6, 9)] = $6}
        $6 ~ /^initrd[.]img-[A-Za-z0-9.+~-]+$/ && $7 > 0 {i[substr($6, 12)] = $6}
        $6 ~ /^initramfs-[A-Za-z0-9.+~-]+$/ && $7 > 0 {i[substr($6, 11)] = $6}
        END {for (v in k) if (v in i) print k[v], i[v]}
    ' <<< "$boot" | sort -V | tail -n 1
) || true
if [[ -z ${kernel:-} || -z ${initrd:-} ]]; then
    echo "No matching kernel and initrd were found under /boot." >&2
    exit 1
fi

assets=$(mktemp -d -- "$disk.fastboot.XXXXXX")
(
    cd -- "$assets"
    debugfs -R "dump /boot/$kernel vmlinuz" "$loop"
    debugfs -R "dump /boot/$initrd initrd" "$loop"
    test -s vmlinuz -a -s initrd
)
manifest=$(mktemp -- "$disk.boot.json.XXXXXX")
python3 -c '
import json, sys
assets, uuid, initrd = sys.argv[1:]
options = " modules=sd-mod,usb-storage,ext4 rootfstype=ext4" if initrd.startswith("initramfs-") else ""
json.dump({"kernel": assets + "/vmlinuz", "initrd": assets + "/initrd", "args": "root=UUID=" + uuid + " ro" + options},
          sys.stdout, indent=2)
print()
' "$(basename -- "$assets")" "$uuid" "$initrd" > "$manifest"
mv -f -- "$manifest" "$disk.boot.json"
manifest=
published=true
printf 'Prepared %s using %s\n' "$disk.boot.json" "$kernel"
