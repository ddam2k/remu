#!/bin/sh
# Run on ARM64 with busybox-static, cpio, gzip, curl and CA certificates installed.
set -eu
output=${1:?Usage: arm64_vm_fixture.sh OUTPUT_DIRECTORY}
test "$(uname -m)" = aarch64
mkdir -p "$output"
output=$(cd "$output" && pwd)
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/guest/bin" "$stage/guest/dev" "$stage/guest/proc" "$stage/alpine"
cp "$(command -v busybox)" "$stage/guest/bin/busybox"
ln -s busybox "$stage/guest/bin/sh"

alpine=https://dl-cdn.alpinelinux.org/alpine/v3.22/releases/aarch64/netboot
curl -fsSL "$alpine/vmlinuz-virt" -o "$output/vmlinuz"
curl -fsSL "$alpine/initramfs-virt" -o "$stage/alpine-initramfs"
(cd "$stage/alpine" && gzip -dc "$stage/alpine-initramfs" | cpio -id --quiet)
cp -a "$stage/alpine/lib" "$stage/guest/"
cat >"$stage/guest/init" <<'INIT'
#!/bin/sh
/bin/busybox mount -t devtmpfs devtmpfs /dev
/bin/busybox mount -t proc proc /proc
/bin/busybox modprobe virtio_mmio 2>/dev/null || true
/bin/busybox modprobe virtio_blk 2>/dev/null || true
exec </dev/ttyAMA0 >/dev/ttyAMA0 2>&1
echo "REMU_ARM64_GUEST_READY $(/bin/busybox uname -m)"
if [ -b /dev/vda ]; then
    echo REMU_ARM64_DISK_READY
    if /bin/busybox dd if=/dev/vda bs=512 count=1 2>/dev/null | /bin/busybox grep -a -q REMU_ARM64_DISK_DATA; then
        echo REMU_ARM64_DISK_PERSISTED
    fi
fi
while IFS= read -r line; do
    case "$line" in
        ping) echo REMU_ARM64_PONG ;;
        disk)
            printf REMU_ARM64_DISK_DATA | /bin/busybox dd of=/dev/vda bs=512 count=1 conv=sync 2>/dev/null
            /bin/busybox sync
            if /bin/busybox dd if=/dev/vda bs=512 count=1 2>/dev/null | /bin/busybox grep -a -q REMU_ARM64_DISK_DATA; then
                echo REMU_ARM64_DISK_RW
            fi ;;
        poweroff) /bin/busybox poweroff -f ;;
    esac
done
INIT
chmod +x "$stage/guest/init"
(cd "$stage/guest" && find . | cpio -o -H newc | gzip -c) >"$output/initramfs.cpio.gz"
