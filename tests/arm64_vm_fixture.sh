#!/bin/sh
# Run on ARM64 with busybox-static, cpio, gzip, curl and CA certificates installed.
# An optional matching Alpine linux-virt APK supplies modules for UEFI/agent tests (requires depmod).
# A third argument optionally installs a statically linked ARM64 guest agent.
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
if [ -n "${2:-}" ]; then
    apk=$(realpath "$2")
    tar -xzf "$apk" -C "$stage/alpine" --warning=no-unknown-keyword
    cp "$stage/alpine/boot/vmlinuz-virt" "$output/vmlinuz"
    find "$stage/alpine/lib/modules" -name '*.ko.gz' -exec gzip -d {} +
    release=$(basename "$stage/alpine/lib/modules/"*)
    depmod -b "$stage/alpine" "$release"
else
    curl -fsSL "$alpine/vmlinuz-virt" -o "$output/vmlinuz"
    curl -fsSL "$alpine/initramfs-virt" -o "$stage/alpine-initramfs"
    (cd "$stage/alpine" && gzip -dc "$stage/alpine-initramfs" | cpio -id --quiet)
fi
cp -a "$stage/alpine/lib" "$stage/guest/"
if [ -n "${3:-}" ]; then
    install -m 0755 "$3" "$stage/guest/bin/remu-guest-agent"
fi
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
serial=/dev/ttyS0
if [ -d /sys/firmware/efi ]; then
    serial=/dev/ttyAMA0
fi
exec <"$serial" >"$serial" 2>&1
if [ -d /sys/firmware/efi ]; then
    echo REMU_ARM64_UEFI_BOOTED
    /bin/busybox modprobe efivarfs 2>/dev/null || true
    /bin/busybox mount -t efivarfs efivarfs /sys/firmware/efi/efivars
    variable=/sys/firmware/efi/efivars/RemuSmoke-109b94ca-505d-4696-82fd-1552b7236284
    if [ -f "$variable" ] && /bin/busybox grep -a -q REMU_ARM64_UEFI_DATA "$variable"; then
        echo REMU_ARM64_UEFI_VAR_PERSISTED
    fi
fi
if [ -x /bin/remu-guest-agent ]; then
    /bin/busybox modprobe vmw_vsock_virtio_transport
fi
echo 4 >/proc/sys/kernel/printk
echo "REMU_ARM64_GUEST_READY $(/bin/busybox uname -m)"
echo "REMU_ARM64_CPU_ONLINE $(/bin/busybox grep -c '^processor' /proc/cpuinfo)"
if [ -x /bin/remu-guest-agent ]; then
    /bin/remu-guest-agent serve &
fi
if [ -b /dev/vda ]; then
    echo REMU_ARM64_DISK_READY
    if /bin/busybox dd if=/dev/vda bs=512 count=1 2>/dev/null | /bin/busybox grep -a -q REMU_ARM64_DISK_DATA; then
        echo REMU_ARM64_DISK_PERSISTED
    fi
fi
while IFS= read -r line; do
    case "$line" in
        ping) echo REMU_ARM64_PONG ;;
        snap-before|snap-after)
            snapshot_value=$line
            printf '%s' "$snapshot_value" | /bin/busybox dd of=/dev/vda bs=512 count=1 conv=sync 2>/dev/null
            /bin/busybox sync
            echo "REMU_SNAPSHOT_SET $snapshot_value" ;;
        snap-check)
            echo "REMU_SNAPSHOT_MEMORY $snapshot_value"
            disk_value=$(/bin/busybox dd if=/dev/vda bs=512 count=1 2>/dev/null | /bin/busybox grep -a -o 'snap-before\|snap-after')
            echo "REMU_SNAPSHOT_DISK $disk_value" ;;
        uefivar)
            if [ -n "$variable" ]; then
                printf '\007\000\000\000REMU_ARM64_UEFI_DATA' >"$variable" &&
                    /bin/busybox grep -a -q REMU_ARM64_UEFI_DATA "$variable" &&
                    echo REMU_ARM64_UEFI_VAR_WRITTEN
            fi ;;
        cpucheck)
            count=$(/bin/busybox grep -c '^processor' /proc/cpuinfo)
            cpu=0
            jobs=
            while [ "$cpu" -lt "$count" ]; do
                mask=$(/bin/busybox printf '%x' "$((1 << cpu))")
                /bin/busybox taskset "$mask" /bin/busybox awk '{print "REMU_ARM64_CPU_WORK", $39}' /proc/self/stat &
                jobs="$jobs $!"
                cpu=$((cpu + 1))
            done
            for job in $jobs; do wait "$job"; done ;;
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
