#!/usr/bin/env python3
"""Exercise group permissions and storage quotas against a PostgreSQL cluster."""

import argparse
import http.client
import json
import os
import pathlib
import shutil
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
    roles = parser.add_mutually_exclusive_group()
    roles.add_argument("--controller-only", action="store_true")
    roles.add_argument("--disable-vm", action="store_true", help="exercise combined storage without KVM")
    parser.add_argument("--kernel", type=pathlib.Path, help="Linux bzImage for VM snapshot checks")
    parser.add_argument("--iso-root", type=pathlib.Path, help="shared disposable CephFS ISO mount")
    parser.add_argument("--psql", help="psql executable for simulating an interrupted durable response")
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
        cluster = "group-test-" + uuid.uuid4().hex[:12]
        command = [args.remud, "--listen", listen, "--snapshots", work,
                   "--role", "controller" if args.controller_only else "combined",
                   "--node-listen", node_listen, "--node-name", "group-node",
                   "--cluster", cluster,
                   "--token-file", str(token), "--ingress-bind", "127.0.0.1"] + (["--iso-root", str(args.iso_root)] if args.iso_root else [])
        if args.disable_vm:
            command.append("--disable-vm")
        daemon = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)

        def call(method, path, body=None, actor=None, group=None, view=None, visibility=None, status=200, key=None):
            headers = {"Authorization": "Bearer " + secret}
            if actor:
                headers.update({"X-Remu-Actor": actor, "X-Remu-Role": "admin" if actor == "admin" else "user"})
            if group:
                headers["X-Remu-Group"] = group
            if view:
                headers["X-Remu-View-Group"] = view
            if visibility:
                headers["X-Remu-Visibility"] = visibility
            if key:
                headers["Idempotency-Key"] = key
            if body is not None:
                headers["Content-Type"] = "application/octet-stream" if isinstance(body, bytes) else "application/json"
            req = urllib.request.Request(f"http://{listen}/v1/{path}", method=method, headers=headers,
                                         data=body if isinstance(body, bytes) else None if body is None else json.dumps(body).encode())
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
                                      (a, "new-owner", "member"), (b, "alice", "member"), (b, "bob", "group_admin")]:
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
            moved = call("POST", "networks", {"name":"move-lan","cidr":"10.57.0.0/24"},
                         actor="alice", group=a, visibility="group", status=201)["name"]
            call("PUT", f"resources/network/{moved}/shares/{a}", {"permission":"use"}, actor="alice", status=204)
            call("PUT", f"resources/network/{moved}/shares/{b}", {"permission":"view"}, actor="alice", status=204)
            original_shares = call("GET", f"resources/network/{moved}/shares", actor="admin")
            call("POST", "resources/transfer", {"resource_ids":[{"kind":"network","id":moved}],
                 "target_group_id":b,"target_owner_id":"bob"}, actor="admin", status=204)
            assert call("GET", f"resources/network/{moved}/shares", actor="admin") == original_shares
            duplicate = call("POST", "networks", {"name":"move-lan","cidr":"10.58.0.0/24"},
                             actor="alice",group=a,status=201)
            assert duplicate["name"] != moved
            call("DELETE", f"networks/{duplicate['name']}", actor="alice", status=204)
            call("DELETE", f"networks/{moved}", actor="bob", status=204)
            print("PASS ownership transfer preserves explicit shares and releases display names")
            orphan_group = call("POST", "groups", {"name":"delete-blockers","limits":limits}, actor="admin", status=201)["id"]
            call("PUT", f"groups/{orphan_group}/members/bob", {"role":"member"}, actor="admin", status=204)
            call("DELETE", f"groups/{orphan_group}", actor="admin", status=409)
            assert call("GET", f"groups/{orphan_group}/deletion-blockers",actor="admin")["members"]==["bob"]
            call("DELETE", f"groups/{orphan_group}/members/bob", actor="admin", status=204)
            call("PUT", f"resources/network/{two['name']}/shares/{orphan_group}", {"permission":"view"}, actor="bob", status=204)
            call("DELETE", f"groups/{orphan_group}", actor="admin", status=409)
            assert call("GET", f"groups/{orphan_group}/deletion-blockers",actor="admin")["incoming_shares"][0]["id"]==two["name"]
            call("DELETE", f"resources/network/{two['name']}/shares/{orphan_group}", actor="bob", status=204)
            call("DELETE", f"groups/{orphan_group}", actor="admin", status=204)
            call("POST", "resources/network/default/adopt", {"group_id":a,"owner_id":"alice"}, actor="admin", status=204)
            call("PATCH", "resources/network/default/visibility", {"visibility":"group"}, actor="alice", status=(403,404))
            call("PATCH", "resources/network/default/visibility", {"visibility":"group"}, actor="admin", status=204)
            call("PUT", f"resources/network/default/shares/{b}", {"permission":"use"}, actor="admin", status=204)
            default = call("GET","networks/default",actor="bob")
            assert default["permissions"]["use_resource"] and not default["permissions"]["manage"] and not default["permissions"]["share"]
            call("PUT", f"resources/network/default/shares/{b}", {"permission":"view"}, actor="alice", status=403)
            empty = call("POST","groups",{"name":"empty-infrastructure","limits":limits},actor="admin",status=201)["id"]
            call("POST","resources/transfer",{"resource_ids":[{"kind":"network","id":"default"}],
                 "target_group_id":empty,"target_owner_id":"system"},actor="admin",status=204)
            default_resource=next(item for item in call("GET",f"groups/{empty}/resources",actor="admin") if item["id"]=="default")
            assert default_resource["owner_id"]=="system"
            call("POST","resources/transfer",{"resource_ids":[{"kind":"network","id":"default"}],
                 "target_group_id":a,"target_owner_id":"system"},actor="admin",status=204)
            call("DELETE",f"groups/{empty}",actor="admin",status=204)
            print("PASS group removal blockers and administrator-managed default LAN")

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
                call("POST", "storage/raw/group-node/unscoped/overlay", {"source":{"type":"raw","name":raw["name"]}},actor="admin",status=400)
                call("POST", "storage/raw/group-node/unscoped/docker", {},actor="admin",status=400)
                call("POST", "storage/raw/group-node/unscoped/qcow2", b"bad",actor="admin",status=400)
                denied = call("POST", "storage/raw/group-node", {"name": "other", "size_gib": 1}, actor="alice", group=a, status=409)
                assert denied.get("details"), denied
                call("DELETE", "nodes/group-node", actor="admin", status=409)
                quota = call("GET", f"groups/{a}/quota", actor="alice")
                assert quota["disk_bytes"]["allocated"] == 1 << 30 and quota["memory_mib"]["limit"] is None
                unlimited={item:None for item in limits}
                call("PUT",f"groups/{a}/quota",unlimited,actor="admin")
                quota = call("GET",f"groups/{a}/quota",actor="alice")
                assert all(quota[item]["limit"] is None for item in limits) and quota["disk_bytes"]["allocated"] == 1 << 30
                call("PUT",f"groups/{a}/quota",{**unlimited,"disk_bytes":0},actor="admin",status=409)
                call("PUT",f"groups/{a}/quota",limits,actor="admin")
                if shutil.which("qemu-img"):
                    file_path=pathlib.Path(raw["path"]).resolve()
                    assert file_path.is_relative_to(root.resolve())
                    with file_path.open("r+b") as volume:
                        volume.write(os.urandom(32<<20))
                    export_request=urllib.request.Request(f"http://{listen}/v1/storage/raw/group-node/{raw['name']}/qcow2",
                        headers={"Authorization":"Bearer "+secret,"X-Remu-Actor":"alice","X-Remu-Role":"user"})
                    with urllib.request.urlopen(export_request,timeout=20) as download:
                        assert download.read(4)==b"QFI\xfb"
                        total=int(download.headers["Content-Length"])
                        call("DELETE",f"groups/{a}/members/alice",actor="admin",status=204)
                        try:
                            time.sleep(4)
                            received=4
                            while chunk := download.read(1<<20):
                                received+=len(chunk)
                        except http.client.IncompleteRead as exc:
                            received+=len(exc.partial)
                        finally:
                            call("PUT",f"groups/{a}/members/alice",{"role":"group_admin"},actor="admin",status=204)
                        assert received < total, (received,total)
                    print("PASS active QCOW2 download terminates after membership revocation")
                raw_key = f"group-node:{raw['name']}"
                call("POST","resources/transfer",{"resource_ids":[{"kind":"raw","id":raw_key}],
                     "target_group_id":b,"target_owner_id":"bob"},actor="admin",status=204)
                replacement=call("POST","storage/raw/group-node",{"name":"data","size_gib":1},actor="alice",group=a,status=201)
                assert replacement["name"] != raw["name"]
                call("DELETE","storage/raw/group-node/"+replacement["name"],actor="alice",status=204)
                call("POST","resources/transfer",{"resource_ids":[{"kind":"raw","id":raw_key}],
                     "target_group_id":a,"target_owner_id":"alice"},actor="admin",status=204)
                call("DELETE", "storage/raw/group-node/" + raw["name"], actor="alice", status=204)
                assert call("GET", f"groups/{a}/quota", actor="alice")["disk_bytes"]["allocated"] == 0
                print("PASS RAW quota, unlimited memory, and deletion reconciliation")

                call("PUT", f"groups/{a}/quota", {**limits, "disk_bytes": 4 << 30}, actor="admin")
                request = {"name": "vm", "boot": {"disk": str(root / "guest.raw"), "create_disk_gib": 1,
                           "firmware": "uefi", "memory_mib": 256, "cpus": 1, "no_network": True}}
                if args.disable_vm:
                    node = call("GET", "nodes/group-node", actor="alice")
                    assert node["vm_disabled"] and not node["network_only"] and not node["container_vms"]
                    assert node["storage_free_bytes"] > 0 and not any(node["available"].values())
                    call("POST", "vms", request, actor="alice", group=a, status=409)
                    call("POST", "container-jobs", {
                        "kind": "vm", "name": "container", "node": "group-node",
                        "image": {"image": "ubuntu:24.04", "size_bytes": 1 << 30},
                        "cpus": 1, "memory_mib": 512,
                    }, actor="alice", group=a, status=409)
                    assert not call("GET", "vms", actor="alice")
                    print("PASS combined storage without local VM placement")
                    return
                if args.kernel:
                    kernel = call("POST", "resources/artifacts", {"name": "test-kernel", "node": "group-node",
                                  "path": str(args.kernel.resolve()), "size_bytes": args.kernel.stat().st_size,
                                  "group_id": a, "owner_id": "alice"}, actor="admin", status=201)
                    request["boot"].update({"kernel": kernel["path"], "disk_controller": "virtio-blk", "append": "panic=0 console=ttyS0"})
                vm = call("POST", "vms", request, actor="alice", group=a, status=202, key="vm-create")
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
                call("PATCH", f"resources/vm/{vm_id}/visibility", {"visibility": "group"}, actor="alice", status=204)
                call("PUT", f"resources/vm/{vm_id}/shares/{b}", {"permission": "use"}, actor="alice", status=204)
                first_pause = call("POST", f"vms/{vm_id}/pause", actor="bob", status=(200, 202), key="pause-shared")
                assert call("POST", f"vms/{vm_id}/pause", actor="bob", status=(200, 202), key="pause-shared") == first_pause
                call("POST", f"vms/{vm_id}/resume", actor="alice", status=(200, 202))
                call("DELETE", f"resources/vm/{vm_id}/shares/{b}", actor="alice", status=204)
                call("POST", f"vms/{vm_id}/pause", actor="bob", status=(403, 404), key="pause-shared")
                print("PASS idempotent shared VM control and permission revocation")
                call("PATCH", f"resources/vm/{vm_id}/visibility", {"visibility": "private"}, actor="alice", status=204)
                raw_id = next(item["id"] for item in call("GET", f"groups/{a}/resources", actor="admin") if item["kind"] == "raw")
                bundle = [{"kind": "vm", "id": vm_id}, {"kind": "raw", "id": raw_id}]
                private_bundle = bundle + ([{"kind": "artifact", "id": kernel["id"]}] if args.kernel else [])
                def transfer(items, group, owner, status=204):
                    return call("POST", "resources/transfer", {"resource_ids": items, "target_group_id": group,
                                "target_owner_id": owner}, actor="admin", status=status)
                transfer(private_bundle, a, "new-owner")
                call("GET", "vms/" + vm_id, actor="alice", status=404)
                call("POST", "vms", request, actor="alice", group=a, status=404, key="vm-create")
                if args.psql:
                    subprocess.run([args.psql, os.environ["REMU_DATABASE_URL"], "-X", "-v", "ON_ERROR_STOP=1"], check=True,
                                   input=f"UPDATE remu_access_idempotency SET status=NULL,response=NULL WHERE cluster='{cluster}' AND actor_id='alice' AND request_key='vm-create';\n", text=True)
                    call("POST", "vms", request, actor="alice", group=a, status=404, key="vm-create")
                transfer(private_bundle, a, "alice")
                if args.kernel:
                    transfer(bundle, b, "bob", status=409)
                    call("PATCH", f"resources/artifact/{kernel['id']}/visibility", {"visibility": "group"}, actor="alice", status=204)
                    call("PUT", f"resources/artifact/{kernel['id']}/shares/{b}", {"permission": "use"}, actor="alice", status=204)
                transfer(bundle, b, "bob")
                assert call("GET", f"groups/{b}/quota", actor="bob")["vms"]["allocated"] == 1
                duplicate_vm=call("POST","vms",request,actor="alice",group=a,status=202)["id"]
                assert duplicate_vm!=vm_id
                for _ in range(120):
                    duplicate_state=call("GET",f"vms/{duplicate_vm}",actor="alice")["state"]
                    if duplicate_state=="running": break
                    time.sleep(.25)
                else: raise RuntimeError("replacement VM did not start")
                call("POST",f"vms/{duplicate_vm}/stop",actor="alice",status=(200,202))
                for _ in range(120):
                    if call("GET",f"vms/{duplicate_vm}",actor="alice")["state"]=="stopped": break
                    time.sleep(.25)
                else: raise RuntimeError("replacement VM did not stop")
                call("DELETE",f"vms/{duplicate_vm}?delete_root_volume=true",actor="alice",status=204)
                transfer(bundle, a, "alice")
                if args.kernel:
                    call("PATCH", f"resources/artifact/{kernel['id']}/visibility", {"visibility": "private"}, actor="alice", status=204)
                print("PASS private ownership transfer, retry authorization and shared dependency transfer")
                iso_id = None
                if args.iso_root and shutil.which("mkisofs"):
                    content_dir = root / "iso-content"
                    content_dir.mkdir()
                    (content_dir / "test.txt").write_text("test ISO media")
                    image = root / "media.iso"
                    subprocess.run(["mkisofs", "-quiet", "-o", str(image), str(content_dir)], check=True)
                    content = image.read_bytes()
                    upload = call("POST", "storage/iso/uploads", {"name":"test-media", "size_bytes":len(content)}, actor="alice", group=a, status=201)
                    iso_id = upload["name"]
                    call("PUT", f"storage/iso/{iso_id}/chunks/0", content, actor="alice", group=a)
                    call("POST", f"storage/iso/{iso_id}/complete", {"size_bytes":len(content)}, actor="alice", group=a, status=(200,201))
                    call("PUT", f"vms/{vm_id}/cdrom", {"name":iso_id}, actor="alice")
                    call("DELETE", f"storage/iso/{iso_id}", actor="alice", status=409)
                    call("DELETE", f"vms/{vm_id}/cdrom", actor="alice")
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
                    call("PATCH", f"resources/vm/{vm_id}/visibility", {"visibility":"group"}, actor="alice", status=204)
                    call("PUT", f"resources/vm/{vm_id}/shares/{b}", {"permission":"view"}, actor="alice", status=204)
                    safe = call("GET", f"vms/{vm_id}/snapshots/{snap_id}", actor="bob")
                    check_path = f"vms/{vm_id}/snapshots/{snap_id}/restore-check"
                    call("GET", check_path, actor="bob", status=(403, 404))
                    check = call("GET", check_path, actor="alice")
                    assert check["needs_stop"] and check["disk_bytes"] == 1 << 30
                    assert call("GET", f"vms/{vm_id}", actor="alice")["state"] == "running"
                    assert safe == call("GET", f"snapshots/{snap_id}", actor="bob")
                    call("GET",f"snapshots/{snap_id}/template-demand",actor="bob",group=b,status=403)
                    call("PUT",f"resources/vm/{vm_id}/shares/{b}",{"permission":"use"},actor="alice",status=204)
                    demand=call("GET",f"snapshots/{snap_id}/template-demand",actor="bob",group=b)
                    assert demand == {"cpus":1,"memory_mib":256,"disk_bytes":1<<30,
                                      "cuda_memory_clone_available":False}, demand
                    assert safe["stored_bytes"] > 0 and safe["type"]=="full" and "error" not in safe and "node" not in safe
                    assert call("GET", f"vms/{vm_id}/snapshots", actor="bob")[0]["id"] == snap_id
                    call("POST", f"vms/{vm_id}/snapshots/{snap_id}/restore", {}, actor="bob", status=403)
                    call("PATCH", f"resources/vm/{vm_id}/visibility", {"visibility":"private"}, actor="alice", status=204)
                    call("GET", f"vms/{vm_id}/snapshots/{snap_id}", actor="bob", status=404)
                    print("PASS inherited snapshot visibility and detail redaction")
                    if args.psql and saved["stored_bytes"] > 1:
                        # Reproduce an older reservation below the actual stored
                        # size. Completed snapshots must remain removable.
                        subprocess.run([args.psql, os.environ["REMU_DATABASE_URL"], "-X", "-v", "ON_ERROR_STOP=1"], check=True, text=True,
                                       input=f"UPDATE remu_access_resource SET pending=true,disk_bytes=1 WHERE cluster='{cluster}' AND kind='snapshot' AND resource_key='{snap_id}';\n"
                                             f"UPDATE remu_access_group SET disk_bytes=(SELECT sum(disk_bytes) FROM remu_access_resource WHERE cluster='{cluster}' AND group_id='{a}') WHERE cluster='{cluster}' AND id='{a}';\n")
                        call("GET", "snapshots/" + snap_id, actor="alice")
                        disk_quota=call("GET", f"groups/{a}/quota", actor="alice")["disk_bytes"]
                        assert disk_quota["reserved"]==0 and disk_quota["allocated"]>disk_quota["limit"] and disk_quota["available"]==0, disk_quota
                        call("PUT", f"groups/{a}/quota", {**limits, "disk_bytes":4<<30}, actor="admin")
                        print("PASS authoritative snapshot size reconciliation after reservation mismatch")
                transfer(private_bundle, a, "new-owner")
                if args.kernel:
                    inherited=next(item for item in call("GET",f"groups/{a}/resources",actor="alice") if item["id"]==snap_id)
                    assert not inherited["permissions"]["view"] and inherited["node"] is None and inherited["visibility"] is None
                stopped = call("POST", f"vms/{vm_id}/stop", actor="alice", status=(200, 202), key="private-stop")
                assert not (set(stopped or {}) - {"id", "state"}), stopped
                assert call("POST", f"vms/{vm_id}/stop", actor="alice", status=(200, 202), key="private-stop") == stopped
                for _ in range(60):
                    if call("GET", "vms/" + vm_id, actor="new-owner")["state"] in ("stopped", "failed"):
                        break
                    time.sleep(0.5)
                else:
                    raise RuntimeError("test VM did not stop")
                transfer(private_bundle, a, "alice")
                print("PASS private resource group administrator stop with restricted response and retry")
                if args.kernel:
                    assert not call("GET", check_path, actor="alice")["needs_stop"]
                    restored = call("POST", f"vms/{vm_id}/snapshots/{snap_id}/restore", {}, actor="alice", status=202)
                    assert restored["id"] == vm_id
                    for _ in range(180):
                        guest = call("GET", "vms/" + vm_id, actor="alice")
                        if guest["state"] == "running":
                            assert guest["snapshot_base"] == snap_id
                            break
                        assert guest["state"] != "failed", guest
                        time.sleep(.5)
                    else:
                        raise RuntimeError("snapshot restore did not finish")
                    call("POST", f"vms/{vm_id}/stop", actor="alice", status=(200,202))
                    for _ in range(120):
                        if call("GET", "vms/" + vm_id, actor="alice")["state"] == "stopped": break
                        time.sleep(.25)
                    else: raise RuntimeError("restored VM did not stop")
                    print("PASS snapshot restore requires VM management rights and preserves group VM identity")
                if args.psql:
                    settings=call("GET",f"vms/{vm_id}/settings",actor="alice")["settings"]
                    assert settings["name"]=="vm"
                    call("PUT",f"vms/{vm_id}/settings",settings,actor="alice")
                    subprocess.run([args.psql,os.environ["REMU_DATABASE_URL"],"-X","-v","ON_ERROR_STOP=1"],check=True,text=True,
                        input=f"UPDATE remu_access_idempotency SET status=NULL,response=NULL WHERE cluster='{cluster}' AND actor_id='alice' AND request_key='vm-create';\n")
                    recovered=call("POST","vms",request,actor="alice",group=a,key="vm-create",status=202)
                    assert recovered["id"]==vm_id
                    print("PASS original creation retry after settings changed its backend request key")
                if iso_id:
                    call("PUT", f"vms/{vm_id}/cdrom", {"name":iso_id}, actor="alice")
                    call("DELETE", f"storage/iso/{iso_id}", actor="alice", status=409)
                    call("DELETE", f"vms/{vm_id}/cdrom", actor="alice")
                    call("DELETE", f"storage/iso/{iso_id}", actor="alice", status=204)
                    print("PASS running and stopped VM ISO dependency tracking")
                call("PUT", f"groups/{a}/quota", {**limits, "disk_bytes":8<<30}, actor="admin")
                raw_name = raw_id.split(":", 1)[1]
                child = call("POST","storage/raw/group-node/child/overlay",{"source":{"type":"raw","name":raw_name}},actor="alice",group=a,status=201)
                call("DELETE", "vms/" + vm_id + "?delete_root_volume=true&delete_snapshots=false", actor="alice", status=409)
                node_token = (root/"node-api.token").read_text().strip()
                req=urllib.request.Request(f"http://{node_listen}/v1/vms/{vm_id}",headers={"Authorization":"Bearer "+node_token})
                with urllib.request.urlopen(req) as result:
                    assert result.status == 200
                call("DELETE", "storage/raw/group-node/"+child["name"],actor="alice",status=204)
                # A legacy overlay created directly on a trusted node has no
                # ownership dependency yet. The physical preflight must still
                # reject root deletion before removing the VM.
                request_body=json.dumps({"source":{"type":"raw","name":raw_name}}).encode()
                req=urllib.request.Request(f"http://{node_listen}/v1/node/storage/raw/legacy-child/overlay",method="POST",data=request_body,headers={"Authorization":"Bearer "+node_token,"Content-Type":"application/json"})
                with urllib.request.urlopen(req) as result:
                    assert result.status==201
                call("DELETE",f"vms/{vm_id}?delete_root_volume=true",actor="alice",status=409)
                req=urllib.request.Request(f"http://{node_listen}/v1/vms/{vm_id}",headers={"Authorization":"Bearer "+node_token})
                with urllib.request.urlopen(req) as result:
                    assert result.status==200
                call("POST","resources/raw/group-node:legacy-child/adopt",{"group_id":a,"owner_id":"alice"},actor="admin",status=204)
                call("DELETE",f"storage/raw/group-node/{raw_name}",actor="alice",status=409)
                call("DELETE","storage/raw/group-node/legacy-child",actor="alice",status=204)
                if args.kernel:
                    child = call("POST","storage/raw/group-node/snapshot-child/overlay",{"source":{"type":"snapshot","id":snap_id,"node":"group-node"}},actor="alice",group=a,status=201)
                    assert child["size_bytes"] == 1<<30
                    call("DELETE", f"snapshots/{snap_id}",actor="alice",status=409)
                    call("DELETE","storage/raw/group-node/"+child["name"],actor="alice",status=204)
                print("PASS VM root deletion preflight and snapshot overlay size inheritance")
                call("DELETE", "vms/" + vm_id + "?delete_root_volume=true&delete_snapshots=false", actor="alice", status=204)
                quota = call("GET", f"groups/{a}/quota", actor="alice")
                assert quota["vms"]["allocated"] == 0
                if args.kernel:
                    assert call("GET", "snapshots/" + snap_id, actor="alice")["id"] == snap_id
                    assert quota["disk_bytes"]["allocated"] > args.kernel.stat().st_size
                    if args.psql:
                        subprocess.run([args.psql, os.environ["REMU_DATABASE_URL"],"-X","-v","ON_ERROR_STOP=1"],check=True,text=True,input=f"DELETE FROM remu_access_resource WHERE cluster='{cluster}' AND ((kind='snapshot' AND resource_key='{snap_id}') OR (kind='vm' AND resource_key='{vm_id}'));")
                        call("GET",f"snapshots/{snap_id}",actor="alice",status=404)
                        call("POST",f"resources/snapshot/{snap_id}/adopt",{"group_id":a,"owner_id":"alice","display_name":"retained-legacy"},actor="admin",status=204)
                        adopted = call("GET",f"snapshots/{snap_id}",actor="alice")
                        assert adopted["vm_name"]=="retained-legacy"
                        assert call("GET",f"groups/{a}/quota",actor="alice")["disk_bytes"]["allocated"]==adopted["stored_bytes"]+args.kernel.stat().st_size
                        print("PASS verified legacy retained snapshot adoption")
                    call("DELETE", "snapshots/" + snap_id, actor="alice", status=204)
                    vm = call("POST", "vms", {**request, "name": "cascade", "boot": {**request["boot"], "disk": str(root / "cascade.raw")}}, actor="alice", group=a, status=202)
                    vm_id = vm["id"]
                    for _ in range(120):
                        if call("GET", "vms/" + vm_id, actor="alice")["state"] == "running":
                            break
                        time.sleep(0.5)
                    else:
                        raise RuntimeError("cascade test VM did not start")
                    plan_path = f"vms/{vm_id}/delete-plan"
                    assert call("GET", plan_path, actor="alice")["snapshots"] == []
                    call("GET", plan_path, actor="bob", status=(403, 404))
                    snapshot = call("POST", f"vms/{vm_id}/snapshots", {"type": "full"}, actor="alice", status=202)
                    snap_id = snapshot["id"]
                    for _ in range(120):
                        if call("GET", "snapshots/" + snap_id, actor="alice")["state"] == "complete":
                            break
                        time.sleep(0.5)
                    else:
                        raise RuntimeError("cascade test snapshot did not finish")
                    plan = call("GET", plan_path, actor="alice")
                    assert plan["snapshots"] == [snap_id]
                    incremental = call("POST", f"vms/{vm_id}/snapshots", {"type": "incremental"}, actor="alice", status=202)["id"]
                    for _ in range(120):
                        if call("GET", "snapshots/" + incremental, actor="alice")["state"] == "complete":
                            break
                        time.sleep(0.5)
                    else:
                        raise RuntimeError("incremental snapshot did not finish")
                    call("DELETE", "snapshots/" + snap_id, actor="alice", status=409)
                    call("POST", f"vms/{vm_id}/stop", actor="alice", status=(200, 202))
                    for _ in range(60):
                        if call("GET", "vms/" + vm_id, actor="alice")["state"] in ("stopped", "failed"):
                            break
                        time.sleep(0.5)
                    else:
                        raise RuntimeError("cascade test VM did not stop")
                    delete_path = f"vms/{vm_id}?delete_root_volume=true&delete_snapshots=true"
                    call("DELETE", delete_path, actor="alice", status=409)
                    call("DELETE", delete_path + "&snapshot_version=" + plan["snapshot_version"], actor="alice", status=409)
                    fresh = call("GET", plan_path, actor="alice")
                    assert fresh["snapshots"] == sorted([snap_id, incremental])
                    call("DELETE", delete_path + "&snapshot_version=" + fresh["snapshot_version"], actor="alice", status=204)
                    call("GET", "snapshots/" + snap_id, actor="alice", status=404)
                    call("GET", "snapshots/" + incremental, actor="alice", status=404)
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
