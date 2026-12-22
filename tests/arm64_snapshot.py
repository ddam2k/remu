#!/usr/bin/env python3
"""Verify full ARM64 KVM snapshot and same-VM restoration on a disposable RAW disk."""
import argparse
import json
import time
import uuid
from urllib.error import HTTPError
from urllib.request import Request, urlopen


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", default="http://127.0.0.1:8081")
    parser.add_argument("--token-file", required=True)
    parser.add_argument("--kernel", required=True)
    parser.add_argument("--initrd", required=True)
    parser.add_argument("--disk", required=True, help="existing disposable RAW disk on the node")
    parser.add_argument("--cpus", type=int, default=2)
    parser.add_argument("--incremental", action="store_true")
    args = parser.parse_args()
    with open(args.token_file) as token:
        headers = {"Authorization": "Bearer " + token.read().strip()}

    def api(path, body=None, expected=200, method=None, raw=False):
        if body is not None and not isinstance(body, bytes):
            body = json.dumps(body).encode()
        request = Request(args.url + path, data=body, headers=headers, method=method)
        if body is not None:
            request.add_header("Content-Type", "application/octet-stream" if raw else "application/json")
        try:
            response = urlopen(request, timeout=15)
        except HTTPError as error:
            response = error
        with response:
            data = response.read()
            assert response.code == expected, (path, response.code, data)
            return data if raw else json.loads(data) if data else None

    resources = api("/v1/node/resources")
    headers["x-remu-node-instance"] = resources["instance"]
    headers["x-remu-vm-id"] = "vm-" + uuid.uuid4().hex
    vm = "/v1/vms/" + headers["x-remu-vm-id"]
    boot = {"architecture": "aarch64", "kernel": args.kernel, "initrd": args.initrd,
            "disk": args.disk, "disk_controller": "virtio-blk", "cpus": args.cpus,
            "append": "rdinit=/init panic=-1", "memory_mib": 256, "no_network": True}
    request = {"name": headers["x-remu-vm-id"], "boot": boot}
    snapshots = []
    active = False

    def console():
        return api(vm + "/console", raw=True)

    def wait(check, description, timeout=90):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            guest = api(vm)
            assert guest["state"] != "failed", (guest, console()[-4000:])
            if check(guest):
                print("PASS " + description, flush=True)
                return
            time.sleep(.25)
        raise AssertionError((description, api(vm), console()[-4000:]))

    def send(command):
        api(vm + "/console", (command + "\n").encode(), expected=204, raw=True)

    def stop():
        if api(vm)["state"] not in ("stopped", "failed"):
            api(vm + "/stop", {}, expected=202)
            wait(lambda guest: guest["state"] == "stopped", "VM stop")
        api(vm, method="DELETE", expected=204)

    def capture(kind):
        api(vm + "/pause", {}, expected=202)
        wait(lambda guest: guest["state"] == "paused", "quiesce all vCPUs")
        job = api(vm + "/snapshots", {"type": kind}, expected=202)
        snapshot_id = job["id"]
        deadline = time.monotonic() + 120
        while time.monotonic() < deadline:
            job = api(vm + "/snapshots/" + snapshot_id)
            if job["state"] != "saving":
                break
            time.sleep(.25)
        assert job["state"] == "complete", job
        snapshots.append(snapshot_id)
        if kind == "incremental":
            assert job["parent"] == snapshots[-2] and job["delta"]["memory_bytes"] > 0, job
        print("PASS " + kind + " snapshot stored", job["stored_bytes"], flush=True)
        api(vm + "/resume", {}, expected=202)
        wait(lambda guest: guest["state"] == "running", "resume after snapshot")
        return snapshot_id

    try:
        api("/v1/vms", request, expected=202)
        active = True
        wait(lambda guest: guest["can_snapshot"] and b"REMU_ARM64_DISK_READY" in console(), "snapshot-capable guest boot")
        send("snap-before")
        wait(lambda guest: b"REMU_SNAPSHOT_SET snap-before" in console(), "guest writes initial memory and disk state")
        full = capture("full")
        send("snap-after")
        wait(lambda guest: b"REMU_SNAPSHOT_SET snap-after" in console(), "guest changes memory and disk")
        restore_points = [(full, b"snap-before")]
        if args.incremental:
            restore_points.append((capture("incremental"), b"snap-after"))
        stop()
        active = False

        for snapshot, expected in restore_points:
            api("/v1/vms", dict(request, snapshot_id=snapshot), expected=202)
            active = True
            wait(lambda guest: guest["state"] == "running" and guest["snapshot_base"] == snapshot, "snapshot restore")
            send("snap-check")
            wait(lambda guest: b"REMU_SNAPSHOT_MEMORY " + expected in console() and
                 b"REMU_SNAPSHOT_DISK " + expected in console(), "restored guest RAM and RAW disk contents")
            assert b"REMU_ARM64_GUEST_READY" not in console(), "guest was cold booted instead of restored"
            send("cpucheck")
            wait(lambda guest: all(f"REMU_ARM64_CPU_WORK {cpu}".encode() in console() for cpu in range(args.cpus)),
                 "all restored vCPUs execute")
            send("poweroff")
            wait(lambda guest: guest["state"] == "stopped", "restored guest poweroff")
            stop()
            active = False
    finally:
        if active:
            stop()
        for snapshot in reversed(snapshots):
            api("/v1/node/snapshots/" + snapshot, method="DELETE", expected=204)
    print("PASS snapshot cleanup", flush=True)


if __name__ == "__main__":
    main()
