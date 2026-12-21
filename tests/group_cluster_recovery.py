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
    parser.add_argument("--share-initrd", type=Path, help="initramfs that mounts remu-share and writes guest-marker after isolation checks")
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
                with failure_lock:
                    gate = None
                    if failure["method"] == self.command and failure["path"] == self.path:
                        gate = failure.pop("gate", None)
                        if gate and failure.pop("no_drop", False):
                            failure.update(method=None,path=None)
                    reject = failure.get("before") and failure["method"] == self.command and failure["path"] == self.path
                    if reject:
                        failure.update(method=None,path=None,before=False)
                if reject:
                    body = b'{"error":"injected start rejection"}'
                    self.send_response(400)
                    self.send_header("Content-Type","application/json")
                    self.send_header("Content-Length",str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return
                if gate:
                    entered, release = gate
                    entered.set()
                    if not release.wait(30):
                        self.send_error(504)
                        return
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

        def call(method, path, body=None, actor="alice", group=None, key=None, addr=first, status=200, target=None, digest=None, view=None):
            headers = {"Authorization": "Bearer " + secret}
            if actor:
                headers.update({"X-Remu-Actor": actor, "X-Remu-Role": "admin" if actor == "admin" else "user"})
            if group:
                headers["X-Remu-Group"] = group
            if view:
                headers["X-Remu-View-Group"] = view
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
            reader=call("POST","groups",{"name":"reader","limits":limit},actor="admin",status=201)[1]["id"]
            call("PUT",f"groups/{reader}/members/reader",{"role":"member"},actor="admin",status=204)

            def verify_share(kind, key, path):
                share_path=f"resources/{kind}/{key}"
                call("PATCH",share_path+"/visibility",{"visibility":"group"},status=204)
                call("GET",path,actor="reader",status=404)
                call("PUT",share_path+f"/shares/{reader}",{"permission":"view"},status=204)
                visible=call("GET",path,actor="reader")[1]
                assert visible["permissions"]["view"] and not visible["permissions"]["use_resource"]
                call("DELETE",path,actor="reader",status=403)
                call("PUT",share_path+f"/shares/{reader}",{"permission":"use"},status=204)
                assert call("GET",path,actor="reader")[1]["permissions"]["use_resource"]
                call("DELETE",share_path+f"/shares/{reader}",status=204)
                call("GET",path,actor="reader",status=404)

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
            other = "node-b" if node == "node-a" else "node-a"
            call("PUT",f"groups/{reader}/nodes",{"mode":"selected","node_ids":[other]},actor="admin")
            raw_share=f"resources/raw/{node}:{raw['name']}"
            call("PATCH",raw_share+"/visibility",{"visibility":"group"},status=204)
            call("PUT",raw_share+f"/shares/{reader}",{"permission":"view"},status=204)
            assert [n["name"] for n in call("GET","nodes",actor="reader",view=reader)[1]] == [other]
            call("GET",f"nodes/{node}",actor="reader",view=reader,status=404)
            call("PUT",raw_share+f"/shares/{reader}",{"permission":"use"},status=204)
            source_node=next(n for n in call("GET","nodes",actor="reader",view=reader)[1] if n["name"]==node)
            assert not source_node["placement_allowed"] and "available" not in source_node and "total" not in source_node
            call("DELETE",raw_share+f"/shares/{reader}",status=204)
            call("PUT",f"groups/{reader}/nodes",{"mode":"all","node_ids":[]},actor="admin")
            verify_share("raw",f"{node}:{raw['name']}",f"storage/raw/{node}/{raw['name']}")
            call("DELETE", f"storage/raw/{node}/{raw['name']}", group=group, addr=second, status=204)
            print("PASS cross-controller quota admission and node selection")
            with failure_lock:
                failure.update(method="POST",path="/v1/vms",before=True)
            rejected = call("POST","vms",{"name":"rejected-vm","boot":{"disk":str(root/"rejected.raw"),"create_disk_gib":1,"firmware":"uefi","memory_mib":256,"cpus":1,"no_network":True}},group=group,target="node-b",status=202)[1]["id"]
            wait(lambda:call("GET",f"vms/{rejected}")[1]["state"]=="failed","VM failure was not observed")
            wait(lambda:call("GET",f"groups/{group}/quota")[1]["disk_bytes"]["reserved"]==0,"absent inline RAW reservation remained",seconds=45)
            assert call("GET",f"groups/{group}/quota")[1]["disk_bytes"]["allocated"]==0
            call("DELETE",f"vms/{rejected}",status=204)
            print("PASS failed inline RAW reservation recovery")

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
                router=call("POST","routers",{"name":"test-router","owner_node":"node-a","interfaces":[{"lan":lan_id}],"rules":[]},group=group,status=201)[1]["name"]
                verify_share("router",router,f"routers/{router}")
                assert call("DELETE",f"networks/{lan_id}",status=409)[1]["error"]=="network_in_use"
                call("DELETE",f"routers/{router}",status=202)
                wait(lambda:not any(item["id"]==router for item in call("GET",f"groups/{group}/resources")[1]),"router cleanup did not settle")
                if args.kernel:
                    call("PUT", f"groups/{group}/quota", {**limit,"disk_bytes":4<<30},actor="admin")
                    kernel=call("POST","resources/artifacts",{"name":"service-kernel","node":"node-a","path":str(args.kernel.resolve()),"size_bytes":args.kernel.stat().st_size,"group_id":group,"owner_id":"alice"},actor="admin",status=201)[1]
                    disk=call("POST","storage/raw/node-a",{"name":"service-disk","size_gib":1},group=group,status=201)[1]
                    call("PUT",f"groups/{group}/nodes",{"mode":"selected","node_ids":["node-b"]},actor="admin")
                    service={"name":"service-test","lan":lan_id,"source_node":"node-a","guest_port":8080,"boot":{"kernel":kernel["path"],"disk":disk["path"],"disk_controller":"virtio-blk","nic":"virtio-net","memory_mib":256,"cpus":1,"append":"panic=0 console=ttyS0"},"autoscale":{"min":1,"max":1,"scale_in_delay_secs":1}}
                    def private_disk_inodes():
                        inodes=set()
                        for fd in Path(f"/proc/{processes[1][0].pid}/fd").iterdir():
                            try:
                                target=os.readlink(fd)
                                info=fd.stat()
                                if target.endswith(" (deleted)") and info.st_size==1<<30:
                                    inodes.add((info.st_dev,info.st_ino))
                            except (FileNotFoundError,PermissionError):
                                pass
                        return inodes
                    original_inodes=private_disk_inodes()
                    call("POST","service-groups",{**service,"name":"too-many","autoscale":{"min":2,"max":2}},group=group,status=409)
                    svc=call("POST","service-groups",service,group=group,status=201)[1]
                    svc_id=svc["name"]
                    verify_share("service_group",svc_id,f"service-groups/{svc_id}")
                    def member_started():
                        members=call("GET",f"service-groups/{svc_id}",addr=second)[1]["members"]
                        return members and members[0]["state"]=="running" and members[0]["node"]=="node-b"
                    wait(member_started,"service group failed to launch member on assigned node",seconds=90)
                    member_inodes=private_disk_inodes()-original_inodes
                    assert member_inodes,"service member private disk was not observed"
                    assert call("GET",f"groups/{group}/quota")[1]["vms"]["allocated"]==1
                    member_id=call("GET",f"service-groups/{svc_id}")[1]["members"][0]["vm_id"]
                    for kind,key in [("network",lan_id),("artifact",kernel["id"]),("raw","node-a:"+disk["name"])]:
                        path=f"resources/{kind}/{key}"
                        call("PATCH",path+"/visibility",{"visibility":"group"},status=204)
                        call("PUT",path+f"/shares/{reader}",{"permission":"use"},status=204)
                    def transfer(items,target,owner,status=204):
                        call("POST","resources/transfer",{"resource_ids":items,"target_group_id":target,
                             "target_owner_id":owner},actor="admin",addr=second,status=status)
                    transfer([{"kind":"vm","id":member_id}],reader,"reader",409)
                    assert call("GET","cluster/status",actor="admin",view=reader)[1]["vms"]==0
                    transfer([{"kind":"service_group","id":svc_id}],reader,"reader")
                    assert call("GET",f"groups/{reader}/quota",actor="reader")[1]["vms"]["allocated"]==1
                    assert call("GET",f"groups/{group}/quota")[1]["vms"]["allocated"]==0
                    assert call("GET","cluster/status",actor="admin",view=reader)[1]["vms"]==1
                    call("DELETE",f"service-groups/{svc_id}",status=(403,404))
                    replacement=call("POST","service-groups",{**service,"autoscale":{"min":0,"max":1}},
                                     group=group,status=201)[1]["name"]
                    assert replacement!=svc_id
                    call("DELETE",f"service-groups/{replacement}",status=(202,204))
                    wait(lambda:call("GET",f"service-groups/{replacement}",status=(200,404))[0]==404,"replacement service cleanup did not settle")
                    transfer([{"kind":"service_group","id":svc_id}],group,"alice")
                    assert call("GET",f"groups/{group}/quota")[1]["vms"]["allocated"]==1
                    for kind,key in [("network",lan_id),("artifact",kernel["id"]),("raw","node-a:"+disk["name"])]:
                        call("DELETE",f"resources/{kind}/{key}/shares/{reader}",status=204)
                    print("PASS service member transfer protection, group transfer and filtered dashboard")
                    call("DELETE",f"service-groups/{svc_id}",status=202)
                    wait(lambda:call("GET",f"groups/{group}/quota",addr=second)[1]["vms"]["allocated"]==0,"service member quota did not return",seconds=90)
                    assert call("GET",f"groups/{group}/quota")[1]["disk_bytes"]["allocated"]==(1<<30)+args.kernel.stat().st_size
                    wait(lambda:not (member_inodes & private_disk_inodes()),"automatic VM private disk is still open")
                    if args.service_initrd:
                        initrd=call("POST","resources/artifacts",{"name":"service-initrd","node":"node-a","path":str(args.service_initrd.resolve()),"size_bytes":args.service_initrd.stat().st_size,"group_id":group,"owner_id":"alice"},actor="admin",status=201)[1]
                        elastic={**service,"name":"elastic","boot":{**service["boot"],"initrd":initrd["path"],"append":"rdinit=/init console=ttyS0 panic=0"},"autoscale":{"min":0,"max":1,"connections_per_second":1,"scale_in_delay_secs":1,"request_timeout_secs":45}}
                        elastic_id=call("POST","service-groups",elastic,group=group,status=201)[1]["name"]
                        port=int(address().rsplit(":",1)[1])
                        call("PUT",f"groups/{group}/network-policy",{"nat_allowed":False,"external_ports":[port],"ingress_domains":["scale.test"]},actor="admin")
                        rule=call("POST","ingresses",{"name":"elastic-ingress","domain":"scale.test","external_port":port,"path":"/","backend_protocol":"http","target":{"type":"service_group","name":elastic_id}},group=group,status=201)[1]
                        rule_id=rule["name"]
                        verify_share("ingress",rule_id,f"ingresses/{rule_id}")
                        if subprocess.run(["sh","-c","command -v openssl"],stdout=subprocess.DEVNULL,check=False).returncode==0:
                            certificate=root/"test-cert.pem"
                            private_key=root/"test-key.pem"
                            subprocess.run(["openssl","req","-x509","-newkey","rsa:2048","-nodes","-subj","/CN=scale.test","-days","1","-keyout",str(private_key),"-out",str(certificate)],check=True,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
                            cert=call("POST","ingress-certificates",{"name":"test-cert","certificate_pem":certificate.read_text(),"private_key_pem":private_key.read_text()},group=group,status=201)[1]["name"]
                            verify_share("certificate",cert,f"ingress-certificates/{cert}")
                            call("DELETE",f"ingress-certificates/{cert}",status=204)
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
                        # A health-checked warm VM is restarted with the same ID,
                        # then scaled from its immutable execution snapshot.
                        call("PUT",f"groups/{group}/nodes",{"mode":"all","node_ids":[]},actor="admin")
                        call("PUT",f"groups/{group}/quota",{**limit,"vms":2,"disk_bytes":8<<30},actor="admin")
                        live={**elastic,"name":"live-replicas","live_snapshot":True,
                              "readiness":{"type":"http_get","port":8080,"path":"/"},
                              "autoscale":{"min":1,"max":1,"scale_in_delay_secs":1}}
                        live_id=call("POST","service-groups",live,group=group,status=201)[1]["name"]
                        def live_status():
                            return call("GET",f"service-groups/{live_id}")[1]
                        first_member=wait(lambda:next(iter(live_status()["members"]),None),"warm VM not created",seconds=60)
                        wait(lambda:live_status().get("snapshot_phase")=="ready" and live_status()["members"][0]["ready"],"warm VM did not restart from automatic snapshot",seconds=180)
                        automatic=live_status()["automatic_snapshot_id"]
                        assert live_status()["members"][0]["vm_id"]==first_member["vm_id"]
                        assert live_status()["members"][0]["address"]==first_member["address"]
                        assert call("GET",f"vms/{first_member['vm_id']}")[1]["snapshot_base"]==automatic
                        assert call("GET",f"snapshots/{automatic}")[1]["system_managed"]
                        call("DELETE",f"snapshots/{automatic}",status=409)
                        call("PUT",f"service-groups/{live_id}/scale",{"replicas":2},group=group,status=202)
                        wait(lambda:len(live_status()["members"])==2 and all(m["ready"] for m in live_status()["members"]),"snapshot clone did not pass HTTP health check",seconds=90)
                        assert len({m["address"] for m in live_status()["members"]})==2
                        assert all(call("GET",f"vms/{m['vm_id']}")[1]["snapshot_base"]==automatic for m in live_status()["members"])
                        call("PUT",f"service-groups/{live_id}/scale",{"replicas":1},group=group,status=202)
                        wait(lambda:len(live_status()["members"])==1,"live replicas did not scale down",seconds=90)
                        assert live_status()["members"][0]["vm_id"]==first_member["vm_id"]
                        assert live_status()["automatic_snapshot_id"]==automatic
                        call("PUT",f"service-groups/{live_id}/scale",{"replicas":2},group=group,status=202)
                        wait(lambda:len(live_status()["members"])==2 and all(m["ready"] for m in live_status()["members"]),"automatic snapshot was not reused",seconds=90)
                        assert live_status()["automatic_snapshot_id"]==automatic
                        call("DELETE",f"service-groups/{live_id}",status=(202,204))
                        wait(lambda:call("GET",f"service-groups/{live_id}",status=(200,404))[0]==404,"live service was not deleted",seconds=90)
                        call("GET",f"snapshots/{automatic}",status=404)
                        call("PUT",f"groups/{group}/quota",{**limit,"disk_bytes":4<<30},actor="admin")
                        call("PUT",f"groups/{group}/nodes",{"mode":"selected","node_ids":["node-b"]},actor="admin")
                        call("DELETE","resources/artifacts/"+initrd["id"],status=204)
                        print("PASS demand-driven service scale-out, idle scale-in and quota recovery")
                    nat_port=int(address().rsplit(":",1)[1])
                    call("PUT",f"groups/{group}/network-policy",{"nat_allowed":True,"external_ports":[nat_port],"ingress_domains":[]},actor="admin")
                    nat=call("POST","networks",{"name":"forward-lan","cidr":"10.46.0.0/24","nat":{"enabled":True,"owner_node":"node-a"}},group=group,status=201)[1]["name"]
                    wait(lambda:call("GET",f"networks/{nat}")[1]["gateway_ready"],"NAT gateway not ready")
                    forward_service={**service,"name":"forward-service","lan":nat,"autoscale":{"min":0,"max":1}}
                    target_service=call("POST","service-groups",forward_service,group=group,status=201)[1]["name"]
                    forward=call("POST","network-forwards",{"name":"test-forward","protocol":"tcp","external_port":nat_port,"target":{"type":"service_group","name":target_service}},group=group,status=201)[1]["name"]
                    verify_share("forward",forward,f"network-forwards/{forward}")
                    call("DELETE",f"service-groups/{target_service}",status=409)
                    call("DELETE",f"network-forwards/{forward}",status=202)
                    wait(lambda:not any(item["id"]==forward for item in call("GET",f"groups/{group}/resources")[1]),"forward cleanup did not settle")
                    call("DELETE",f"service-groups/{target_service}",status=(202,204))
                    wait(lambda:not any(item["id"]==target_service for item in call("GET",f"groups/{group}/resources")[1]),"forward service cleanup did not settle")
                    call("DELETE",f"networks/{nat}",status=204)
                    print("PASS router, service, forwarding and ingress share permissions")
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
                def reuse_shared_name(kind,path,item,request_body):
                    resource_id=item["name"]
                    def move(destination, owner):
                        call("POST","resources/transfer",{"resource_ids":[{"kind":kind,"id":resource_id}],
                             "target_group_id":destination,"target_owner_id":owner},actor="admin",status=204)
                    move(reader,"reader")
                    replacement=call("POST",path,request_body,group=group,status=201)[1]
                    assert replacement["name"]!=resource_id
                    call("DELETE",path+"/"+replacement["name"],status=204)
                    move(group,"alice")
                rbd = call("POST", "storage/rbd", {"name": "shared-rbd", "size_gib": 1}, group=group, key="rbd-create", status=201)[1]
                assert call("GET", "storage/rbd/" + rbd["name"], addr=second)[1]["size_bytes"] == 1 << 30
                reuse_shared_name("rbd","storage/rbd",rbd,{"name":"shared-rbd","size_gib":1})
                verify_share("rbd",rbd["name"],"storage/rbd/"+rbd["name"])
                call("PUT", "storage/rbd/" + rbd["name"], {"size_gib": 2}, group=group, key="rbd-resize", addr=second)
                share = call("POST", "storage/cephfs", {"name": "shared-fs", "quota_bytes": 1 << 30}, group=group, status=201)[1]
                reuse_shared_name("cephfs","storage/cephfs",share,{"name":"shared-fs","quota_bytes":1<<30})
                assert call("GET", "storage/cephfs/" + share["name"], addr=second)[1]["quota_bytes"] == 1 << 30
                call("POST", "storage/rbd", {"name": "excess", "size_gib": 1}, group=group, status=409)
                assert call("GET", f"groups/{group}/quota")[1]["disk_bytes"]["allocated"] == 3 << 30
                call("DELETE", "storage/rbd/" + rbd["name"], addr=second, status=204)
                if args.share_initrd and args.kernel and args.iso_root:
                    recipient=call("POST","groups",{"name":"recipient","limits":{**limit,"disk_bytes":4<<30}},actor="admin",status=201)[1]["id"]
                    call("PUT",f"groups/{recipient}/members/bob",{"role":"member"},actor="admin",status=204)
                    sibling=call("POST","storage/cephfs",{"name":"private-sibling","quota_bytes":1<<30},group=group,status=201)[1]
                    share_root=args.iso_root.parent/"vm-shared"
                    sibling_file=share_root/sibling["name"]/"sibling-secret"
                    sibling_file.write_text("private")
                    kernel=call("POST","resources/artifacts",{"name":"shared-guest-kernel","node":"node-a","path":str(args.kernel.resolve()),"size_bytes":args.kernel.stat().st_size,"group_id":recipient,"owner_id":"bob"},actor="admin",status=201)[1]
                    initrd=call("POST","resources/artifacts",{"name":"shared-guest-initrd","node":"node-a","path":str(args.share_initrd.resolve()),"size_bytes":args.share_initrd.stat().st_size,"group_id":recipient,"owner_id":"bob"},actor="admin",status=201)[1]
                    share_path=f"resources/cephfs/{share['name']}"
                    call("PATCH",share_path+"/visibility",{"visibility":"group"},status=204)
                    call("PUT",share_path+f"/shares/{recipient}",{"permission":"view"},status=204)
                    visible=call("GET","storage/cephfs/"+share["name"],actor="bob")[1]
                    assert not visible["permissions"]["use_resource"] and "export" not in visible
                    payload={"name":"share-guest","boot":{"disk":str(root/"share-guest.raw"),"create_disk_gib":1,"firmware":"uefi","kernel":kernel["path"],"initrd":initrd["path"],"append":"rdinit=/init console=ttyS0 panic=0","disk_controller":"virtio-blk","memory_mib":384,"cpus":1,"no_network":True,"shared_folder":share["export"]}}
                    call("POST","vms",payload,actor="bob",group=recipient,status=403)
                    call("PUT",share_path+f"/shares/{recipient}",{"permission":"use"},status=204)
                    vm=call("POST","vms",payload,actor="bob",group=recipient,status=202)[1]["id"]
                    marker=share_root/share["name"]/"guest-marker"
                    try:
                        wait(lambda:marker.is_file() and marker.read_text().strip()=="group-share-isolated","guest did not mount its authorized CephFS folder",seconds=90)
                    except AssertionError:
                        print("CephFS guest:",call("GET",f"vms/{vm}",actor="admin")[1])
                        console=request.Request(f"http://{first}/v1/vms/{vm}/console",headers={"Authorization":"Bearer "+secret,"X-Remu-Actor":"admin","X-Remu-Role":"admin"})
                        with request.urlopen(console,timeout=10) as reply:
                            print(reply.read()[-5000:].decode(errors="replace"))
                        raise
                    call("DELETE",share_path+f"/shares/{recipient}",status=409)
                    call("DELETE","storage/cephfs/"+share["name"],actor="bob",status=403)
                    call("POST",f"vms/{vm}/stop",actor="bob",status=(200,202))
                    wait(lambda:call("GET",f"vms/{vm}",actor="bob")[1]["state"]=="stopped","share guest did not stop")
                    call("DELETE",f"vms/{vm}?delete_root_volume=true",actor="bob",status=204)
                    call("DELETE",share_path+f"/shares/{recipient}",status=204)
                    marker.unlink()
                    sibling_file.unlink()
                    call("DELETE","storage/cephfs/"+sibling["name"],status=204)
                    for artifact in (kernel,initrd):
                        call("DELETE","resources/artifacts/"+artifact["id"],actor="bob",status=204)
                    call("DELETE",f"groups/{recipient}/members/bob",actor="admin",status=204)
                    call("DELETE",f"groups/{recipient}",actor="admin",status=204)
                    print("PASS actual guest CephFS isolation, group view/use and revocation")
                call("DELETE", "storage/cephfs/" + share["name"], addr=second, status=204)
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
                verify_share("iso",iso_id,f"storage/iso/{iso_id}")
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
                verify_share("artifact",kernel["id"],"resources/artifacts/"+kernel["id"])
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
                disk_limit=(2<<30)+args.kernel.stat().st_size
                call("PUT",f"groups/{group}/quota",{**limit,"disk_bytes":disk_limit},actor="admin")
                race_disk=call("POST","storage/raw/node-b",{"name":"resize-race","size_gib":1},group=group,status=201)[1]
                race_path=f"storage/raw/node-b/{race_disk['name']}"
                with ThreadPoolExecutor(max_workers=2) as pool:
                    resize=pool.submit(call,"PUT",race_path,{"size_gib":2},group=group,addr=second,status=(200,409))
                    create=pool.submit(create_vm,("resize-race-vm",first))
                    resize_result,create_result=resize.result(),create.result()
                assert (resize_result[0],create_result[0]) in ((200,409),(409,202)),(resize_result,create_result)
                quota=call("GET",f"groups/{group}/quota")[1]["disk_bytes"]
                assert quota["allocated"]+quota["reserved"]<=disk_limit
                if create_result[0]==202:
                    race_vm=create_result[1]["id"]
                    wait(lambda:call("GET",f"vms/{race_vm}")[1]["state"]=="running","resize race VM did not start")
                    call("POST",f"vms/{race_vm}/stop",status=(200,202))
                    wait(lambda:call("GET",f"vms/{race_vm}")[1]["state"]=="stopped","resize race VM did not stop")
                    call("DELETE",f"vms/{race_vm}?delete_root_volume=true",status=204)
                call("DELETE",race_path,status=204)
                call("PUT",f"groups/{group}/quota",{**limit,"disk_bytes":4<<30},actor="admin")
                print("PASS concurrent RAW resize and VM admission share a single disk quota")
                vm=call("POST","vms",{"name":"snapshot-source","boot":{"disk":str(root/"source.raw"),"create_disk_gib":1,"kernel":kernel["path"],"disk_controller":"virtio-blk","firmware":"uefi","memory_mib":256,"cpus":1,"no_network":True,"append":"panic=0 console=ttyS0"}},group=group,key="source-vm",status=202)[1]
                vm_id=vm["id"]
                assert vm["node"]=="node-a"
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
                entered, release = threading.Event(), threading.Event()
                with failure_lock:
                    failure.update(method="DELETE",path=f"/v1/vms/{clone_id}",gate=(entered,release))
                call("POST",f"vms/{clone_id}/start",addr=first,status=202)
                try:
                    assert entered.wait(15), "restart cleanup was not dispatched"
                    call("POST",f"vms/{clone_id}/start",addr=second,status=409)
                    call("DELETE",f"vms/{clone_id}?delete_root_volume=true",addr=second,status=409)
                    call("POST","resources/transfer",{"resource_ids":[{"kind":"vm","id":clone_id}],
                         "target_group_id":reader,"target_owner_id":"reader"},actor="admin",addr=second,status=409)
                    quota=call("GET",f"groups/{group}/quota",addr=second)[1]["vms"]
                    assert quota["allocated"]+quota["reserved"]==1
                finally:
                    release.set()
                wait(lambda:call("GET",f"vms/{clone_id}")[1]["state"]=="running","restart did not recover from lost old VM deletion",seconds=90)
                call("POST",f"vms/{clone_id}/stop",status=(200,202))
                wait(lambda:call("GET",f"vms/{clone_id}")[1]["state"]=="stopped","restarted VM not stopped")
                print("PASS durable restart, concurrent mutation rejection and lost cleanup response")
                settings=call("GET",f"vms/{clone_id}/settings")[1]["settings"]
                settings["hardware"]["cpus"]=2
                call("PUT",f"vms/{clone_id}/settings",settings)
                assert call("GET",f"vms/{clone_id}/settings")[1]["settings"]["hardware"]["cpus"]==2
                call("DELETE",f"snapshots/{snap}",status=409)
                print("PASS cross-node clone settings preserve source dependencies")
                # Environment inspection requires an existing firmware-booted
                # RAW image. This clone's disk is deliberately not a Docker image.
                settings["boot"].update(kernel="",initrd="",append="")
                call("PUT",f"vms/{clone_id}/settings",settings)
                entered, release = threading.Event(), threading.Event()
                with failure_lock:
                    failure.update(method="POST",path="/v1/node/storage/container-env",gate=(entered,release),no_drop=True)
                with ThreadPoolExecutor(max_workers=2) as pool:
                    env_update=pool.submit(call,"PUT",f"vms/{clone_id}/container-env",{"TEST":"1"},status=409)
                    try:
                        if not entered.wait(10):
                            raise AssertionError(("environment inspection did not reach node",env_update.result(timeout=2)))
                        update=pool.submit(call,"PUT",f"groups/{reader}/quota",limit,actor="admin",addr=second)
                        update.result(timeout=5)
                    finally:
                        release.set()
                    env_update.result(timeout=20)
                print("PASS environment inspection does not hold the cluster database lock")
                with failure_lock:
                    failure.update(method="DELETE", path=f"/v1/vms/{clone_id}")
                call("DELETE",f"vms/{clone_id}?delete_root_volume=true",addr=second,key="clone-delete",status=503)
                with failure_lock:
                    failure.update(method="POST",path="/v1/node/storage/vm-root")
                call("DELETE",f"vms/{clone_id}?delete_root_volume=true",addr=second,key="clone-delete",status=503)
                quota=call("GET",f"groups/{group}/quota")[1]
                assert quota["vms"]["allocated"]==0 and quota["vms"]["reserved"]==0
                pending=next(item for item in call("GET","operations",actor="admin")[1] if item["kind"]=="raw" and item["operation_id"]==clone_id)
                assert pending["operation_kind"]=="vm"
                call("POST","operations/retry",{"kind":pending["kind"],"id":pending["id"]},actor="admin",status=202)
                wait(lambda:not any(item["id"]==clone_id for item in call("GET","vms")[1]),"interrupted VM and root deletion did not settle",seconds=60)
                call("DELETE",f"vms/{clone_id}?delete_root_volume=true",addr=first,key="clone-delete",status=204)
                print("PASS separate compute quota settlement and root deletion recovery")
                call("DELETE",f"snapshots/{snap}",status=204)
                call("DELETE","resources/artifacts/"+kernel["id"],status=204)
                assert call("GET",f"groups/{group}/quota")[1]["disk_bytes"]["allocated"]==0
                print("PASS cross-node snapshot template quota, idempotent capture and cleanup")

            audit = call("GET", "access-audit", actor="admin", addr=second)[1]
            assert any(event.get("before") and event.get("after") and event.get("request_id") for event in audit)
            assert any(event.get("before", {}).get("disk_bytes") == 1 << 30 for event in audit if event.get("before"))
            print("PASS transactional audit change history")
            call("DELETE",f"groups/{reader}/members/reader",actor="admin",status=204)
            call("DELETE",f"groups/{reader}",actor="admin",status=204)
            call("DELETE",f"groups/{group}",actor="admin",status=409)
            call("DELETE",f"groups/{group}/members/alice",actor="admin",status=204)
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
