#!/usr/bin/env python3
"""Exercise group permissions and storage quotas against a PostgreSQL cluster."""

import argparse
import json
import os
import pathlib
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
import uuid


def address():
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return f"127.0.0.1:{listener.getsockname()[1]}"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--remud", default="target/debug/remud")
    parser.add_argument("--controller-only", action="store_true")
    parser.add_argument("--kernel", type=pathlib.Path, help="Linux bzImage for VM snapshot checks")
    args = parser.parse_args()
    if not os.environ.get("REMU_DATABASE_URL"):
        parser.error("set REMU_DATABASE_URL")

    listen, node_listen = address(), address()
    with tempfile.TemporaryDirectory(prefix="remu-group-test-") as work:
        root = pathlib.Path(work)
        token = root / "api.token"
        secret = uuid.uuid4().hex
        token.write_text(secret + "\n")
        token.chmod(0o600)
        command = [args.remud, "--listen", listen, "--snapshots", work,
                   "--role", "controller" if args.controller_only else "combined",
                   "--node-listen", node_listen, "--node-name", "group-node",
                   "--cluster", "group-test-" + uuid.uuid4().hex[:12],
                   "--token-file", str(token), "--ingress-bind", "127.0.0.1"]
        daemon = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)

        def call(method, path, body=None, actor=None, group=None, view=None, visibility=None, status=200):
            headers = {"Authorization": "Bearer " + secret}
            if actor:
                headers.update({"X-Remu-Actor": actor, "X-Remu-Role": "admin" if actor == "admin" else "user"})
            if group:
                headers["X-Remu-Group"] = group
            if view:
                headers["X-Remu-View-Group"] = view
            if visibility:
                headers["X-Remu-Visibility"] = visibility
            if body is not None:
                headers["Content-Type"] = "application/json"
            req = urllib.request.Request(f"http://{listen}/v1/{path}", method=method, headers=headers,
                                         data=None if body is None else json.dumps(body).encode())
            try:
                response = urllib.request.urlopen(req, timeout=20)
            except urllib.error.HTTPError as error:
                response = error
            with response:
                raw = response.read()
                assert response.code in (status if isinstance(status, tuple) else (status,)), (method, path, status, response.code, raw)
                return json.loads(raw) if raw else None

        try:
            for _ in range(80):
                try:
                    call("GET", "groups")
                    break
                except urllib.error.URLError:
                    if daemon.poll() is not None:
                        raise RuntimeError("daemon exited")
                    time.sleep(0.25)
            else:
                raise RuntimeError("daemon unavailable")

            limits = {"cpus": 2, "memory_mib": None, "disk_bytes": 1 << 30, "vms": 1}
            a = call("POST", "groups", {"name": "A", "limits": limits}, actor="admin", status=201)["id"]
            b = call("POST", "groups", {"name": "B", "limits": limits}, actor="admin", status=201)["id"]
            for group, user, role in [(a, "alice", "group_admin"), (a, "owner", "member"),
                                      (b, "alice", "member"), (b, "bob", "group_admin")]:
                call("PUT", f"groups/{group}/members/{user}", {"role": role}, actor="admin", status=204)
            assert len(call("GET", "groups", actor="alice")["groups"]) == 2
            call("PUT", f"groups/{a}/members/owner", {"role": "group_admin"}, actor="alice", status=403)
            call("PUT", f"groups/{b}/members/owner", {"role": "member"}, actor="alice", status=403)
            call("POST", "networks", {"name": "lan", "cidr": "10.55.0.0/24"}, actor="owner", status=400)
            one = call("POST", "networks", {"name": "lan", "cidr": "10.55.0.0/24"},
                       actor="owner", group=a, visibility="group", status=201)
            two = call("POST", "networks", {"name": "lan", "cidr": "10.56.0.0/24"},
                       actor="bob", group=b, visibility="group", status=201)
            assert one["name"] != two["name"] and one["display_name"] == two["display_name"] == "lan"
            key = one["name"]
            assert len(call("GET", "networks", actor="bob")) == 1
            call("GET", f"networks/{key}", actor="bob", status=404)
            call("PUT", f"resources/network/{key}/shares/{b}", {"permission": "view"}, actor="alice", status=204)
            read = call("GET", f"networks/{key}", actor="bob")
            assert read["permissions"]["view"] and not read["permissions"]["use_resource"] and "cidr" not in read
            call("DELETE", f"networks/{key}", actor="bob", status=403)
            call("PUT", f"resources/network/{key}/shares/{b}", {"permission": "use"}, actor="owner", status=204)
            use = call("GET", f"networks/{key}", actor="bob")
            assert use["permissions"]["use_resource"] and use["cidr"] == "10.55.0.0/24"
            assert len(call("GET", "networks", actor="bob", view=b)) == 2
            call("PATCH", f"resources/network/{key}/visibility", {"visibility": "public", "description": "retained"},
                 actor="owner", status=204)
            call("DELETE", f"groups/{a}/members/owner", actor="alice", status=204)
            assert any(row["description"] == "retained" for row in call("GET", "catalog/resources", actor="bob"))
            call("DELETE", f"networks/{key}", actor="alice", status=204)
            print("PASS group roles, naming, sharing, public retention and LAN deletion")

            if not args.controller_only:
                for _ in range(60):
                    nodes = call("GET", "nodes", actor="alice")
                    if any(node["name"] == "group-node" and node["state"] == "ready" for node in nodes):
                        break
                    time.sleep(0.5)
                else:
                    raise RuntimeError("combined test node not ready")
                call("PUT", f"groups/{a}/nodes", {"mode": "selected", "node_ids": ["group-node"]}, actor="admin")
                raw = call("POST", "storage/raw/group-node", {"name": "data", "size_gib": 1}, actor="alice", group=a, status=201)
                call("POST", "storage/raw/group-node", {"name": "other", "size_gib": 1}, actor="alice", group=a, status=409)
                quota = call("GET", f"groups/{a}/quota", actor="alice")
                assert quota["disk_bytes"]["allocated"] == 1 << 30 and quota["memory_mib"]["limit"] is None
                call("DELETE", "storage/raw/group-node/" + raw["name"], actor="alice", status=204)
                assert call("GET", f"groups/{a}/quota", actor="alice")["disk_bytes"]["allocated"] == 0
                print("PASS RAW quota, unlimited memory, and deletion reconciliation")

                call("PUT", f"groups/{a}/quota", {**limits, "disk_bytes": 4 << 30}, actor="admin")
                request = {"name": "vm", "boot": {"disk": str(root / "guest.raw"), "create_disk_gib": 1,
                           "firmware": "uefi", "memory_mib": 256, "cpus": 1, "no_network": True}}
                if args.kernel:
                    kernel = call("POST", "resources/artifacts", {"name": "test-kernel", "node": "group-node",
                                  "path": str(args.kernel.resolve()), "size_bytes": args.kernel.stat().st_size,
                                  "group_id": a, "owner_id": "alice"}, actor="admin", status=201)
                    request["boot"].update({"kernel": kernel["path"], "disk_controller": "virtio-blk", "append": "panic=0 console=ttyS0"})
                vm = call("POST", "vms", request, actor="alice", group=a, status=202)
                vm_id = vm["id"]
                call("POST", "vms", {**request, "name": "over-quota"}, actor="alice", group=a, status=409)
                for _ in range(120):
                    state = call("GET", "vms/" + vm_id, actor="alice")["state"]
                    if state == "running":
                        break
                    if state == "failed":
                        raise RuntimeError("test VM failed to start")
                    time.sleep(0.5)
                else:
                    raise RuntimeError("test VM did not start")
                if args.kernel:
                    snapshot = call("POST", f"vms/{vm_id}/snapshots", {"type": "full"}, actor="alice", status=202)
                    snap_id = snapshot["id"]
                    for _ in range(120):
                        saved = call("GET", "snapshots/" + snap_id, actor="alice")
                        if saved["state"] == "complete":
                            break
                        if saved["state"] == "failed":
                            raise RuntimeError("test snapshot failed")
                        time.sleep(0.5)
                    else:
                        raise RuntimeError("test snapshot did not finish")
                call("POST", f"vms/{vm_id}/stop", actor="alice", status=(200, 202))
                for _ in range(60):
                    if call("GET", "vms/" + vm_id, actor="alice")["state"] in ("stopped", "failed"):
                        break
                    time.sleep(0.5)
                else:
                    raise RuntimeError("test VM did not stop")
                call("DELETE", "vms/" + vm_id + "?delete_root_volume=true&delete_snapshots=false", actor="alice", status=204)
                quota = call("GET", f"groups/{a}/quota", actor="alice")
                assert quota["vms"]["allocated"] == 0
                if args.kernel:
                    assert call("GET", "snapshots/" + snap_id, actor="alice")["id"] == snap_id
                    assert quota["disk_bytes"]["allocated"] > args.kernel.stat().st_size
                    call("DELETE", "snapshots/" + snap_id, actor="alice", status=204)
                    vm = call("POST", "vms", {**request, "name": "cascade", "boot": {**request["boot"], "disk": str(root / "cascade.raw")}}, actor="alice", group=a, status=202)
                    vm_id = vm["id"]
                    for _ in range(120):
                        if call("GET", "vms/" + vm_id, actor="alice")["state"] == "running":
                            break
                        time.sleep(0.5)
                    else:
                        raise RuntimeError("cascade test VM did not start")
                    snapshot = call("POST", f"vms/{vm_id}/snapshots", {"type": "full"}, actor="alice", status=202)
                    snap_id = snapshot["id"]
                    for _ in range(120):
                        if call("GET", "snapshots/" + snap_id, actor="alice")["state"] == "complete":
                            break
                        time.sleep(0.5)
                    else:
                        raise RuntimeError("cascade test snapshot did not finish")
                    call("POST", f"vms/{vm_id}/stop", actor="alice", status=(200, 202))
                    for _ in range(60):
                        if call("GET", "vms/" + vm_id, actor="alice")["state"] in ("stopped", "failed"):
                            break
                        time.sleep(0.5)
                    else:
                        raise RuntimeError("cascade test VM did not stop")
                    call("DELETE", "vms/" + vm_id + "?delete_root_volume=true&delete_snapshots=true", actor="alice", status=204)
                    call("GET", "snapshots/" + snap_id, actor="alice", status=404)
                    call("DELETE", "resources/artifacts/" + kernel["id"], actor="alice", status=204)
                    print("PASS snapshot retention, cascade deletion and artifact quota")
                assert call("GET", f"groups/{a}/quota", actor="alice")["disk_bytes"]["allocated"] == 0
                print("PASS VM quota and inline RAW cleanup")
        finally:
            daemon.terminate()
            try:
                output, _ = daemon.communicate(timeout=8)
            except subprocess.TimeoutExpired:
                daemon.kill()
                output, _ = daemon.communicate()
            if output:
                print(output)


if __name__ == "__main__":
    main()
