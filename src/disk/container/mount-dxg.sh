#!/bin/busybox sh
set -eu
bb=/bin/busybox

"$bb" insmod /remu_dxg.ko
test -c /dev/dxg
# The container VM is isolated from the host; allow its configured workload user.
"$bb" chmod 0666 /dev/dxg
"$bb" mkdir -p /guest/usr/lib/wsl
"$bb" mount -o bind /usr/lib/wsl /guest/usr/lib/wsl
"$bb" mount -o remount,bind,ro /guest/usr/lib/wsl
test -r /guest/usr/lib/wsl/lib/libcuda.so.1
echo REMU_CONTAINER_GPU_READY
