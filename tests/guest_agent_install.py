#!/usr/bin/env python3
"""Install the Guest Agent on disposable copies of Linux and container disks."""
import argparse
import base64
import os
from pathlib import Path
import tempfile
import time

from alpine import Rig, copy, expect, wait


def check_agent(rig, vm, name):
    deadline = time.monotonic() + 180
    last = None
    while time.monotonic() < deadline:
        try:
            hello = rig.call(f"/{vm}/agent")
            expect(hello["protocol"] == 1 and hello["boot_id"], hello)
            processes = rig.call(f"/{vm}/processes")
            expect(processes["total"] > 0, processes)
            print(name, "agent connected", hello["version"], "processes", processes["total"], flush=True)
            return hello["boot_id"]
        except RuntimeError as error:
            last = error
            state = rig.call("/" + vm)
            if state["state"] == "failed":
                raise AssertionError(state["error"]) from error
            time.sleep(1)
    raise AssertionError(f"{name}: {last}; serial tail: {rig.console(vm)[-2300:]}")


def run(rig, name, source, container):
    volumes = rig.state / "volumes"
    volumes.mkdir(parents=True)
    disk = volumes / (name + ".raw")
    copy(source, disk)
    try:
        rig.start_server()
        boot = {"disk": str(disk), "firmware": "uefi", "disk_controller": "virtio-blk",
                "memory_mib": 1024, "cpus": 2, "nic": "virtio-net"}
        if container:
            job = rig.call(resource="/v1/container-jobs", status=202, data={
                "kind": "vm", "node": "alpine", "name": "nginx", "cpus": 1, "memory_mib": 512,
                "image": {"image": "nginx:1.28.3-alpine", "size_bytes": 2 << 30}})

            def prepared():
                current = rig.call(resource="/v1/container-jobs/" + job["id"])
                expect(current["state"] != "failed", current)
                return current if current["state"] == "complete" else None

            vm = wait(prepared, "container import", 180)["vm_id"]
            rig.text(vm, "REMU_CONTAINER_READY", 60)
        else:
            wait(lambda: rig.call(resource="/v1/networks/default")["gateway_ready"], "gateway", 60)
            # Exercise installation on an already initialized NoCloud instance.
            key = base64.b64encode(b"\0\0\0\x0bssh-ed25519\0\0\0 " + os.urandom(32)).decode()
            if not rig.args.serial:
                boot["cloud_init"] = {"ssh_public_key": "ssh-ed25519 " + key}
            vm = rig.make_vm(name, boot, lan="default", network="lan")
            rig.text(vm, r"root@.*#" if rig.args.serial else r"Cloud-init .*finished", 180)
        rig.call(f"/{vm}/agent", status=409)
        check = rig.call(f"/{vm}/agent/install")
        expect(check["needs_stop"] and check["method"] == ("initramfs" if container else "cloud_init"), check)
        rig.call(f"/{vm}/agent/install", data={}, status=409)
        rig.call(f"/{vm}/agent/install/serial", data={}, status=409)
        rig.stop(vm)
        rig.call(f"/{vm}/agent/install", data={}, status=202)
        rig.state_is(vm, "running")
        if rig.args.serial:
            rig.text(vm, r"root@.*#", 90)
            expect(rig.call(f"/{vm}/agent/install")["serial_available"], "missing serial option")
            rig.call(f"/{vm}/agent/install/serial", data={}, status=204)
        before = check_agent(rig, vm, name)
        if container:
            rig.text(vm, "REMU_CONTAINER_READY", 60)
        elif not rig.args.serial:
            rig.text(vm, r"Cloud-init .*finished", 120)
        rig.stop(vm)
        rig.call(f"/{vm}/start", data={}, status=202)
        rig.state_is(vm, "running")
        after = check_agent(rig, vm, name)
        expect(before != after, "boot ID was reused")
        if not container and not rig.args.serial:
            rig.text(vm, r"Cloud-init .*finished", 120)
        rig.stop(vm)
        print("PASS", name, "installation and cold restart", flush=True)
    finally:
        rig.stop_server()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, required=True)
    parser.add_argument("--disk", type=Path, required=True)
    parser.add_argument("--name", required=True)
    parser.add_argument("--underlay-ip")
    parser.add_argument("--serial", action="store_true", help="test a disposable Linux disk with a root shell on ttyS0 and no cloud-init")
    parser.add_argument("--container", action="store_true", help="use --disk as the container-base RAW")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="remu-agent-test-") as directory:
        run(Rig(args, directory), "container-base" if args.container else args.name, args.disk, args.container)
