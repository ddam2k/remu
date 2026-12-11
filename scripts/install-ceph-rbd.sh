#!/usr/bin/env bash
set -euo pipefail

# This installer is intentionally specific to the host described in
# docs/ceph-rbd-install.md. Never run it against another disk layout.
OSD_PARTITION=/dev/sda2
OSD_UUID=7FBC-7D76
OLD_MOUNT=/mnt/hdd2
MON_IP=10.1.0.4
VG=remu_ceph_osd
LV=osd0
POOL=remu-vm
CLIENT=remu

fail() { echo "ERROR: $*" >&2; exit 1; }
note() { echo "==> $*"; }
ceph_cli() { cephadm shell -- ceph "$@"; }
rbd_cli() { cephadm shell -- rbd "$@"; }

[[ ${1:-} == --check || $# -eq 0 ]] || fail "usage: $0 [--check]"
[[ -b $OSD_PARTITION ]] || fail "$OSD_PARTITION is not a block device"
[[ $(readlink -f "/dev/disk/by-uuid/$OSD_UUID") == "$OSD_PARTITION" ]] ||
  fail "expected exFAT UUID is not on $OSD_PARTITION"
[[ $(lsblk -dn -o PKNAME "$OSD_PARTITION") == sda ]] ||
  fail "$OSD_PARTITION is not on /dev/sda"
[[ $(findmnt -n -o SOURCE --target /boot/efi) == /dev/sda1 ]] ||
  fail "EFI partition is not /dev/sda1; disk layout changed"
[[ $(findmnt -n -o SOURCE --target /) != "$OSD_PARTITION" ]] ||
  fail "$OSD_PARTITION contains the root filesystem"
[[ $(findmnt -n -o SOURCE --target "$OLD_MOUNT") == "$OSD_PARTITION" ]] ||
  fail "$OSD_PARTITION is not mounted at $OLD_MOUNT"
[[ $(findmnt -n -o FSTYPE --target "$OLD_MOUNT") == exfat ]] ||
  fail "$OLD_MOUNT is not exFAT"
ip -4 -o addr show dev wgclient | grep -q " $MON_IP/" ||
  fail "monitor address $MON_IP is not on wgclient"
awk -v uuid="UUID=$OSD_UUID" -v mount="$OLD_MOUNT" \
  '$1 == uuid && $2 == mount {found++} END {exit found == 1 ? 0 : 1}' /etc/fstab ||
  fail "expected single $OLD_MOUNT entry missing from /etc/fstab"
[[ ! -e /etc/ceph/ceph.conf ]] || fail "Ceph is already configured; refusing a second bootstrap"
[[ ! -e "/dev/$VG/$LV" ]] || fail "the Ceph OSD logical volume already exists"
[[ -z $(pvs --noheadings -o pv_name "$OSD_PARTITION" 2>/dev/null || true) ]] ||
  fail "$OSD_PARTITION is already an LVM physical volume"
systemctl is-active --quiet docker || fail "Docker is not running"
systemctl is-active --quiet ssh || fail "SSH is not running"

note "Target: $OSD_PARTITION ($(lsblk -dn -o SIZE "$OSD_PARTITION")), currently $OLD_MOUNT"
note "Preserved: /dev/sda1 EFI partition and /dev/sdb2 root filesystem"
note "Ceph MON: $MON_IP; one BlueStore OSD; RBD pool: $POOL; replication: 1"
if [[ ${1:-} == --check ]]; then
  note "Preflight passed. No changes made."
  exit 0
fi
(( EUID == 0 )) || fail "run with sudo: sudo bash $0"

note "Install Ceph Squid host tools from the Ubuntu 24.04 repositories"
apt-get update
DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
  cephadm ceph-common lvm2 python3-jinja2
cephadm check-host --expect-hostname "$(hostname -s)"

note "Bootstrap one host without Dashboard or the monitoring stack"
cephadm bootstrap --mon-ip "$MON_IP" --skip-mon-network --single-host-defaults \
  --skip-dashboard --skip-monitoring-stack --skip-firewalld

# Both cephadm and wg-quick normally start after network-online.target, so
# that target alone does not order them relative to each other. The MON binds
# to wgclient's address and must start after the interface exists.
fsid=$(awk '$1 == "fsid" && $2 == "=" {print $3}' /etc/ceph/ceph.conf)
[[ $fsid =~ ^[0-9a-f-]{36}$ ]] || fail "could not read the new Ceph FSID"
unit_override="/etc/systemd/system/ceph-$fsid@.service.d/10-wgclient.conf"
mkdir -p "$(dirname "$unit_override")"
cat > "$unit_override" <<'EOF'
[Unit]
Requires=wg-quick@wgclient.service
After=wg-quick@wgclient.service
EOF
systemctl daemon-reload

ceph_cli config set global public_network 10.1.0.0/24

# The host also runs KVM guests. Keep the OSD memory target below cephadm's
# default 70% of total RAM.
ceph_cli config set mgr mgr/cephadm/autotune_memory_target_ratio 0.2
ceph_cli config set osd osd_memory_target_autotune true
ceph_cli orch apply mgr --placement=1

# A single OSD requires one copy. Keep the warning that this has no redundancy.
ceph_cli config set mon mon_allow_pool_size_one true
ceph_cli config set global osd_pool_default_size 1
ceph_cli config set global osd_pool_default_min_size 1

note "Unmount only $OSD_PARTITION; keep /dev/sda1 mounted"
umount "$OLD_MOUNT"
fstab_backup="/etc/fstab.before-remu-ceph-$(date +%Y%m%d%H%M%S)"
cp -a /etc/fstab "$fstab_backup"
awk -v uuid="UUID=$OSD_UUID" -v mount="$OLD_MOUNT" \
  '$1 == uuid && $2 == mount {print "# Replaced by Ceph OSD on /dev/sda2: " $0; next} {print}' \
  "$fstab_backup" > /etc/fstab.remu-ceph.new
install -m 644 /etc/fstab.remu-ceph.new /etc/fstab
rm /etc/fstab.remu-ceph.new
note "fstab backup: $fstab_backup"

note "Erase the exFAT signature on $OSD_PARTITION and create its OSD LV"
wipefs --all --force "$OSD_PARTITION"
pvcreate --yes "$OSD_PARTITION"
vgcreate "$VG" "$OSD_PARTITION"
lvcreate -l 100%FREE -n "$LV" "$VG"

note "Deploy the OSD on /dev/$VG/$LV"
ceph_cli orch daemon add osd "$(hostname -s):/dev/$VG/$LV"

note "Wait for the OSD to come up"
ready=0
for _ in $(seq 1 60); do
  if ceph_cli osd stat --format json | python3 -c \
      'import json,sys; s=json.load(sys.stdin); sys.exit(0 if s.get("num_up_osds",0) >= 1 else 1)' \
      2>/dev/null; then
    ready=1
    break
  fi
  sleep 5
done
(( ready == 1 )) || fail "OSD did not become up within 5 minutes; inspect ceph -s and ceph orch ps"

note "Create a single-copy RBD pool and a restricted VM client"
ceph_cli osd pool create "$POOL" 32
ceph_cli osd pool set "$POOL" size 1 --yes-i-really-mean-it
ceph_cli osd pool set "$POOL" min_size 1
rbd_cli pool init "$POOL"

# The 19.2.7 container generates aes256k keys by default; Ubuntu's 19.2.3
# ceph-common cannot parse them. Permit a legacy AES key only for this
# pool-limited VM client, so host librbd and QEMU can access RBD.
ceph_cli mon set auth_allowed_ciphers aes,aes256k
umask 077
client_keyring="/etc/ceph/ceph.client.$CLIENT.keyring"
ceph_cli auth get-or-create --key-type=aes "client.$CLIENT" mon 'profile rbd' \
  osd "profile rbd pool=$POOL" mgr "profile rbd pool=$POOL" \
  > "$client_keyring.tmp"
test -s "$client_keyring.tmp" || fail "Ceph did not write the VM client keyring"
mv "$client_keyring.tmp" "$client_keyring"
chmod 600 "$client_keyring"
ceph_cli config set mon 'mon auth allow insecure key' false

# The mgr may have created its internal pool before the one-copy default was set.
if ceph_cli osd pool ls | grep -Fxq .mgr; then
  ceph_cli osd pool set .mgr size 1 --yes-i-really-mean-it
  ceph_cli osd pool set .mgr min_size 1
fi

note "Check RBD access using the restricted client"
rbd --id "$CLIENT" -p "$POOL" ls
ceph_cli -s
ceph_cli osd tree
ceph_cli osd pool ls detail
note "Installation complete. POOL_NO_REDUNDANCY is expected with one OSD."
