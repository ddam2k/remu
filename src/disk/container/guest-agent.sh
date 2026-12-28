#!/bin/busybox sh
set -eu
for name in vsock vmw_vsock_virtio_transport_common vmw_vsock_virtio_transport; do
    if [ ! -d "/sys/module/$name" ]; then
        /bin/busybox insmod "/remu-$name.ko"
    fi
done
/bin/remu-guest-agent serve </dev/null >/dev/console 2>&1 &
