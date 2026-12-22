#!/bin/sh
# Run on ARM64 with busybox-static, cpio, gzip, curl and CA certificates installed.
set -eu
output=${1:?Usage: arm64_vm_fixture.sh OUTPUT_DIRECTORY}
test "$(uname -m)" = aarch64
mkdir -p "$output"
output=$(cd "$output" && pwd)
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/guest/bin" "$stage/guest/dev" "$stage/guest/proc" "$stage/guest/sys" "$stage/alpine"
cp "$(command -v busybox)" "$stage/guest/bin/busybox"
ln -s busybox "$stage/guest/bin/sh"

alpine=https://dl-cdn.alpinelinux.org/alpine/v3.22/releases/aarch64/netboot
curl -fsSL "$alpine/vmlinuz-virt" -o "$output/vmlinuz"
curl -fsSL "$alpine/initramfs-virt" -o "$stage/alpine-initramfs"
(cd "$stage/alpine" && gzip -dc "$stage/alpine-initramfs" | cpio -id --quiet)
cp -a "$stage/alpine/lib" "$stage/guest/"
cat >"$stage/guest/bin/remu-dhcp" <<'DHCP'
#!/bin/sh
case "$1" in
    bound|renew)
        /bin/busybox ifconfig "$interface" "$ip" netmask "$subnet" up
        if [ -n "$router" ]; then
            /bin/busybox ip route replace default via "${router%% *}" dev "$interface"
        fi ;;
esac
DHCP
chmod +x "$stage/guest/bin/remu-dhcp"
cat >"$stage/guest/init" <<'INIT'
#!/bin/sh
/bin/busybox mount -t devtmpfs devtmpfs /dev
/bin/busybox mount -t proc proc /proc
/bin/busybox mount -t sysfs sysfs /sys
/bin/busybox modprobe virtio_mmio 2>/dev/null || true
/bin/busybox modprobe virtio_blk 2>/dev/null || true
exec </dev/ttyS0 >/dev/ttyS0 2>&1
echo "REMU_ARM64_GUEST_READY $(/bin/busybox uname -m)"
echo "REMU_ARM64_CPU_ONLINE $(/bin/busybox grep -c '^processor' /proc/cpuinfo)"
if [ -b /dev/vda ]; then
    echo REMU_ARM64_DISK_READY
    if /bin/busybox dd if=/dev/vda bs=512 count=1 2>/dev/null | /bin/busybox grep -a -q REMU_ARM64_DISK_DATA; then
        echo REMU_ARM64_DISK_PERSISTED
    fi
fi
while IFS= read -r line; do
    case "$line" in
        ping) echo REMU_ARM64_PONG ;;
        cpucheck)
            count=$(/bin/busybox grep -c '^processor' /proc/cpuinfo)
            cpu=0
            while [ "$cpu" -lt "$count" ]; do
                mask=$(/bin/busybox printf '%x' "$((1 << cpu))")
                /bin/busybox taskset "$mask" /bin/busybox awk '{print "REMU_ARM64_CPU_WORK", $39}' /proc/self/stat &
                cpu=$((cpu + 1))
            done
            wait ;;
        disk)
            printf REMU_ARM64_DISK_DATA | /bin/busybox dd of=/dev/vda bs=512 count=1 conv=sync 2>/dev/null
            /bin/busybox sync
            if /bin/busybox dd if=/dev/vda bs=512 count=1 2>/dev/null | /bin/busybox grep -a -q REMU_ARM64_DISK_DATA; then
                echo REMU_ARM64_DISK_RW
            fi ;;
        network)
            /bin/busybox modprobe af_packet 2>/dev/null || true
            /bin/busybox modprobe virtio_net 2>/dev/null || true
            /bin/busybox ip link set eth0 up &&
            /bin/busybox udhcpc -i eth0 -s /bin/remu-dhcp -n -q -t 5 -T 2 &&
            /bin/busybox mkdir -p /www &&
            echo REMU_ARM64_NET_OK >/www/index.html &&
            /bin/busybox httpd -p 9876 -h /www &&
            echo REMU_ARM64_NET_READY ;;
        poweroff) /bin/busybox poweroff -f ;;
    esac
done
INIT
chmod +x "$stage/guest/init"
(cd "$stage/guest" && find . | cpio -o -H newc | gzip -c) >"$output/initramfs.cpio.gz"
