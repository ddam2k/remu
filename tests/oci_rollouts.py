#!/usr/bin/env python3
"""Verify OCI service revisions on a disposable KVM node and network namespace."""
import argparse
import json
import shlex
from pathlib import Path
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request
import uuid

from alpine import Rig, copy, expect, port, wait


def run(args, directory):
    rig = Rig(args, directory)
    volumes = rig.state / "volumes"
    volumes.mkdir(parents=True)
    copy(args.container_base, volumes / "container-base.raw")
    subprocess.run(["ip", "link", "add", "underlay0", "type", "dummy"], check=True)
    subprocess.run(["ip", "addr", "add", "10.230.0.1/24", "dev", "underlay0"], check=True)
    subprocess.run(["ip", "link", "set", "underlay0", "up"], check=True)
    args.underlay_ip = "10.230.0.1"

    def call(method, path, body=None, status=200, key=None):
        headers = {"Authorization": "Bearer " + rig.token.read_text().strip(),
                   "Content-Type": "application/json"}
        if key:
            headers["Idempotency-Key"] = key
        request = urllib.request.Request(rig.address + "/v1/" + path, method=method,
            headers=headers, data=None if body is None else json.dumps(body).encode())
        try:
            response = urllib.request.urlopen(request, timeout=60)
        except urllib.error.HTTPError as error:
            response = error
        with response:
            data = response.read()
            expect(response.status == status, f"{method} {path}: {response.status} {data!r}")
            return json.loads(data or b"null")

    def prepare(name):
        job = call("POST", "container-jobs", {"kind": "raw", "node": "alpine", "name": name,
            "image": {"image": args.image, "size_bytes": 2 << 30, "env": {"VERSION": name}}}, 202)
        def check():
            current = call("GET", "container-jobs/" + job["id"])
            expect(current["state"] != "failed", current)
            return current.get("image_version_id") if current["state"] == "complete" else None
        return wait(check, "image preparation timed out", 180)

    group = "service-groups/web"
    def status():
        return call("GET", group)

    def rollout(path, body):
        key = uuid.uuid4().hex
        body["expected_generation"] = status()["policy_generation"]
        result = call("POST", group + path, body, 202, key)
        expect(call("POST", group + path, body, 202, key) == result, "duplicate rollout")
        return result["rollout_id"]

    def complete(rollout_id):
        def check():
            operation = call("GET", group + "/rollouts/" + rollout_id)
            expect(operation["phase"] != "paused", operation)
            return operation if operation["phase"] == "complete" else None
        return wait(check, "rollout timed out", 210)

    stop_traffic = threading.Event()
    traffic = []
    listener = port()

    def measure():
        url = f"http://127.0.0.1:{listener}/health"
        while not stop_traffic.wait(0.1):
            try:
                request = urllib.request.Request(url, headers={"Host": "web.example.test"})
                with urllib.request.urlopen(request, timeout=5) as response:
                    traffic.append(response.read().decode())
            except OSError as error:
                traffic.append(str(error))

    try:
        rig.start_server()
        wait(lambda: call("GET", "nodes")[0]["network_ready"], "network not ready", 45)
        first = prepare("one")
        second = None if args.health_only else prepare("two")
        server = """#!/bin/sh
if [ -f /tmp/hang ]; then sleep 5; exit 0; fi
while IFS= read -r line; do
    [ "$line" = "$(printf '\r')" ] && break
done
printf 'HTTP/1.0 200 OK\r\nContent-Length: 3\r\n\r\n%s' "$VERSION"
"""
        command = "printf %s " + shlex.quote(server) + " >/tmp/http; chmod +x /tmp/http; exec busybox nc -lk -p 8080 -e /tmp/http"
        startup = {"enabled": True, "container": True, "entrypoint": ["/bin/sh", "-ec"],
                   "command": [command]}
        config = {"name": "web", "lan": "default", "guest_port": 8080, "cpus": 1,
                  "memory_mib": 512, "image_version_id": first, "autostart": startup,
                  "autoscale": {"min": 2, "max": 2},
                  "readiness": {"type": "http_get", "port": 8080, "path": "/health"}}
        call("POST", "service-groups", config, 201)
        try:
            wait(lambda: sum(m["ready"] for m in status()["members"]) == 2, "initial group not ready", 90)
        except AssertionError:
            print(status(), flush=True)
            for member in status()["members"]:
                for serial in (0, 1):
                    try:
                        print(rig.call(f"/{member['vm_id']}/console?port={serial}", raw=True)[0][-500:], flush=True)
                    except OSError:
                        pass
            raise
        call("DELETE", "container-images/" + first, status=409)
        call("POST", "ingresses", {"name": "web", "domain": "web.example.test",
              "external_port": listener, "backend_protocol": "http",
              "target": {"type": "service_group", "name": "web"}}, 201)
        wait(lambda: call("GET", "ingresses/web")["ready_backends"] == 2, "ingress not ready")
        thread = threading.Thread(target=measure, daemon=True)
        thread.start()
        print("PASS initial image service and reference protection", flush=True)
        if args.health_only:
            vm = status()["members"][0]["vm_id"]
            rig.send(vm, "touch /tmp/hang; echo TEST-$(printf paused)")
            rig.text(vm, "TEST-paused", 10)
            wait(lambda: any(m["vm_id"] == vm and not m["ready"] for m in status()["members"]),
                 "failed HTTP check did not remove the VM", 25)
            rig.send(vm, "rm /tmp/hang")
            wait(lambda: any(m["vm_id"] == vm and m["ready"] for m in status()["members"]),
                 "transient failure did not recover", 25)
            start = time.monotonic()
            rig.send(vm, "touch /tmp/hang")
            wait(lambda: len(status()["members"]) == 2 and
                 all(m["ready"] and m["vm_id"] != vm for m in status()["members"]),
                 "unresponsive replica was not replaced", 100)
            elapsed = time.monotonic() - start
            expect(elapsed >= 30, "premature replacement")
            stop_traffic.set()
            thread.join(6)
            failures = sum(item != "one" for item in traffic)
            print(f"PASS health recovery in {elapsed:.1f}s, {failures}/{len(traffic)} failed requests", flush=True)
            return
        rollout_id = rollout("/rollouts", {"image_version_id": second})
        call("PUT", group + "/scale", {"replicas": 1}, 409)
        complete(rollout_id)
        current = status()
        expect(current["active_revision"] == 2 and current["previous_revision"] == 1, current)
        expect(all(m["revision"] == 2 and m["ready"] for m in current["members"]), current)
        print("PASS rollout and duplicate request handling", flush=True)
        complete(rollout("/rollback", {"revision": 1}))
        current = status()
        expect(current["active_revision"] == 1 and all(m["revision"] == 1 for m in current["members"]), current)
        print("PASS rollback", flush=True)
        # The first replacement uses a spare LAN address. The second reuses
        # the released address of the first member.
        released = current["members"][0]["address"]
        failing = {**startup, "command": [f'if ip addr | grep -Fq "{released}/"; then exit 1; fi; ' + command]}
        failed_id = rollout("/rollouts", {"image_version_id": second, "autostart": failing})
        wait(lambda: call("GET", group + "/rollouts/" + failed_id)["phase"] == "paused",
             "failed replacement did not pause the rollout", 150)
        current = status()
        expect(current["active_revision"] == 1, current)
        expect({m["revision"] for m in current["members"] if m["ready"]} == {1, 3}, current)
        complete(rollout("/rollback", {"revision": 1, "rollout_id": failed_id}))
        current = status()
        expect(len(current["members"]) == 2 and all(m["revision"] == 1 and m["ready"] for m in current["members"]), current)
        stop_traffic.set()
        thread.join(6)
        expect(set(traffic) == {"one", "two"}, f"unexpected ingress responses: {set(traffic)}")
        print(f"PASS partial rollback with {len(traffic)} successful ingress requests", flush=True)
        call("DELETE", "ingresses/web", status=204)
        call("DELETE", group, status=202)
        wait(lambda: not call("GET", "service-groups"), "group cleanup timed out", 60)
        for version in (first, second):
            call("DELETE", "container-images/" + version, status=204)
    finally:
        stop_traffic.set()
        rig.stop_server()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, required=True)
    parser.add_argument("--container-base", type=Path, required=True)
    parser.add_argument("--image", default="alpine:3.21")
    parser.add_argument("--health-only", action="store_true")
    with tempfile.TemporaryDirectory(prefix="remu-rollouts-") as directory:
        run(parser.parse_args(), directory)
