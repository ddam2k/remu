#!/usr/bin/env python3
"""Exercise durable container creation and cleanup on a disposable KVM cluster."""
import argparse
import json
import re
import tempfile
import shlex
import time
import urllib.error
import urllib.request
import uuid
from pathlib import Path
from unittest.mock import patch

from alpine import Rig, copy, expect, port, wait


def test_cephfs(rig, call, job_done, image):
    admin = {"X-Remu-Actor": "admin", "X-Remu-Role": "admin"}
    group = call("POST", "groups", {"name": "ceph-container-test", "limits": {
        "cpus": 4, "memory_mib": 4096, "disk_bytes": 32 << 30, "vms": 2}}, admin, 201)["id"]
    call("PUT", f"groups/{group}/members/owner", {"role": "member"}, admin, 204)
    headers = {"X-Remu-Actor": "owner", "X-Remu-Role": "user",
               "X-Remu-Group": group, "X-Remu-View-Group": group}
    marker_path = "/mnt/job-data/remu-test-marker"
    mount_path = "/mnt/job-data"
    volume = {"type": "new", "quota_bytes": 1 << 30, "mount_path": mount_path}
    check_mount = f'grep -q " {mount_path} virtiofs " /proc/mounts'
    write = f'printf "remu-ceph-job\n" >{marker_path}; sync; test "$(cat {marker_path})" = remu-ceph-job'
    read = f'test "$(cat {marker_path})" = remu-ceph-job'
    remove_marker = f'rm {marker_path}; sync; test ! -e {marker_path}'

    def create(name, volume_settings, commands):
        body = {"kind": "vm", "node": "alpine", "name": name, "image": image,
                "cpus": 1, "memory_mib": 512, "volume": volume_settings,
                "autostart": {"enabled": True, "container": True,
                              "entrypoint": ["/bin/sh", "-ec"],
                              "command": [f'{check_mount}; {commands}; echo REMU_CEPH_VOLUME_OK; sleep 180']}}
        job = call("POST", "container-jobs", body, headers, 202)
        complete = job_done(job["id"], headers=headers)
        vm = complete["vm_id"]
        settings = call("GET", f"vms/{vm}/settings", headers=headers)["settings"]["share"]
        expect(settings["shared_mount_path"] == mount_path, "wrong mount path")
        share = settings["shared_folder"].split("/", 1)[1]
        print(f"Testing VM {vm}, CephFS share {share}", flush=True)
        try:
            wait(lambda: "REMU_CEPH_VOLUME_OK" in rig.call(f"/{vm}/console?port=1", raw=True)[0],
                 "CephFS mount or guest read/write failed", 120)
        except AssertionError:
            print(rig.call(f"/{vm}/console?port=1", raw=True)[0][-6000:], flush=True)
            raise
        return complete, vm, share

    def delete(job, vm):
        call("POST", f"vms/{vm}/stop", {}, headers, 202)
        rig.state_is(vm, "stopped")
        call("DELETE", f"vms/{vm}", headers=headers, status=202)
        result = job_done(job["id"], "deleted", headers)
        call("GET", f"vms/{vm}", headers=headers, status=404)
        call("GET", f"storage/raw/alpine/{job['raw_name']}", headers=headers, status=404)
        return result

    job, vm, share = create("ceph-auto-empty", volume, f"{write}; {remove_marker}")
    info = call("GET", f"storage/cephfs/{share}", headers=headers)
    expect(info["quota_bytes"] == 1 << 30, "CephFS quota differs")
    deleted = delete(job, vm)
    expect(not deleted["retained"], f"unused auto-created volume retained: {deleted}")
    call("GET", f"storage/cephfs/{share}", headers=headers, status=404)
    print("PASS live CephFS automatic volume mount, read/write, quota and empty-volume deletion", flush=True)

    job, vm, share = create("ceph-auto-data", volume, write)
    deleted = delete(job, vm)
    expect(any(share in item for item in deleted["retained"]), "nonempty volume was not reported as retained")
    info = call("GET", f"storage/cephfs/{share}", headers=headers)
    print("PASS auto-created nonempty CephFS volume retained", flush=True)

    existing = {"type": "existing", "export": info["export"], "mount_path": mount_path}
    job, vm, attached = create("ceph-existing", existing, f"{read}; {remove_marker}")
    expect(attached == share, "incorrect existing volume")
    delete(job, vm)
    call("GET", f"storage/cephfs/{share}", headers=headers)
    print("PASS existing volume attached, data persisted, and empty existing volume preserved after VM deletion", flush=True)
    # This folder was created by this test. Remove it explicitly only after the
    # preservation assertion and after the guest has removed its own marker.
    call("DELETE", f"storage/cephfs/{share}", headers=headers, status=204)
    call("GET", f"storage/cephfs/{share}", headers=headers, status=404)
    print("PASS explicit cleanup of test-owned CephFS volume", flush=True)


def test(args, directory):
    rig = Rig(args, directory)
    node_port = port()

    def start_server():
        with patch("alpine.port", return_value=node_port):
            rig.start_server()
    volumes = rig.state / "volumes"
    volumes.mkdir(parents=True)
    copy(args.container_base, volumes / "container-base.raw")

    def call(method, path, body=None, headers=None, status=200):
        request = urllib.request.Request(rig.address + "/v1/" + path, method=method,
            headers={"Authorization": "Bearer " + rig.token.read_text().strip(),
                     "Content-Type": "application/json", **(headers or {})},
            data=None if body is None else json.dumps(body).encode())
        try:
            response = urllib.request.urlopen(request, timeout=60)
        except urllib.error.HTTPError as error:
            response = error
        with response:
            raw = response.read()
            expect(response.status == status, f"{method} {path}: {response.status} {raw!r}")
            return json.loads(raw or b"null")

    def job_done(job_id, state="complete", headers=None):
        def check():
            job = call("GET", "container-jobs/" + job_id, headers=headers)
            if job["state"] in ("failed", "delete_failed") and job["state"] != state:
                raise AssertionError(job)
            return job if job["state"] == state else None
        return wait(check, f"job {job_id} did not reach {state}", 180)

    try:
        start_server()
        image = {"image": args.image, "size_bytes": 4 << 30}
        config = call("POST", "container-jobs/image/alpine", {"image": args.image})
        expect(config["autostart"]["container"], "missing OCI startup")
        print("PASS image metadata", flush=True)
        if args.ceph:
            test_cephfs(rig, call, job_done, image)
            return
        key = uuid.uuid4().hex
        body = {"kind": "raw", "node": "alpine", "name": "background-raw", "image": image}
        start = time.monotonic()
        raw = call("POST", "container-jobs", body, {"Idempotency-Key": key}, 202)
        expect(time.monotonic() - start < 3, "RAW submission blocked")
        repeated = call("POST", "container-jobs", body, {"Idempotency-Key": key}, 202)
        expect(repeated["id"] == raw["id"], "idempotency failed")
        rig.stop_server()
        start_server()
        job_done(raw["id"])
        call("GET", "storage/raw/alpine/background-raw")
        call("DELETE", "storage/raw/alpine/background-raw", status=204)
        print("PASS background RAW import, idempotency and controller restart", flush=True)

        lan = ""
        if args.underlay_ip:
            wait(lambda: any(n["network_ready"] for n in rig.call(resource="/v1/nodes")), "network not ready", 30)
            lan = "default"
        http_script = """#!/bin/sh
while IFS= read -r line; do
    [ "$line" = "$(printf '\r')" ] && break
done
printf 'HTTP/1.0 200 OK\r\nContent-Length: 11\r\n\r\nremu-job-ok'
"""
        workload = 'echo "REMU_JOB_ENV=$JOB_TEST"; printf %s ' + shlex.quote(http_script) + ' >/tmp/job-http; chmod +x /tmp/job-http; exec busybox nc -lk -p 80 -e /tmp/job-http'
        for group_mode in (False, True):
            headers = {}
            if group_mode:
                admin = {"X-Remu-Actor": "admin", "X-Remu-Role": "admin"}
                group = call("POST", "groups", {"name": "container-test", "limits": {
                    "cpus": 4, "memory_mib": 4096, "disk_bytes": 16 << 30, "vms": 2}}, admin, 201)["id"]
                call("PUT", f"groups/{group}/members/owner", {"role": "member"}, admin, 204)
                headers = {"X-Remu-Actor": "owner", "X-Remu-Role": "user",
                           "X-Remu-Group": group, "X-Remu-View-Group": group}
            body = {"kind": "vm", "node": "alpine", "name": "container-job",
                    "image": image, "cpus": 1, "memory_mib": 512,
                    "lan": lan if not group_mode else "", "env": {**config["env"], "JOB_TEST": "yes"},
                    "autostart": {"enabled": True, "container": True,
                        "entrypoint": ["/bin/sh", "-c"], "command": [workload]},
                    "ports": [{"protocol": "tcp", "external_port": 28080, "guest_port": 80}] if lan and not group_mode else []}
            job = call("POST", "container-jobs", body, headers, 202)
            complete = job_done(job["id"], headers=headers)
            vm = complete["vm_id"]
            guest = call("GET", f"vms/{vm}", headers=headers)
            expect(guest["vm_type"] == "container" and guest["state"] == "running", "invalid VM type/state")
            wait(lambda: re.search("REMU_JOB_ENV=yes", rig.call(f"/{vm}/console?port=1", raw=True)[0]),
                 "autostart did not receive environment", 90)
            if body["ports"]:
                forwards = call("GET", "network-forwards")
                expect(any(f["external_port"] == 28080 and f["target"]["ip"] == guest["lan"]["address"] for f in forwards), "forward missing")
                def forwarded():
                    try:
                        with urllib.request.urlopen(f"http://{args.underlay_ip}:28080", timeout=1) as response:
                            return b"remu-job-ok" in response.read()
                    except OSError:
                        return False
                wait(forwarded, "port forward did not serve the guest HTTP response", 45)
                print("PASS TCP forwarding to the container workload", flush=True)
            print(f"PASS container VM creation, boot, environment and autostart (group={group_mode})", flush=True)
            call("POST", f"vms/{vm}/stop", {}, headers, 202)
            rig.state_is(vm, "stopped")
            call("DELETE", f"vms/{vm}", headers=headers, status=202)
            deleted = job_done(job["id"], "deleted", headers)
            expect(not deleted["retained"], f"unexpected retained resources: {deleted}")
            call("GET", f"vms/{vm}", headers=headers, status=404)
            call("GET", f"storage/raw/alpine/{complete['raw_name']}", headers=headers, status=404)
            if body["ports"]:
                expect(not any(f["external_port"] == 28080 for f in call("GET", "network-forwards")), "forward not deleted")
            print(f"PASS automatic cleanup (group={group_mode})", flush=True)
    finally:
        rig.stop_server()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, required=True)
    parser.add_argument("--container-base", type=Path, required=True)
    parser.add_argument("--image", required=True)
    parser.add_argument("--underlay-ip")
    parser.add_argument("--ceph", action="store_true", help="test disposable CephFS volumes using the node's configured Ceph cluster")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="remu-container-jobs-") as directory:
        test(args, directory)
