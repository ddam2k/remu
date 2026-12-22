#!/usr/bin/env python3
"""Verify a disposable two-node cluster and a prepared code-server RAW disk.

Both VMs must be running, have an agent and a root serial console, and reside
on different nodes. The RAW development volume must belong to VM A's node.
This test creates and removes its own RBD image and writes a temporary marker
to the dedicated development workspace.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import shlex
import subprocess
import uuid

from ceph_rbd_cluster import Client, wait
from hotplug import ceph_command, device_for


def route(vm):
    return f"/v1/vms/{vm}/hotplug"


def detach(client, vm, attachment):
    client.call("DELETE", f"{route(vm)}/{attachment['id']}", expected=204)


def exercise_rbd(a, vm_a, b, vm_b, name):
    volume = {"kind": "rbd", "name": name}

    def attach(pair):
        client, vm = pair
        try:
            return client.call("POST", route(vm), volume)
        except RuntimeError as error:
            if "HTTP 409" not in str(error):
                raise
            return None

    pairs = [(a, vm_a), (b, vm_b)]
    with ThreadPoolExecutor(max_workers=2) as pool:
        results = list(pool.map(attach, pairs))
    assert sum(result is not None for result in results) == 1, results
    winner = next(index for index, result in enumerate(results) if result is not None)
    client, vm = pairs[winner]
    other, other_vm = pairs[1 - winner]
    attachment = results[winner]
    assert attachment["guest_ready"], attachment
    device = device_for(client, vm, attachment["serial"])
    marker = uuid.uuid4().hex
    assert "write-ok" in client.command(vm, f"printf '%s' '{marker}' | dd of={device} bs=1 conv=fsync 2>/dev/null && echo write-ok")
    client.call("DELETE", f"/v1/storage/rbd/{name}", expected=409)
    detach(client, vm, attachment)
    attachment = other.call("POST", route(other_vm), volume)
    assert attachment["guest_ready"], attachment
    device = device_for(other, other_vm, attachment["serial"])
    assert marker in other.command(other_vm, f"dd if={device} bs=1 count={len(marker)} 2>/dev/null; echo")
    detach(other, other_vm, attachment)
    print("PASS: cluster RBD reservation, deletion guard and cross-node data persistence", flush=True)


def exercise_development(client, vm, name, user, port):
    volume = {"kind": "raw", "name": name}
    development = f"/v1/vms/{vm}/development"
    marker = "remu-test-" + uuid.uuid4().hex
    path = shlex.quote(f"/run/remu-development/workspace/{marker}")

    def start(attachment):
        request = {"attachment_id": attachment["id"], "user": user, "port": port}
        session = client.call("POST", development, request)
        assert session["running"] and session.get("password"), "development start failed"
        wait(lambda: client.call("GET", development)["ready"], "code-server HTTP health", 60)
        assert "status" in client.command(vm, f"wget -qO- http://127.0.0.1:{port}/healthz; echo")
        assert client.call("POST", development, request)["password"] == session["password"]

    attachment = client.call("POST", route(vm), volume)
    assert attachment["guest_ready"], attachment
    start(attachment)
    assert "write-ok" in client.command(vm, f"printf '%s' '{marker}' > {path} && sync && echo write-ok")
    client.call("DELETE", f"{route(vm)}/{attachment['id']}", expected=409)
    client.call("DELETE", development)
    detach(client, vm, attachment)
    attachment = client.call("POST", route(vm), volume)
    assert attachment["guest_ready"], attachment
    start(attachment)
    assert marker in client.command(vm, f"cat {path}; rm -f {path}; sync")
    client.call("DELETE", development)
    detach(client, vm, attachment)
    assert client.status(vm)["state"] == "running"
    print("PASS: code-server health, busy detach guard, clean stop and persistent workspace", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--controller-a", required=True)
    parser.add_argument("--controller-b", required=True)
    parser.add_argument("--token-file", required=True, type=Path)
    parser.add_argument("--vm-a", required=True)
    parser.add_argument("--vm-b", required=True)
    parser.add_argument("--development-volume", required=True)
    parser.add_argument("--guest-user", default="developer")
    parser.add_argument("--guest-port", type=int, default=8080)
    args = parser.parse_args()
    token = args.token_file.read_text().strip()
    a, b = Client(args.controller_a, token), Client(args.controller_b, token)
    assert a.status(args.vm_a)["node"] != b.status(args.vm_b)["node"], "two distinct nodes required"
    for client, vm in ((a, args.vm_a), (b, args.vm_b)):
        assert client.status(vm)["state"] == "running"
        assert client.call("GET", f"/v1/vms/{vm}/agent")["protocol"] == 1
        assert not client.call("GET", route(vm)), "use VMs without active hotplug disks"
    assert not a.call("GET", f"/v1/vms/{args.vm_a}/development").get("slot")
    name = "hotplug-test-" + uuid.uuid4().hex
    subprocess.run(ceph_command("create", "remu-vm/" + name, "--size", "64M", "--image-feature", "layering,exclusive-lock"), check=True)
    try:
        exercise_rbd(a, args.vm_a, b, args.vm_b, name)
        exercise_development(a, args.vm_a, args.development_volume, args.guest_user, args.guest_port)
    finally:
        for client, vm in ((a, args.vm_a), (b, args.vm_b)):
            for attachment in client.call("GET", route(vm)):
                if attachment["volume"] == {"kind": "rbd", "name": name}:
                    detach(client, vm, attachment)
                elif vm == args.vm_a and attachment["volume"] == {"kind": "raw", "name": args.development_volume}:
                    client.call("DELETE", f"/v1/vms/{vm}/development")
                    detach(client, vm, attachment)
        subprocess.run(ceph_command("rm", "remu-vm/" + name), check=True)


if __name__ == "__main__":
    main()
