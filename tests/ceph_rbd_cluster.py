#!/usr/bin/env python3
"""Verify one RBD boot image and two dedicated data images on two remu nodes.

The data images are overwritten at offset zero. Use disposable test images.
"""
import argparse
import json
import re
import time
import urllib.error
import urllib.request
import uuid


def wait(check, description, seconds=90):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        value = check()
        if value:
            return value
        time.sleep(0.25)
    raise RuntimeError(f"timed out: {description}")


class Client:
    def __init__(self, url, token):
        self.url = url.rstrip("/")
        self.token = token

    def call(self, method, path, body=None, node=None, expected=200):
        headers = {"Authorization": f"Bearer {self.token}"}
        if node:
            headers["X-Remu-Target-Node"] = node
        if isinstance(body, dict):
            body = json.dumps(body).encode()
            headers["Content-Type"] = "application/json"
        request = urllib.request.Request(
            self.url + path, method=method, data=body, headers=headers)
        try:
            with urllib.request.urlopen(request, timeout=20) as reply:
                data = reply.read()
                if reply.status not in (expected if isinstance(expected, tuple) else (expected,)):
                    raise RuntimeError(f"{method} {path}: HTTP {reply.status}: {data!r}")
                return json.loads(data) if data and not path.endswith("/console") else data.decode(errors="replace")
        except urllib.error.HTTPError as error:
            if error.code == expected:
                return error.read().decode(errors="replace")
            raise RuntimeError(f"{method} {path}: HTTP {error.code}: {error.read()!r}") from error

    def status(self, vm):
        return self.call("GET", f"/v1/vms/{vm}")

    def console(self, vm):
        return self.call("GET", f"/v1/vms/{vm}/console")

    def send(self, vm, line):
        self.call("POST", f"/v1/vms/{vm}/console", (line + "\r").encode(), expected=204)

    def expect(self, vm, pattern, seconds=300):
        def found():
            status = self.status(vm)
            if status["state"] == "failed":
                raise RuntimeError(f"VM {vm} failed: {status['error']}")
            return re.search(pattern, self.console(vm))
        return wait(found, f"VM {vm} console pattern {pattern!r}", seconds)

    def command(self, vm, shell):
        marker = "RBD" + uuid.uuid4().hex[:12]
        self.send(vm, f"printf '\\n{marker}:'; {shell}; echo ':END'")
        self.expect(vm, rf"\n{marker}:(?s:.*?):END")
        text = self.console(vm)
        return text.rsplit(f"\n{marker}:", 1)[1].split(":END", 1)[0]

    def start(self, name, node, boot, data):
        payload = {"name": name, "boot": {
            "disk": boot, "data_disks": data, "disk_controller": "virtio-blk",
            "firmware": "uefi", "nic": "virtio-net", "no_network": True,
            "memory_mib": 1024, "cpus": 1}}
        vm = self.call("POST", "/v1/vms", payload, node=node, expected=202)["id"]
        wait(lambda: self.status(vm)["state"] == "running", f"VM {vm} running")
        return vm

    def stop(self, vm):
        self.call("POST", f"/v1/vms/{vm}/stop", {}, expected=(200, 202))
        wait(lambda: self.status(vm)["state"] in ("stopped", "failed"), f"VM {vm} stopped")


def login(client, vm, password):
    client.expect(vm, r"login: ")
    client.send(vm, "root")
    client.expect(vm, r"Password: ")
    client.send(vm, password)
    client.expect(vm, r":~# ")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--api-url", default="http://127.0.0.1:8080")
    parser.add_argument("--token-file", required=True)
    parser.add_argument("--password-file", required=True)
    parser.add_argument("--boot-disk", required=True)
    parser.add_argument("--data-disk", action="append", required=True)
    parser.add_argument("--nodes", nargs=2, default=["node-a", "node-b"])
    args = parser.parse_args()
    if len(args.data_disk) != 2:
        parser.error("provide exactly two disposable --data-disk images")
    client = Client(args.api_url, open(args.token_file).read().strip())
    password = open(args.password_file).read().strip()
    marker = "remu-ceph-" + uuid.uuid4().hex[:12]
    active = None
    try:
        active = client.start(marker + "-a", args.nodes[0], args.boot_disk, args.data_disk)
        print(f"started RBD VM on {args.nodes[0]}", flush=True)
        login(client, active, password)
        result = client.command(active,
            "test -b /dev/vda && test -b /dev/vdb && test -b /dev/vdc && echo devices-ok")
        assert "devices-ok" in result, result
        for number, device in enumerate(("vdb", "vdc"), start=1):
            text = f"{marker}-data{number}"
            result = client.command(active,
                f"printf '{text}' | dd of=/dev/{device} bs=1 seek=0 conv=fsync 2>/dev/null; "
                f"dd if=/dev/{device} bs=1 count={len(text)} 2>/dev/null; echo")
            assert text in result, result
        assert marker in client.command(active,
            f"printf '{marker}' >/root/remu-ceph-proof; sync; cat /root/remu-ceph-proof")
        duplicate = {"name": marker + "-duplicate", "boot": {
            "disk": args.boot_disk, "data_disks": args.data_disk,
            "disk_controller": "virtio-blk", "firmware": "uefi", "no_network": True}}
        client.call("POST", "/v1/vms", duplicate, node=args.nodes[1], expected=409)
        print("first node read/write and duplicate attachment check passed", flush=True)
        client.stop(active)
        active = None
        active = client.start(marker + "-b", args.nodes[1], args.boot_disk, args.data_disk)
        print(f"started RBD VM on {args.nodes[1]}; waiting for guest login", flush=True)
        login(client, active, password)
        assert marker in client.command(active, "cat /root/remu-ceph-proof")
        for number, device in enumerate(("vdb", "vdc"), start=1):
            text = f"{marker}-data{number}"
            result = client.command(active,
                f"dd if=/dev/{device} bs=1 count={len(text)} 2>/dev/null; echo")
            assert text in result, result
        second_marker = marker + "-node-b"
        for number, device in enumerate(("vdb", "vdc"), start=1):
            text = f"{second_marker}-data{number}"
            result = client.command(active,
                f"printf '{text}' | dd of=/dev/{device} bs=1 seek=0 conv=fsync 2>/dev/null; "
                f"dd if=/dev/{device} bs=1 count={len(text)} 2>/dev/null; echo")
            assert text in result, result
        assert second_marker in client.command(active,
            f"printf '{second_marker}' >/root/remu-ceph-proof; sync; cat /root/remu-ceph-proof")
        print("second node read/write passed; checking persistence on first node", flush=True)
        client.stop(active)
        active = None
        active = client.start(marker + "-a-return", args.nodes[0], args.boot_disk, args.data_disk)
        login(client, active, password)
        assert second_marker in client.command(active, "cat /root/remu-ceph-proof")
        for number, device in enumerate(("vdb", "vdc"), start=1):
            text = f"{second_marker}-data{number}"
            result = client.command(active,
                f"dd if=/dev/{device} bs=1 count={len(text)} 2>/dev/null; echo")
            assert text in result, result
        print("PASS: both nodes booted from RBD and wrote boot plus two data disks; cross-node persistence and duplicate attach verified")
    finally:
        if active:
            client.stop(active)


if __name__ == "__main__":
    main()
