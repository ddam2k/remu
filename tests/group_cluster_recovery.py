#!/usr/bin/env python3
"""Group quotas and interrupted operations across two real controllers/nodes."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import hashlib
import os
from pathlib import Path
import select
import socket
import subprocess
import tempfile
import threading
import time
from urllib import error, request
import uuid

from group_access import address


def wait(predicate, message, seconds=40):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        try:
            result = predicate()
            if result:
                return result
        except (error.URLError, AssertionError):
            pass
        time.sleep(0.25)
    raise AssertionError(message)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--remud", default="target/debug/remud")
    parser.add_argument("--kernel", type=Path)
    parser.add_argument("--service-initrd", type=Path, help="initramfs running a DHCP-configured HTTP service on port 8080 that returns group-service-ready")
    parser.add_argument("--ceph", action="store_true", help="use a disposable Ceph cluster")
    parser.add_argument("--iso-root", type=Path, help="the same shared CephFS ISO mount on both nodes")
    parser.add_argument("--vxlan", action="store_true", help="run in an isolated root network and mount namespace")
    args = parser.parse_args()
    if not os.environ.get("REMU_DATABASE_URL"):
        parser.error("set REMU_DATABASE_URL")
    if args.vxlan and not os.environ.get("REMU_GROUP_VXLAN_TEST"):
        parser.error("set REMU_GROUP_VXLAN_TEST in an isolated root network namespace")
    cluster = "group-multi-" + uuid.uuid4().hex[:12]
    with tempfile.TemporaryDirectory(prefix="remu-group-multi-") as work:
        root = Path(work)
        token = root / "api.token"
        secret = uuid.uuid4().hex
        token.write_text(secret + "\n")
        token.chmod(0o600)
        first, first_node, second, second_node = [address() for _ in range(4)]
        namespace = "remu-group-node-b"
        if args.vxlan:
            commands = [["ip", "link", "set", "lo", "up"], ["ip", "netns", "add", namespace],
                        ["ip", "link", "add", "remu-test-a", "type", "veth", "peer", "name", "remu-test-b"],
                        ["ip", "link", "set", "remu-test-b", "netns", namespace],
                        ["ip", "addr", "add", "10.230.0.1/24", "dev", "remu-test-a"],
                        ["ip", "link", "set", "remu-test-a", "up"],
                        ["ip", "netns", "exec", namespace, "ip", "link", "set", "lo", "up"],
                        ["ip", "netns", "exec", namespace, "ip", "addr", "add", "10.230.0.2/24", "dev", "remu-test-b"],
                        ["ip", "netns", "exec", namespace, "ip", "link", "set", "remu-test-b", "up"]]
            for command in commands:
                subprocess.run(command, check=True)
            second_node = "10.230.0.2:" + second_node.rsplit(":", 1)[1]
        processes = []
        failure = {"method": None, "path": None}
        failure_lock = threading.Lock()

        def launch(label, listen, *flags, prefix=()):
            directory = root / label
            directory.mkdir()
            log = root / (label + ".log")
            with log.open("w") as output:
                daemon = subprocess.Popen([*prefix, args.remud, "--listen", listen, "--snapshots", str(directory), *flags],
                                          stdout=output, stderr=output)
            processes.append((daemon, log))
            return daemon

        class FaultProxy(BaseHTTPRequestHandler):
            def relay(self):
                if self.headers.get("Upgrade"):
                    # The ingress controller uses an HTTP/1.1 upgraded TCP
                    # connection to transport traffic to the guest.
                    self.close_connection = True
                    host, port = second_node.rsplit(":", 1)
                    with socket.create_connection((host, int(port)), timeout=10) as upstream:
                        headers = "".join(f"{name}: {value}\r\n" for name, value in self.headers.items())
                        upstream.sendall(f"{self.command} {self.path} HTTP/1.1\r\n{headers}\r\n".encode())
                        upstream.settimeout(None)
                        while True:
                            ready, _, _ = select.select([upstream, self.connection], [], [], 90)
                            if not ready:
                                return
                            for source in ready:
                                block = source.recv(65536)
                                if not block:
                                    return
                                destination = self.connection if source is upstream else upstream
                                destination.sendall(block)
                content = self.rfile.read(int(self.headers.get("Content-Length", 0)))
                outgoing = request.Request("http://" + second_node + self.path, method=self.command,
                                           data=content if content else None,
                                           headers={key: value for key, value in self.headers.items()
                                                    if key.lower() not in ("host", "connection", "content-length")})
                try:
                    reply = request.urlopen(outgoing, timeout=30)
                except error.HTTPError as exc:
                    reply = exc
                with reply:
                    body = reply.read()
                    with failure_lock:
                        drop = (failure["method"] == self.command and failure["path"] == self.path
                                and 200 <= reply.status < 300)
                        if drop:
                            failure.update(method=None, path=None)
                    if drop:
                        self.close_connection = True
                        self.connection.shutdown(socket.SHUT_RDWR)
                        return
                    self.send_response(reply.status)
                    self.send_header("Content-Type", reply.headers.get("Content-Type", "application/json"))
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)

            do_GET = do_POST = do_PUT = do_DELETE = do_OPTIONS = relay

            def log_message(self, format, *args):
                pass

        proxy = ThreadingHTTPServer(("127.0.0.1", 0), FaultProxy)
        threading.Thread(target=proxy.serve_forever, daemon=True).start()

        def call(method, path, body=None, actor="alice", group=None, key=None, addr=first, status=200, target=None, digest=None):
            headers = {"Authorization": "Bearer " + secret}
            if actor:
                headers.update({"X-Remu-Actor": actor, "X-Remu-Role": "admin" if actor == "admin" else "user"})
            if group:
                headers["X-Remu-Group"] = group
            if key:
                headers["Idempotency-Key"] = key
            if target:
                headers["X-Remu-Target-Node"] = target
            if digest:
                headers["X-Remu-Content-SHA256"]=digest
            if body is not None:
                headers["Content-Type"] = "application/octet-stream" if isinstance(body,bytes) else "application/json"
            req = request.Request("http://" + addr + "/v1/" + path, method=method, headers=headers,
                                  data=body if isinstance(body,bytes) else None if body is None else json.dumps(body).encode())
            try:
                reply = request.urlopen(req, timeout=30)
            except error.HTTPError as exc:
                reply = exc
            with reply:
                data = reply.read()
                accepted = status if isinstance(status, tuple) else (status,)
                assert reply.status in accepted, (method, path, reply.status, data)
                return reply.status, json.loads(data) if data else None

        try:
            iso_flags = ["--iso-root",str(args.iso_root)] if args.iso_root else []
            launch("primary", first, "--role", "combined", "--cluster", cluster, "--node-listen", first_node,
                   *( ["--underlay-ip", "10.230.0.1"] if args.vxlan else []),
                   "--node-name", "node-a", "--token-file", str(token), "--ingress-bind", "127.0.0.1", *iso_flags)
            launch("secondary-node", second_node, "--role", "node", *iso_flags, prefix=("ip","netns","exec",namespace) if args.vxlan else ())
            secondary_controller = launch("secondary-controller", second, "--role", "controller", "--cluster", cluster,
                                          "--token-file", str(token), "--ingress-bind", "127.0.0.1")
            wait(lambda: call("GET", "groups", actor="admin")[0] == 200, "primary did not start")
            wait(lambda: call("GET", "groups", actor="admin", addr=second)[0] == 200, "secondary controller did not start")
            secondary_token = root / "secondary-node" / "api.token"
            wait(secondary_token.is_file, "secondary token not generated")
            registration={"name": "node-b", "url": f"http://127.0.0.1:{proxy.server_port}", "token": secondary_token.read_text().strip()}
            if args.vxlan:
                registration["underlay_ip"]="10.230.0.2"
            call("POST", "nodes", registration, actor="admin", status=201)
            wait(lambda: len([node for node in call("GET", "nodes", actor="admin")[1] if node["state"] == "ready"]) == 2,
                 "second node did not report ready")
            limit = {"cpus": 2, "memory_mib": 2048, "disk_bytes": 1 << 30, "vms": 1}
            _, group = call("POST", "groups", {"name": "test", "limits": limit}, actor="admin", key="first-group", status=201)
            assert call("POST", "groups", {"name": "test", "limits": limit}, actor="admin", key="first-group", addr=second, status=201)[1]["id"]==group["id"]
            group = group["id"]
            call("PUT", f"groups/{group}/members/alice", {"role": "group_admin"}, actor="admin", status=204)
            call("PUT", f"groups/{group}/nodes", {"mode": "selected", "node_ids": ["node-b"]}, actor="admin")
            call("POST", "storage/raw/node-a", {"name": "disallowed", "size_gib": 1}, group=group, status=403)
            call("PUT", f"groups/{group}/nodes", {"mode": "all", "node_ids": []}, actor="admin")

            with ThreadPoolExecutor(max_workers=2) as pool:
                def create(entry):
                    node, controller, name = entry
                    return node, call("POST", f"storage/raw/{node}", {"name": name, "size_gib": 1},
                                      group=group, addr=controller, key=name, status=(201, 409))
                results = list(pool.map(create, [("node-a", first, "a"), ("node-b", second, "b")]))
            assert sorted(reply[0] for _, reply in results) == [201, 409], results
            node, (_, raw) = next((node, reply) for node, reply in results if reply[0] == 201)
            assert call("GET", f"groups/{group}/quota", addr=second)[1]["disk_bytes"]["allocated"] == 1 << 30
            call("DELETE", f"storage/raw/{node}/{raw['name']}", group=group, addr=second, status=204)
            print("PASS cross-controller quota admission and node selection")

            with failure_lock:
                failure.update(method="POST", path="/v1/node/storage/raw")
            payload = {"name": "lost-response", "size_gib": 1}
            call("POST", "storage/raw/node-b", payload, group=group, key="create-once", addr=second, status=(500, 503))
            secondary_controller.kill()
            secondary_controller.wait(10)
            launch("restarted-controller", second, "--role", "controller", "--cluster", cluster,
                   "--token-file", str(token), "--ingress-bind", "127.0.0.1")
            def reconciled():
                quota = call("GET", f"groups/{group}/quota", addr=second)[1]["disk_bytes"]
                return quota["allocated"] == 1 << 30 and quota["reserved"] == 0
            wait(reconciled, "creation response loss was not reconciled")
            original = call("POST", "storage/raw/node-b", payload, group=group, key="create-once", addr=second, status=201)[1]
            retry = call("POST", "storage/raw/node-b", payload, group=group, key="create-once", status=201)[1]
            assert retry["name"] == original["name"]
            call("POST", "storage/raw/node-b", {**payload, "size_gib": 2}, group=group, key="create-once", status=409)
            with failure_lock:
                failure.update(method="DELETE", path="/v1/node/storage/raw/" + original["name"])
            call("DELETE", "storage/raw/node-b/" + original["name"], group=group, key="delete-once", status=(500, 503))
            wait(lambda: call("GET", f"groups/{group}/quota", addr=second)[1]["disk_bytes"]["reserved"] == 0,
                 "deletion response loss was not reconciled")
            assert call("GET", f"groups/{group}/quota")[1]["disk_bytes"]["allocated"] == 0
            call("DELETE","storage/raw/node-b/"+original["name"],key="delete-once",addr=second,status=204)
            print("PASS lost backend responses, controller restart and idempotent cross-controller retry")

            qcow=root/"upload.qcow2"
            if subprocess.run(["sh","-c","command -v qemu-img >/dev/null"],check=False).returncode==0:
                subprocess.run(["qemu-img","create","-q","-f","qcow2",str(qcow),"64M"],check=True)
                data=qcow.read_bytes()
                digest=hashlib.sha256(data).hexdigest()
                path="storage/raw/node-a/imported/qcow2"
                call("POST",path,data,group=group,key="wrong-digest",digest="0"*64,status=400)
                image=call("POST",path,data,group=group,key="qcow-once",digest=digest,status=201)[1]
                assert call("POST",path,data,group=group,key="qcow-once",digest=digest,addr=second,status=201)[1]["name"]==image["name"]
                call("POST",path,data,group=group,key="qcow-once",digest="0"*64,status=409)
                call("DELETE","storage/raw/node-a/"+image["name"],status=204)
                print("PASS streamed QCOW2 digest and retry")

            if args.vxlan:
                lan=call("POST","networks",{"name":"vxlan-test","cidr":"10.45.0.0/24"},group=group,status=201)[1]
                lan_id=lan["name"]
                wait(lambda: len([node for node in call("GET",f"networks/{lan_id}",addr=second)[1]["nodes"] if node["ready"]])==2,
                     "LAN not applied on both nodes")
                if_alias=f"remu:{cluster}:{lan['vni']}:vxlan"
                for prefix,peer in [([],"10.230.0.2"),(["ip","netns","exec",namespace],"10.230.0.1")]:
                    links=json.loads(subprocess.check_output([*prefix,"ip","-j","link","show"],text=True))
                    device=next(entry["ifname"] for entry in links if entry.get("ifalias")==if_alias)
                    entries=json.loads(subprocess.check_output([*prefix,"bridge","-j","fdb","show","dev",device],text=True))
                    assert any(entry.get("dst")==peer for entry in entries),entries
                if args.kernel:
                    call("PUT", f"groups/{group}/quota", {**limit,"disk_bytes":4<<30},actor="admin")
                    kernel=call("POST","resources/artifacts",{"name":"service-kernel","node":"node-a","path":str(args.kernel.resolve()),"size_bytes":args.kernel.stat().st_size,"group_id":group,"owner_id":"alice"},actor="admin",status=201)[1]
                    disk=call("POST","storage/raw/node-a",{"name":"service-disk","size_gib":1},group=group,status=201)[1]
                    call("PUT",f"groups/{group}/nodes",{"mode":"selected","node_ids":["node-b"]},actor="admin")
                    service={"name":"service-test","lan":lan_id,"source_node":"node-a","guest_port":8080,"boot":{"kernel":kernel["path"],"disk":disk["path"],"disk_controller":"virtio-blk","nic":"virtio-net","memory_mib":256,"cpus":1,"append":"panic=0 console=ttyS0"},"autoscale":{"min":1,"max":1,"scale_in_delay_secs":1}}
                    call("POST","service-groups",{**service,"name":"too-many","autoscale":{"min":2,"max":2}},group=group,status=409)
                    svc=call("POST","service-groups",service,group=group,status=201)[1]
                    svc_id=svc["name"]
                    def member_started():
                        members=call("GET",f"service-groups/{svc_id}",addr=second)[1]["members"]
                        return members and members[0]["state"]=="running" and members[0]["node"]=="node-b"
                    wait(member_started,"service group failed to launch member on assigned node",seconds=90)
                    assert call("GET",f"groups/{group}/quota")[1]["vms"]["allocated"]==1
                    call("DELETE",f"service-groups/{svc_id}",status=202)
                    wait(lambda:call("GET",f"groups/{group}/quota",addr=second)[1]["vms"]["allocated"]==0,"service member quota did not return",seconds=90)
                    assert call("GET",f"groups/{group}/quota")[1]["disk_bytes"]["allocated"]==(1<<30)+args.kernel.stat().st_size
                    if args.service_initrd:
                        initrd=call("POST","resources/artifacts",{"name":"service-initrd","node":"node-a","path":str(args.service_initrd.resolve()),"size_bytes":args.service_initrd.stat().st_size,"group_id":group,"owner_id":"alice"},actor="admin",status=201)[1]
                        elastic={**service,"name":"elastic","boot":{**service["boot"],"initrd":initrd["path"],"append":"rdinit=/init console=ttyS0 panic=0"},"autoscale":{"min":0,"max":1,"connections_per_second":1,"scale_in_delay_secs":1,"request_timeout_secs":45}}
                        elastic_id=call("POST","service-groups",elastic,group=group,status=201)[1]["name"]
                        port=int(address().rsplit(":",1)[1])
                        call("PUT",f"groups/{group}/network-policy",{"nat_allowed":False,"external_ports":[port],"ingress_domains":["scale.test"]},actor="admin")
                        rule=call("POST","ingresses",{"name":"elastic-ingress","domain":"scale.test","external_port":port,"path":"/","backend_protocol":"http","target":{"type":"service_group","name":elastic_id}},group=group,status=201)[1]
                        rule_id=rule["name"]
                        wait(lambda:any(call("GET",f"ingresses/{rule_id}",addr=controller)[1]["bound"] for controller in (first,second)),"ingress listener did not bind")
                        req=request.Request(f"http://127.0.0.1:{port}/",headers={"Host":"scale.test"})
                        try:
                            with request.urlopen(req,timeout=60) as reply:
                                assert b"group-service-ready" in reply.read(), "unexpected scaled service response"
                        except error.HTTPError as exc:
                            print("Ingress error:",exc.read().decode(errors="replace"))
                            members=call("GET",f"service-groups/{elastic_id}")[1]["members"]
                            for member in members:
                                console_request=request.Request(f"http://{first}/v1/vms/{member['vm_id']}/console",headers={"Authorization":"Bearer "+secret,"X-Remu-Actor":"admin","X-Remu-Role":"admin"})
                                with request.urlopen(console_request,timeout=10) as console:
                                    print(console.read()[-6000:].decode(errors="replace"))
                            raise
                        assert call("GET",f"groups/{group}/quota")[1]["vms"]["allocated"]==1
                        wait(lambda:call("GET",f"groups/{group}/quota",addr=second)[1]["vms"]["allocated"]==0,"idle service did not scale in or return its quota",seconds=90)
                        call("DELETE",f"ingresses/{rule_id}",status=204)
                        call("DELETE",f"service-groups/{elastic_id}",status=(202,204))
                        wait(lambda:call("GET",f"service-groups/{elastic_id}",status=404)[0]==404,"elastic service still exists")
                        call("DELETE","resources/artifacts/"+initrd["id"],status=204)
                        print("PASS demand-driven service scale-out, idle scale-in and quota recovery")
                    call("DELETE","storage/raw/node-a/"+disk["name"],status=204)
                    call("DELETE","resources/artifacts/"+kernel["id"],status=204)
                    print("PASS service-group quota, assigned placement and automatic member cleanup")
                call("DELETE", f"networks/{lan_id}", status=204)
                for prefix in [[],["ip","netns","exec",namespace]]:
                    links=json.loads(subprocess.check_output([*prefix,"ip","-j","link","show"],text=True))
                    assert not any(entry.get("ifalias")==if_alias for entry in links)
                print("PASS real two-node VXLAN peer configuration and complete LAN deletion")

            if args.ceph:
                call("PUT", f"groups/{group}/quota", {**limit, "disk_bytes": 3 << 30}, actor="admin")
                rbd = call("POST", "storage/rbd", {"name": "shared-rbd", "size_gib": 1}, group=group, key="rbd-create", status=201)[1]
                assert call("GET", "storage/rbd/" + rbd["name"], addr=second)[1]["size_bytes"] == 1 << 30
                call("PUT", "storage/rbd/" + rbd["name"], {"size_gib": 2}, group=group, key="rbd-resize", addr=second)
                share = call("POST", "storage/cephfs", {"name": "shared-fs", "quota_bytes": 1 << 30}, group=group, status=201)[1]
                assert call("GET", "storage/cephfs/" + share["name"], addr=second)[1]["quota_bytes"] == 1 << 30
                call("POST", "storage/rbd", {"name": "excess", "size_gib": 1}, group=group, status=409)
                assert call("GET", f"groups/{group}/quota")[1]["disk_bytes"]["allocated"] == 3 << 30
                call("DELETE", "storage/cephfs/" + share["name"], addr=second, status=204)
                call("DELETE", "storage/rbd/" + rbd["name"], addr=second, status=204)
                assert call("GET", f"groups/{group}/quota")[1]["disk_bytes"]["allocated"] == 0
                print("PASS real CephFS/RBD allocations, resize, quota and cross-controller deletion")

            if args.iso_root:
                image=root/"install.iso"
                source=root/"iso-content"
                source.mkdir()
                (source/"marker.txt").write_text("group ISO integration test\n")
                subprocess.run(["mkisofs","-quiet","-o",str(image),str(source)],check=True)
                content=image.read_bytes()
                upload=call("POST","storage/iso/uploads",{"name":"test-iso","size_bytes":len(content)},group=group,key="iso-begin",status=201)[1]
                iso_id=upload["name"]
                for offset in range(0,len(content),1<<20):
                    chunk=content[offset:offset+(1<<20)]
                    assert call("PUT",f"storage/iso/{iso_id}/chunks/{offset}",chunk,group=group)[1]["offset"]==offset+len(chunk)
                    assert call("PUT",f"storage/iso/{iso_id}/chunks/{offset}",chunk,group=group,addr=second)[1]["offset"]==offset+len(chunk)
                iso=call("POST",f"storage/iso/{iso_id}/complete",{"size_bytes":len(content)},group=group,key="iso-finish",status=(200,201))[1]
                assert call("GET",f"storage/iso/{iso_id}",addr=second)[1]["size_bytes"]==len(content)
                assert call("GET",f"groups/{group}/quota")[1]["disk_bytes"]["allocated"]==len(content)
                call("DELETE",f"storage/iso/{iso_id}",addr=second,status=204)
                print("PASS shared CephFS ISO upload, repeated chunks and quota")

            if args.kernel and not args.vxlan:
                call("PUT",f"groups/{group}/quota",{**limit,"disk_bytes":4<<30},actor="admin")
                artifact_request={"name":"interrupted-kernel","node":"node-b","path":str(args.kernel.resolve()),"size_bytes":args.kernel.stat().st_size,"group_id":group,"owner_id":"alice"}
                with failure_lock:
                    failure.update(method="POST",path="/v1/node/artifacts/import")
                call("POST","resources/artifacts",artifact_request,actor="admin",key="artifact-create",addr=second,status=(500,503))
                pending=next(item for item in call("GET","operations",actor="admin")[1] if item["kind"]=="artifact")
                call("GET","operations",status=403)
                call("POST","operations/retry",{"kind":pending["kind"],"id":pending["id"]},actor="admin",status=202)
                wait(lambda: call("GET",f"groups/{group}/quota")[1]["disk_bytes"]["reserved"]==0,
                     "interrupted artifact registration did not settle",seconds=60)
                recovered=call("POST","resources/artifacts",artifact_request,actor="admin",key="artifact-create",status=201)[1]
                assert call("GET",f"groups/{group}/quota")[1]["disk_bytes"]["allocated"]==args.kernel.stat().st_size
                call("DELETE","resources/artifacts/"+recovered["id"],key="artifact-delete",status=204)
                call("DELETE","resources/artifacts/"+recovered["id"],key="artifact-delete",addr=second,status=204)
                print("PASS interrupted boot artifact registration and idempotent deletion")
                kernel=call("POST","resources/artifacts",{"name":"clone-kernel","node":"node-a","path":str(args.kernel.resolve()),"size_bytes":args.kernel.stat().st_size,"group_id":group,"owner_id":"alice"},actor="admin",status=201)[1]
                def create_vm(entry):
                    name, controller = entry
                    payload={"name":name,"boot":{"disk":str(root/(name+".raw")),"create_disk_gib":1,"kernel":kernel["path"],"disk_controller":"virtio-blk","firmware":"uefi","memory_mib":256,"cpus":1,"no_network":True,"append":"panic=0 console=ttyS0"}}
                    return call("POST","vms",payload,group=group,target="node-a",addr=controller,status=(202,409))
                with ThreadPoolExecutor(max_workers=2) as pool:
                    vm_results=list(pool.map(create_vm,[("concurrent-a",first),("concurrent-b",second)]))
                assert sorted(result[0] for result in vm_results)==[202,409],vm_results
                admitted=next(result[1]["id"] for result in vm_results if result[0]==202)
                wait(lambda:call("GET",f"vms/{admitted}")[1]["state"]=="running","admitted VM did not start")
                call("POST",f"vms/{admitted}/stop",status=(200,202))
                wait(lambda:call("GET",f"vms/{admitted}")[1]["state"]=="stopped","admitted VM did not stop")
                call("DELETE",f"vms/{admitted}?delete_root_volume=true",status=204)
                print("PASS cross-controller concurrent VM quota admission")
                vm=call("POST","vms",{"name":"snapshot-source","boot":{"disk":str(root/"source.raw"),"create_disk_gib":1,"kernel":kernel["path"],"disk_controller":"virtio-blk","firmware":"uefi","memory_mib":256,"cpus":1,"no_network":True,"append":"panic=0 console=ttyS0"}},group=group,target="node-a",key="source-vm",status=202)[1]
                vm_id=vm["id"]
                wait(lambda: call("GET",f"vms/{vm_id}")[1]["state"]=="running","source VM failed to start")
                snapshot=call("POST",f"vms/{vm_id}/snapshots",{"type":"full"},group=group,key="capture-once",status=202)[1]
                snap=snapshot["id"]
                assert call("POST",f"vms/{vm_id}/snapshots",{"type":"full"},group=group,key="capture-once",addr=second,status=202)[1]["id"]==snap
                call("POST",f"vms/{vm_id}/snapshots",{"type":"incremental"},group=group,key="capture-once",status=409)
                wait(lambda:call("GET",f"snapshots/{snap}",addr=second)[1]["state"]=="complete","snapshot not complete")
                call("POST",f"vms/{vm_id}/stop",status=(200,202))
                wait(lambda:call("GET",f"vms/{vm_id}")[1]["state"]=="stopped","source VM not stopped")
                call("DELETE",f"vms/{vm_id}?delete_root_volume=true",status=204)
                # The captured disk and compute demand are checked before the
                # snapshot artifact is copied to a different host.
                used=call("GET",f"groups/{group}/quota")[1]["disk_bytes"]["allocated"]
                call("PUT",f"groups/{group}/quota",{**limit,"disk_bytes":used},actor="admin")
                clone_request={"name":"snapshot-clone","snapshot_template_id":snap,"source_node":"node-a"}
                call("POST","vms",clone_request,group=group,target="node-b",addr=second,status=409)
                call("PUT",f"groups/{group}/quota",{**limit,"disk_bytes":4<<30},actor="admin")
                clone=call("POST","vms",clone_request,group=group,target="node-b",addr=second,status=202)[1]
                clone_id=clone["id"]
                wait(lambda:call("GET",f"vms/{clone_id}")[1]["state"]=="running","snapshot clone did not start",seconds=90)
                assert call("GET",f"vms/{clone_id}")[1]["node"]=="node-b"
                call("DELETE",f"snapshots/{snap}",status=409)
                call("POST",f"vms/{clone_id}/stop",status=(200,202))
                wait(lambda:call("GET",f"vms/{clone_id}")[1]["state"]=="stopped","clone VM not stopped")
                with failure_lock:
                    failure.update(method="DELETE", path=f"/v1/vms/{clone_id}")
                call("DELETE",f"vms/{clone_id}?delete_root_volume=true",addr=second,key="clone-delete",status=503)
                wait(lambda:call("GET",f"groups/{group}/quota")[1]["vms"]["allocated"]==0,"interrupted VM deletion did not return quota",seconds=60)
                call("DELETE",f"vms/{clone_id}?delete_root_volume=true",addr=first,key="clone-delete",status=204)
                call("DELETE",f"snapshots/{snap}",status=204)
                call("DELETE","resources/artifacts/"+kernel["id"],status=204)
                assert call("GET",f"groups/{group}/quota")[1]["disk_bytes"]["allocated"]==0
                print("PASS cross-node snapshot template quota, idempotent capture and cleanup")

            audit = call("GET", "access-audit", actor="admin", addr=second)[1]
            assert any(event.get("before") and event.get("after") and event.get("request_id") for event in audit)
            assert any(event.get("before", {}).get("disk_bytes") == 1 << 30 for event in audit if event.get("before"))
            print("PASS transactional audit change history")
            call("DELETE",f"groups/{group}",actor="admin",key="delete-group",status=204)
            call("DELETE",f"groups/{group}",actor="admin",key="delete-group",addr=second,status=204)
        finally:
            proxy.shutdown()
            proxy.server_close()
            for daemon, log in reversed(processes):
                daemon.terminate()
                try:
                    daemon.wait(8)
                except subprocess.TimeoutExpired:
                    daemon.kill()
                    daemon.wait(8)
                print(f"{log.name}:\n{log.read_text()[-1500:]}")
            if args.vxlan:
                subprocess.run(["ip","netns","delete",namespace],check=False)


if __name__ == "__main__":
    main()
