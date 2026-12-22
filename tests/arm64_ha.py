#!/usr/bin/env python3
"""Verify ARM64 snapshot replication and recovery between isolated Jetson nodes."""
import argparse
import json
import subprocess
import time
import uuid
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen


CHUNK = 1 << 20
ARTIFACTS = "/v1/node/artifacts/"


class Node:
    def __init__(self, url, token_file, vm_id):
        self.url = url
        with open(token_file) as token:
            self.headers = {"Authorization": "Bearer " + token.read().strip()}
        sample = self.call("/v1/node/resources")
        assert sample["architecture"] == "aarch64", sample
        self.headers.update({"x-remu-node-instance": sample["instance"], "x-remu-vm-id": vm_id})
        self.vm = "/v1/vms/" + vm_id

    def call(self, path, body=None, expected=200, method=None, raw=False):
        if body is not None and not isinstance(body, bytes):
            body = json.dumps(body).encode()
        request = Request(self.url + path, data=body, headers=self.headers, method=method)
        if body is not None:
            request.add_header("Content-Type", "application/octet-stream" if raw else "application/json")
        try:
            response = urlopen(request, timeout=180)
        except HTTPError as error:
            response = error
        with response:
            data = response.read()
            assert response.code == expected, (path, response.code, data)
            return data if raw else json.loads(data) if data else None

    def console(self):
        return self.call(self.vm + "/console", raw=True)

    def send(self, command):
        self.call(self.vm + "/console", (command + "\n").encode(), expected=204, raw=True)

    def wait(self, predicate, description, timeout=120):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            guest = self.call(self.vm)
            assert guest["state"] != "failed", (guest, self.console()[-4000:])
            if predicate(guest):
                print("PASS " + description, flush=True)
                return
            time.sleep(.25)
        raise AssertionError((description, self.call(self.vm), self.console()[-4000:]))

    def capture(self, kind):
        self.call(self.vm + "/pause", {}, expected=202)
        self.wait(lambda guest: guest["state"] == "paused", "quiesce source vCPUs")
        job = self.call(self.vm + "/snapshots", {"type": kind}, expected=202)
        path = self.vm + "/snapshots/" + job["id"]
        deadline = time.monotonic() + 120
        while time.monotonic() < deadline:
            job = self.call(path)
            if job["state"] != "saving":
                break
            time.sleep(.25)
        assert job["state"] == "complete", job
        self.call(self.vm + "/resume", {}, expected=202)
        self.wait(lambda guest: guest["state"] == "running", kind + " capture and resume")
        return job

    def stop(self):
        if self.call(self.vm)["state"] != "stopped":
            self.call(self.vm + "/stop", {}, expected=202)
            self.wait(lambda guest: guest["state"] == "stopped", "source VM stopped")
        self.call(self.vm, method="DELETE", expected=204)


def replicate(source, target, snapshot):
    chain = source.call(ARTIFACTS + "snapshot-state", {"snapshot_id": snapshot})
    transferred = set()
    for part in chain["parts"]:
        for artifact in part["files"].values():
            digest, size = artifact["sha256"], artifact["size"]
            if digest in transferred:
                continue
            prefix = ARTIFACTS + digest
            offset = 0
            for start, end in source.call(prefix + "/ranges"):
                if start > offset:
                    target.call(prefix + "/skip", {"offset": offset, "size": start})
                for position in range(start, end, CHUNK):
                    path = prefix + "/chunks/" + str(position)
                    chunk = source.call(path, raw=True)
                    assert len(chunk) == min(CHUNK, size - position)
                    target.call(path, chunk, raw=True)
                offset = end
            if offset < size:
                target.call(prefix + "/skip", {"offset": offset, "size": size})
            result = target.call(prefix + "/finalize", {"size": size})
            assert result["sha256"] == digest and result["size"] == size, result
            transferred.add(digest)
    print("PASS sparse state transfer with SHA-256 validation", flush=True)
    return chain


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", required=True)
    parser.add_argument("--target", required=True)
    parser.add_argument("--source-token", required=True)
    parser.add_argument("--target-token", required=True)
    parser.add_argument("--source-container", required=True, help="disposable source Docker node to stop")
    parser.add_argument("--kernel", required=True)
    parser.add_argument("--initrd", required=True)
    parser.add_argument("--disk", required=True, help="same path in separate source and target volumes")
    args = parser.parse_args()
    vm_id = "vm-" + uuid.uuid4().hex
    source = Node(args.source, args.source_token, vm_id)
    target = Node(args.target, args.target_token, vm_id)
    assert source.headers["x-remu-node-instance"] != target.headers["x-remu-node-instance"]
    request = {"name": vm_id, "boot": {"architecture": "aarch64", "kernel": args.kernel,
        "initrd": args.initrd, "disk": args.disk, "disk_controller": "virtio-blk", "cpus": 4,
        "append": "rdinit=/init panic=-1", "memory_mib": 256, "no_network": True}}
    source.call("/v1/vms", request, expected=202)
    source.wait(lambda guest: guest["can_snapshot"] and b"REMU_ARM64_DISK_READY" in source.console(), "source guest boot")
    source.send("snap-before")
    source.wait(lambda _: b"REMU_SNAPSHOT_SET snap-before" in source.console(), "initial guest state")
    full = source.capture("full")
    source.send("snap-after")
    source.wait(lambda _: b"REMU_SNAPSHOT_SET snap-after" in source.console(), "changed guest state")
    delta = source.capture("incremental")
    assert delta["parent"] == full["id"], delta
    source.stop()

    assert not target.call("/v1/node/snapshots"), "target must begin without snapshots"
    chain = replicate(source, target, delta["id"])
    assert [part["id"] for part in chain["parts"]] == [full["id"], delta["id"]]
    target.call(ARTIFACTS + "snapshot-state/import", {"parts": list(reversed(chain["parts"]))}, expected=409)
    assert not target.call("/v1/node/snapshots"), "invalid chain was published"
    for _ in range(2):
        assert target.call(ARTIFACTS + "snapshot-state/import", chain)["id"] == delta["id"]
    assert {item["id"] for item in target.call("/v1/node/snapshots")} == {full["id"], delta["id"]}
    print("PASS ordered chain validation and idempotent import", flush=True)

    subprocess.run(["docker", "stop", args.source_container], check=True)
    assert subprocess.check_output(["docker", "inspect", "--format", "{{.State.Running}}", args.source_container]).strip() == b"false"
    try:
        source.call("/v1/node/resources")
        raise AssertionError("source node still responding")
    except URLError:
        print("PASS source node isolated before recovery", flush=True)

    target.call("/v1/vms", dict(request, snapshot_id=delta["id"]), expected=202)
    target.wait(lambda guest: guest["state"] == "running" and guest["snapshot_base"] == delta["id"], "recover same VM on target")
    target.send("snap-check")
    target.wait(lambda _: b"REMU_SNAPSHOT_MEMORY snap-after" in target.console() and
                b"REMU_SNAPSHOT_DISK snap-after" in target.console(), "target guest RAM and disk restored")
    assert b"REMU_ARM64_GUEST_READY" not in target.console(), "target performed a cold boot"
    target.send("cpucheck")
    target.wait(lambda _: all(f"REMU_ARM64_CPU_WORK {cpu}".encode() in target.console() for cpu in range(4)), "all recovered vCPUs execute")
    target.send("poweroff")
    target.wait(lambda guest: guest["state"] == "stopped", "recovered guest poweroff")
    target.stop()


if __name__ == "__main__":
    main()
