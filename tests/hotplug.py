#!/usr/bin/env python3
"""Exercise real guest-agent vsock and RAW/RBD hotplug on a disposable node.

Use a copyable Alpine root disk with serial root login and the static
remu-guest-agent already installed. Optional --rbd creates and removes a
uniquely named disposable image in the configured remu-vm Ceph pool.
"""
import argparse
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import tempfile
import time
import urllib.request
import uuid

from alpine import port
from ceph_rbd_cluster import Client, login, wait


def preflight():
    for path in ("/dev/kvm", "/dev/vhost-vsock"):
        try:
            fd = os.open(path, os.O_RDWR)
            os.close(fd)
        except OSError as error:
            raise RuntimeError(f"{path}: {error.strerror}") from error


def ceph_command(*args):
    identity = os.environ.get("REMU_CEPH_ID", "remu").removeprefix("client.")
    return [
        "rbd", "--id", identity,
        "--conf", os.environ.get("REMU_CEPH_CONF", "/etc/ceph/ceph.conf"),
        "--keyring", os.environ.get("REMU_CEPH_KEYRING", "/etc/ceph/ceph.client.remu.keyring"),
        *args,
    ]


def start(client, boot_path):
    instance = client.call("GET", "/v1/node/resources")["instance"]
    vm = "vm-" + uuid.uuid4().hex
    payload = {"name": "hotplug-test", "boot": {
        "disk": str(boot_path), "disk_controller": "virtio-blk", "firmware": "uefi",
        "nic": "virtio-net", "no_network": True, "guest_agent": True,
        "memory_mib": 512, "cpus": 1,
    }}
    request = urllib.request.Request(
        client.url + "/v1/vms", method="POST", data=json.dumps(payload).encode(),
        headers={"Authorization": f"Bearer {client.token}", "Content-Type": "application/json",
                 "X-Remu-VM-Id": vm, "X-Remu-Node-Instance": instance},
    )
    with urllib.request.urlopen(request, timeout=30) as response:
        assert json.load(response)["id"] == vm
    return vm


def device_for(client, vm, serial):
    assert re.fullmatch(r"remu-[a-f0-9]{15}", serial)
    result = client.command(vm, "for d in /sys/block/vd*; do "
                            f'if [ "$(cat "$d/serial")" = "{serial}" ]; then '
                            'basename "$d"; fi; done')
    names = re.findall(r"(?m)^\s*(vd[a-z]+)\s*$", result)
    assert len(names) == 1, result
    return "/dev/" + names[0]


def exercise(client, vm, kind, name):
    route = f"/v1/vms/{vm}/hotplug"
    marker = "remu-" + uuid.uuid4().hex
    attachment = client.call("POST", route, {"kind": kind, "name": name})
    assert attachment["guest_ready"], attachment
    device = device_for(client, vm, attachment["serial"])
    result = client.command(vm, f"printf '%s' '{marker}' | dd of={device} bs=1 conv=fsync 2>/dev/null && echo write-ok")
    assert "write-ok" in result, result
    detached = client.call("DELETE", f"{route}/{attachment['slot']}")
    assert detached["serial"] == attachment["serial"]
    assert not client.call("GET", route)
    attachment = client.call("POST", route, {"kind": kind, "name": name})
    assert attachment["guest_ready"], attachment
    device = device_for(client, vm, attachment["serial"])
    result = client.command(vm, f"dd if={device} bs=1 count={len(marker)} 2>/dev/null; echo")
    assert marker in result, result
    client.call("DELETE", f"{route}/{attachment['slot']}")
    assert not client.call("GET", route)
    assert client.status(vm)["state"] == "running"
    print(f"PASS: {kind} attach, guest write, detach, reattach and persisted data")


def exercise_busy(client, vm, name):
    route = f"/v1/vms/{vm}/hotplug"
    attachment = client.call("POST", route, {"kind": "raw", "name": name})
    assert attachment["guest_ready"], attachment
    device = device_for(client, vm, attachment["serial"])
    result = client.command(vm, f"mkswap {device} && swapon {device} && echo swap-ok")
    assert "swap-ok" in result, result
    failure = client.call("DELETE", f"{route}/{attachment['slot']}", expected=409)
    assert "swap" in failure, failure
    assert "swapoff-ok" in client.command(vm, f"swapoff {device} && echo swapoff-ok")
    client.call("DELETE", f"{route}/{attachment['slot']}")
    print("PASS: active swap prevents detach; swapoff permits detach")


def exercise_mixed(client, vm, raw_name, rbd_name):
    route = f"/v1/vms/{vm}/hotplug"
    raw = client.call("POST", route, {"kind": "raw", "name": raw_name})
    rbd = client.call("POST", route, {"kind": "rbd", "name": rbd_name})
    assert raw["guest_ready"] and rbd["guest_ready"]
    assert raw["slot"] != rbd["slot"]
    device = device_for(client, vm, rbd["serial"])
    marker = "mixed-" + uuid.uuid4().hex
    assert "mixed-ok" in client.command(
        vm, f"printf '{marker}' | dd of={device} bs=1 conv=fsync 2>/dev/null && echo mixed-ok")
    client.call("DELETE", f"{route}/{raw['slot']}")
    device = device_for(client, vm, rbd["serial"])
    assert marker in client.command(vm, f"dd if={device} bs=1 count={len(marker)} 2>/dev/null; echo")
    client.call("DELETE", f"{route}/{rbd['slot']}")
    assert not client.call("GET", route)
    print("PASS: simultaneous RAW/RBD; removing RAW preserves RBD device and data")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check-env", action="store_true")
    parser.add_argument("--remud", type=Path)
    parser.add_argument("--boot-disk", type=Path)
    parser.add_argument("--password-file", type=Path)
    parser.add_argument("--agent-path", default="/usr/local/bin/remu-guest-agent")
    parser.add_argument("--rbd", action="store_true", help="also create a disposable RBD test volume")
    args = parser.parse_args()
    preflight()
    if args.check_env:
        print("PASS: KVM and vhost-vsock devices are accessible")
        return
    if not all((args.remud, args.boot_disk, args.password_file)):
        parser.error("--remud, --boot-disk and --password-file are required")
    with tempfile.TemporaryDirectory(prefix="remu-hotplug-") as directory:
        root = Path(directory)
        boot_path = root / "boot.raw"
        subprocess.run(["cp", "--sparse=always", "--reflink=auto", args.boot_disk, boot_path], check=True)
        address = f"127.0.0.1:{port()}"
        state = root / "state"
        state.mkdir()
        token = state / "api.token"
        server = subprocess.Popen([str(args.remud.resolve()), "--role", "node", "--listen", address,
                                   "--snapshots", str(state)], cwd=root)
        vm = None
        rbd_name = None
        try:
            def ready():
                if server.poll() is not None:
                    raise RuntimeError("test remud exited")
                try:
                    client = Client("http://" + address, token.read_text().strip())
                    client.call("GET", "/v1/node/resources")
                    return client
                except (OSError, RuntimeError):
                    return None
            client = wait(ready, "node API")
            vm = start(client, boot_path)
            login(client, vm, args.password_file.read_text().strip())
            result = client.command(vm, f"test -x {shlex.quote(args.agent_path)} && echo agent-installed")
            assert "agent-installed" in result, result
            client.send(vm, f"{shlex.quote(args.agent_path)} serve >/tmp/remu-agent.log 2>&1 &")
            def agent_ready():
                try:
                    return client.call("GET", f"/v1/vms/{vm}/agent")["protocol"] == 1
                except RuntimeError:
                    return False
            wait(agent_ready, "guest agent vsock")
            print("PASS: host/guest agent hello")
            client.call("POST", "/v1/node/storage/raw", {"name": "hotplug", "size_gib": 1}, expected=(200, 201))
            exercise(client, vm, "raw", "hotplug")
            exercise_busy(client, vm, "hotplug")
            if args.rbd:
                candidate = "hotplug-test-" + uuid.uuid4().hex
                subprocess.run(ceph_command("create", "remu-vm/" + candidate, "--size", "64M",
                                             "--image-feature", "layering,exclusive-lock"), check=True)
                rbd_name = candidate
                exercise(client, vm, "rbd", rbd_name)
                exercise_mixed(client, vm, "hotplug", rbd_name)
        finally:
            if vm:
                try:
                    client.stop(vm)
                except (RuntimeError, OSError):
                    pass
            server.terminate()
            try:
                server.wait(timeout=20)
            except subprocess.TimeoutExpired:
                server.kill()
                server.wait()
            if rbd_name:
                subprocess.run(ceph_command("rm", "remu-vm/" + rbd_name), check=True)


if __name__ == "__main__":
    main()
