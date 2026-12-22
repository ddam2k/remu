#!/bin/sh
# Build a disposable GPT/ESP disk from the ARM64 smoke kernel and initramfs.
# Requires the ARM64 systemd-stub, aarch64-linux-gnu-binutils, mtools and sfdisk.
set -eu
kernel=$(realpath "${1:?Usage: arm64_uefi_fixture.sh KERNEL INITRD STUB OUTPUT_DISK}")
initrd=$(realpath "${2:?missing initramfs}")
stub=$(realpath "${3:?missing linuxaa64.efi.stub}")
output=$(realpath -m "${4:?missing output disk}")
test ! -e "$output"
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
cd "$stage"
printf '%s\n' 'PRETTY_NAME="remu ARM64 UEFI smoke"' >osrel
printf '%s\0' 'console=ttyAMA0,115200 rdinit=/init panic=-1' >cmdline
base=$(aarch64-linux-gnu-objdump -p "$stub" | awk '$1 == "ImageBase" {print "0x" $2}')
test -n "$base"
osrel=$((base + 0x200000))
cmdline=$((osrel + 0x10000))
linux=$((cmdline + 0x10000))
initrd_vma=$(( (linux + $(stat -c %s "$kernel") + 0xffff) & ~0xffff ))
aarch64-linux-gnu-objcopy \
    --add-section .osrel=osrel --change-section-vma .osrel="$osrel" \
    --add-section .cmdline=cmdline --change-section-vma .cmdline="$cmdline" \
    --add-section ".linux=$kernel" --change-section-vma .linux="$linux" \
    --add-section ".initrd=$initrd" --change-section-vma .initrd="$initrd_vma" \
    "$stub" BOOTAA64.EFI
truncate -s 120M esp.img
mformat -i esp.img -F ::
mmd -i esp.img ::/EFI ::/EFI/BOOT
mcopy -i esp.img BOOTAA64.EFI ::/EFI/BOOT/BOOTAA64.EFI
truncate -s 128M disk.raw
printf 'label: gpt\nstart=2048,size=245760,type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B\n' | sfdisk disk.raw >/dev/null
dd if=esp.img of=disk.raw bs=1M seek=1 conv=notrunc status=none
mv disk.raw "$output"
