#!/usr/bin/env bash
# Build the UEFI base and the temporary OCI installer on an x86-64 Ubuntu node.
set -euo pipefail

if [[ $# != 1 ]]; then
    echo "Usage: bash $0 NEW_OUTPUT_DIRECTORY" >&2
    exit 2
fi

kernel_release=${KERNEL_RELEASE:-6.8.0-155-generic}
image=ubuntu@sha256:2cdbdced2e493da98397988c0b9d4da21e8d4e4294a9bda51ee17d2df95e246a
mkdir -- "$1"
cd -- "$1"
work=$(mktemp -d "$PWD/.build.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT

(
    cd "$work"
    apt-get download "linux-image-unsigned-$kernel_release" "linux-modules-$kernel_release" \
        busybox-static dosfstools mtools python3-pefile systemd-boot-efi systemd-ukify zstd
    for package in ./*.deb; do
        dpkg-deb -x "$package" packages
    done
)
packages="$work/packages"
kernel_config="$packages/boot/config-$kernel_release"
for option in BLK_DEV_INITRD RD_GZIP EFI_STUB EFI_PARTITION DEVTMPFS SERIAL_8250_CONSOLE \
    VIRTIO_PCI VIRTIO_BLK VIRTIO_NET EXT4_FS; do
    grep -qx "CONFIG_$option=y" "$kernel_config" || {
        echo "$kernel_release requires CONFIG_$option=y" >&2
        exit 1
    }
done
mkdir installer
install -m 0644 "$packages/boot/vmlinuz-$kernel_release" installer/bzImage
install -m 0644 "$kernel_config" kernel.config

runtime="$work/runtime"
seed="$work/seed"
mkdir -p "$runtime"/{bin,dev,etc,guest,image,memory,proc,sys} "$seed"/{bin,dev,target}
install -m 0755 "$packages/usr/bin/busybox" "$runtime/bin/busybox"
install -m 0755 "$packages/usr/bin/busybox" "$seed/bin/busybox"
if grep -qx CONFIG_OVERLAY_FS=m "$kernel_config"; then
    module="$packages/lib/modules/$kernel_release/kernel/fs/overlayfs/overlay.ko.zst"
    "$packages/usr/bin/zstd" -q -d "$module" -o "$runtime/overlay.ko"
elif ! grep -qx CONFIG_OVERLAY_FS=y "$kernel_config"; then
    echo "$kernel_release requires OverlayFS" >&2
    exit 1
fi
if grep -qx CONFIG_VIRTIO_FS=m "$kernel_config"; then
    module="$packages/lib/modules/$kernel_release/kernel/fs/fuse/virtiofs.ko.zst"
    "$packages/usr/bin/zstd" -q -d "$module" -o "$runtime/remu-virtiofs.ko"
fi

cat > "$runtime/init" <<'EOF'
#!/bin/busybox sh
set -eu
bb=/bin/busybox
trap 'echo REMU_OCI_BOOT_FAILED; while :; do /bin/busybox sleep 60; done' EXIT
"$bb" mount -t devtmpfs devtmpfs /dev
exec </dev/console >/dev/console 2>&1
"$bb" mount -t proc proc /proc
"$bb" mount -t sysfs sysfs /sys
attempt=0
while [ ! -b /dev/vda2 ]; do
    [ "$attempt" -lt 20 ]
    "$bb" sleep 1
    attempt=$((attempt + 1))
done
"$bb" mount -t ext4 -o ro,noload /dev/vda2 /image
[ -x /image/usr/bin/bash ]
if [ -f /overlay.ko ]; then
    "$bb" insmod /overlay.ko
fi
"$bb" mount -t tmpfs -o mode=0755 tmpfs /memory
"$bb" mkdir /memory/upper /memory/work
"$bb" mount -t overlay -o lowerdir=/image,upperdir=/memory/upper,workdir=/memory/work overlay /guest
"$bb" mkdir -p /dev/pts
"$bb" mount -t devpts devpts /dev/pts
"$bb" mount -o rbind /dev /guest/dev
"$bb" mount -o bind /proc /guest/proc
"$bb" mount -o bind /sys /guest/sys
trap - EXIT
exec "$bb" init
EOF

cat > "$runtime/bin/start" <<'EOF'
#!/bin/busybox sh
set -eu
bb=/bin/busybox
"$bb" hostname ubuntu-oci-uki
printf 'ubuntu-oci-uki\n' > /guest/etc/hostname
printf '127.0.0.1 localhost\n127.0.1.1 ubuntu-oci-uki\n::1 localhost ip6-localhost ip6-loopback\n' > /guest/etc/hosts
"$bb" ip link set lo up
for device in /sys/class/net/*; do
    interface=${device##*/}
    if [ "$interface" != lo ]; then
        "$bb" ip link set "$interface" up
        "$bb" udhcpc -b -i "$interface" -O mtu -s /bin/dhcp
        break
    fi
done
printf '\nREMU_OCI_UKI_READY\n'
EOF

cat > "$runtime/bin/dhcp" <<'EOF'
#!/bin/busybox sh
set -eu
bb=/bin/busybox
case "$1" in
    deconfig)
        "$bb" ip -4 addr flush dev "$interface"
        ;;
    bound|renew)
        "$bb" ip -4 addr replace "$ip/${mask:-24}" dev "$interface"
        if [ -n "${mtu:-}" ]; then
            "$bb" ip link set "$interface" mtu "$mtu"
        fi
        if [ -n "${router:-}" ]; then
            "$bb" ip route replace default via "${router%% *}" dev "$interface"
        fi
        if [ -n "${dns:-}" ]; then
            for server in $dns; do printf 'nameserver %s\n' "$server"; done > /guest/etc/resolv.conf
        fi
        ;;
esac
EOF

cat > "$runtime/bin/guest-shell" <<'EOF'
#!/bin/busybox sh
export HOME=/root USER=root LOGNAME=root SHELL=/bin/bash TERM=vt100
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
exec /bin/busybox chroot /guest /bin/bash -il
EOF

cat > "$runtime/etc/inittab" <<'EOF'
::sysinit:/bin/start
ttyS0::respawn:/bin/guest-shell
::ctrlaltdel:/bin/busybox reboot
::shutdown:/bin/busybox sync
EOF
chmod 0755 "$runtime/init" "$runtime/bin/"{start,dhcp,guest-shell}

pack_initramfs() {
    (cd "$1"; find . -print0 | cpio --null --quiet -o -H newc --owner=0:0 | gzip -n -1)
}
pack_initramfs "$runtime" > "$work/boot-initramfs.cpio.gz"
(cd "$runtime"; find . -type d -printf '%p/\n' -o -type f -printf '%p\n' | sed 's/^\.//' | LC_ALL=C sort) \
    > initramfs-files.txt
printf 'ID=ubuntu\nVERSION_ID=24.04\nPRETTY_NAME="REmu Ubuntu OCI"\n' > "$work/os-release"
export PYTHONPATH="$packages/usr/lib/python3/dist-packages${PYTHONPATH:+:$PYTHONPATH}"
"$packages/usr/bin/ukify" build --stub "$packages/usr/lib/systemd/boot/efi/linuxx64.efi.stub" \
    --linux installer/bzImage --initrd "$work/boot-initramfs.cpio.gz" \
    --cmdline 'console=ttyS0,115200n8 rdinit=/init' --os-release "@$work/os-release" \
    --uname "$kernel_release" --output "$work/BOOTX64.EFI"
"$packages/usr/bin/ukify" inspect "$work/BOOTX64.EFI" > uki-sections.txt

truncate -s 2G base.raw
sgdisk --clear --new=1:2048:+64M --typecode=1:ef00 --change-name=1:REMu-ESP \
    --new=2:0:0 --typecode=2:8300 --change-name=2:Ubuntu-OCI base.raw
read -r esp_start esp_sectors root_start root_sectors < <(sfdisk --json base.raw | python3 -c \
    'import json,sys; print(*(p[key] for p in json.load(sys.stdin)["partitiontable"]["partitions"] for key in ("start","size")))')
truncate -s "$((esp_sectors * 512))" "$work/esp.fat"
"$packages/usr/sbin/mkfs.fat" -F 32 -n REMU-ESP "$work/esp.fat"
"$packages/usr/bin/mmd" -i "$work/esp.fat" ::/EFI ::/EFI/BOOT
"$packages/usr/bin/mcopy" -i "$work/esp.fat" "$work/BOOTX64.EFI" ::/EFI/BOOT/BOOTX64.EFI
"$packages/usr/bin/mdir" -i "$work/esp.fat" -b -s ::/ | sed 's/^:://' | LC_ALL=C sort > esp-files.txt

truncate -s "$((root_sectors * 512))" "$work/root.ext4"
mkfs.ext4 -q -F -L remu-oci-root -E lazy_itable_init=0,lazy_journal_init=0 "$work/root.ext4"
dd if="$work/esp.fat" of=base.raw bs=1M oflag=seek_bytes seek="$((esp_start * 512))" \
    conv=notrunc,sparse status=none
dd if="$work/root.ext4" of=base.raw bs=1M oflag=seek_bytes seek="$((root_start * 512))" \
    conv=notrunc,sparse status=none
qemu-img convert -f raw -O qcow2 -c base.raw base.qcow2

docker pull --platform linux/amd64 "$image"
docker image save -o "$work/image.tar" "$image"
python3 - "$work/image.tar" "$seed/ubuntu.tar" "$image" <<'PY'
import gzip
import hashlib
import json
from pathlib import Path, PurePosixPath
import shutil
import sys
import tarfile

with tarfile.open(sys.argv[1]) as archive:
    digest = sys.argv[3].split('@')[1].removeprefix('sha256:')
    manifest = archive.extractfile(f'blobs/sha256/{digest}').read()
    if hashlib.sha256(manifest).hexdigest() != digest:
        raise SystemExit('Unexpected OCI manifest digest')
    image = json.loads(manifest)
    if len(image['layers']) != 1:
        raise SystemExit('Expected the pinned single-layer Ubuntu OCI image')
    layer = image['layers'][0]['digest'].removeprefix('sha256:')
    data = archive.extractfile(f'blobs/sha256/{layer}')
    if hashlib.file_digest(data, 'sha256').hexdigest() != layer:
        raise SystemExit('Unexpected OCI layer digest')
    data.seek(0)
    with gzip.GzipFile(fileobj=data) as source, open(sys.argv[2], 'wb') as destination:
        shutil.copyfileobj(source, destination)

paths = {'/'}
with tarfile.open(sys.argv[2]) as archive:
    for member in archive:
        path = PurePosixPath(member.name)
        if path == PurePosixPath('.'):
            continue
        if path.is_absolute() or '..' in path.parts or path.name.startswith('.wh.') or member.pax_headers:
            raise SystemExit(f'Unexpected entry in pinned Ubuntu layer: {member.name}')
        paths.add(f'/{path}' + ('/' if member.isdir() else ''))
Path('oci-files.txt').write_text('\n'.join(sorted(paths)) + '\n')
PY

cat > "$seed/init" <<'EOF'
#!/bin/busybox sh
set -eu
bb=/bin/busybox
trap 'echo REMU_OCI_INSTALL_FAILED; while :; do /bin/busybox sleep 60; done' EXIT
"$bb" mount -t devtmpfs devtmpfs /dev
exec </dev/console >/dev/console 2>&1
attempt=0
while [ ! -b /dev/vda2 ]; do
    [ "$attempt" -lt 20 ]
    "$bb" sleep 1
    attempt=$((attempt + 1))
done
"$bb" mount -t ext4 /dev/vda2 /target
[ -d /target/lost+found ]
[ ! -e /target/etc/os-release ]
"$bb" tar -xpf /ubuntu.tar -C /target
"$bb" umount /target
echo REMU_OCI_INSTALL_COMPLETE
trap - EXIT
while :; do "$bb" sleep 60; done
EOF
chmod 0755 "$seed/init"
pack_initramfs "$seed" > installer/initramfs.cpio.gz

{
    printf 'kernel_release=%s\nsource_image=%s\n' "$kernel_release" "$image"
    sha256sum base.raw installer/bzImage installer/initramfs.cpio.gz
    printf '%s  /EFI/BOOT/BOOTX64.EFI\n' "$(sha256sum "$work/BOOTX64.EFI" | cut -d ' ' -f 1)"
} > build-info.txt
printf 'Prepared %s\n' "$PWD"
