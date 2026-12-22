#!/usr/bin/env python3
"""Boot two disposable RBD linked clones and check their write isolation.

Use a UEFI Ubuntu test image with an interactive root serial console and
specify an unused sector outside all partitions. The source is read-only
throughout the guest test. Requires Python librados/librbd bindings.
"""

import argparse
import subprocess
import uuid

import rados
import rbd

from ceph_rbd_cluster import Client


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--api-url", required=True)
    parser.add_argument("--token-file", required=True)
    parser.add_argument("--remu", default="remu")
    parser.add_argument("--clone-via-api", action="store_true", help="create linked clones through the controller instead of the host CLI")
    parser.add_argument("--source", required=True, help="disposable RBD image name in remu-vm")
    parser.add_argument("--scratch-sector", required=True, type=int)
    parser.add_argument("--nodes", nargs=2, default=["node-a", "node-b"])
    args = parser.parse_args()
    if args.scratch_sector < 34:
        parser.error("scratch sector must be outside the GPT header and partition table")
    with open(args.token_file) as token:
        client = Client(args.api_url, token.read().strip())
    prefix = "remu-linked-test-" + uuid.uuid4().hex[:12]
    offset = args.scratch_sector * 512
    clones = []
    active = []
    with rados.Rados(conffile="/etc/ceph/ceph.conf", rados_id="remu") as cluster:
        with cluster.open_ioctx("remu-vm") as io:
            with rbd.Image(io, args.source, read_only=True) as image:
                before = image.read(offset, 512)
                size_gib = (image.size() + (1 << 30) - 1) >> 30
            try:
                for index, node in enumerate(args.nodes):
                    name = f"{prefix}-{index}"
                    uri = "rbd:remu-vm/" + name
                    if args.clone_via_api:
                        image = client.call("POST", "/v1/storage/rbd", {
                            "name": name, "size_gib": size_gib, "clone_from": args.source,
                        }, expected=201)
                        clones.append(name)
                        assert image["parent"] == "rbd:remu-vm/" + args.source, image
                    else:
                        subprocess.run([
                            args.remu, "disk", "clone", "--source",
                            "rbd:remu-vm/" + args.source, "--size", str(size_gib), uri,
                        ], check=True)
                        clones.append(name)
                    with rbd.Image(io, name, read_only=True) as image:
                        assert image.parent_info()[:2] == ("remu-vm", args.source)
                        assert image.read(offset, 512) == before
                    vm = client.start(name, node, uri, [])
                    active.append(vm)
                    print(f"{node}: started {vm}", flush=True)

                for index, vm in enumerate(active):
                    client.expect(vm, r"(?:root@[^\r\n]*# |remu-container:[^\r\n]*# )", seconds=180)
                    output = client.command(vm, "cat /etc/os-release | head -4; test -b /dev/vda && echo BOOT_DISK_OK")
                    assert "Ubuntu" in output and "BOOT_DISK_OK" in output, output
                    marker = clones[index]
                    output = client.command(vm,
                        f"printf '%s' '{marker}' | dd of=/dev/vda bs=512 seek={args.scratch_sector} conv=sync,fsync 2>/dev/null; "
                        f"dd if=/dev/vda bs=512 skip={args.scratch_sector} count=1 2>/dev/null | tr -d '\\000'; echo")
                    assert marker in output, output
                    print(f"{args.nodes[index]}: Ubuntu boot and guest write passed", flush=True)

                for index, vm in enumerate(active):
                    output = client.command(vm,
                        f"dd if=/dev/vda bs=512 skip={args.scratch_sector} count=1 2>/dev/null | tr -d '\\000'; echo")
                    assert clones[index] in output and clones[1 - index] not in output, output

                for vm in active[:]:
                    client.stop(vm)
                    client.call("DELETE", f"/v1/vms/{vm}", expected=204)
                    active.remove(vm)

                with rbd.Image(io, args.source, read_only=True) as image:
                    assert image.read(offset, 512) == before
                for name in clones:
                    with rbd.Image(io, name, read_only=True) as image:
                        assert image.read(offset, 512) == name.encode().ljust(512, b"\0")
                print("PASS: two nodes booted from linked clones; isolated writes persisted in Ceph; parent unchanged", flush=True)
            finally:
                errors = []
                for vm in active:
                    try:
                        client.stop(vm)
                        client.call("DELETE", f"/v1/vms/{vm}", expected=204)
                    except Exception as error:
                        errors.append(f"{vm}: {error}")
                for name in clones:
                    try:
                        client.call("DELETE", f"/v1/storage/rbd/{name}", expected=204)
                    except Exception as error:
                        errors.append(f"{name}: {error}")
                if errors:
                    raise RuntimeError("test resource cleanup failed: " + "; ".join(errors))


if __name__ == "__main__":
    main()
