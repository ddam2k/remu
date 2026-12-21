#!/usr/bin/env bash
# Prepare a host-specific NVIDIA WSL runtime for the container VM's boot kernel.
set -euo pipefail

if [[ $# != 3 ]]; then
    echo "Usage: $0 KERNEL_RELEASE WSL_NVIDIA_DRIVER_DIRECTORY OUTPUT_DIRECTORY" >&2
    exit 2
fi
release=$1
driver_dir=$(realpath -- "$2")
output_dir=$3
source_dir=$(cd -- "$(dirname -- "$0")" && pwd)
[[ "$release" =~ ^[0-9][A-Za-z0-9._+-]{0,127}$ ]]
[[ "$driver_dir" == /usr/lib/wsl/drivers/* && -d "$driver_dir" ]]
[[ -f "$driver_dir/libcuda.so.1.1" ]]
headers="/usr/src/linux-headers-$release"
[[ -d "$headers" ]] || { echo "Missing guest kernel headers: $headers" >&2; exit 1; }

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir -p "$work/module" "$work/root/usr/lib/wsl/lib"
cp "$source_dir/Makefile" "$source_dir/remu_dxg.c" "$work/module/"
make -C "$work/module" KDIR="$headers"
install -m 0644 "$work/module/remu_dxg.ko" "$work/root/remu_dxg.ko"

wsl="$work/root/usr/lib/wsl"
for library in libcuda.so.1 libdxcore.so libnvidia-ml.so.1; do
    install -m 0755 "/usr/lib/wsl/lib/$library" "$wsl/lib/$library"
done
ln -s libcuda.so.1 "$wsl/lib/libcuda.so"
ln -s libnvidia-ml.so.1 "$wsl/lib/libnvidia-ml.so"
target="$wsl/drivers/$(basename -- "$driver_dir")"
mkdir -p "$target"
for library in libcuda.so.1.1 libnvidia-ml.so.1 libnvdxgdmal.so.1 \
    libnvidia-gpucomp.so libnvidia-ptxjitcompiler.so.1 \
    libnvidia-nvvm.so.4 libnvidia-nvvm70.so.4 nvcubins.bin; do
    if [[ -f "$driver_dir/$library" ]]; then
        install -m 0755 "$driver_dir/$library" "$target/$library"
    fi
done
mkdir -p "$output_dir"
archive=$(mktemp -- "$output_dir/.dxg-container.XXXXXXXX")
trap 'rm -rf -- "$work"; rm -f -- "$archive"' EXIT
(cd "$work/root"; find . -print0 | cpio --null --quiet -o -H newc --owner=0:0 | gzip -n -1) > "$archive"
chmod 0644 "$archive"
mv -fT -- "$archive" "$output_dir/$release.cpio.gz"
echo "Prepared $output_dir/$release.cpio.gz"
