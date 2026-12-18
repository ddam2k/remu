#!/usr/bin/env python3
"""Exercise the real management HTTP server, session cookies and personal CLI credentials."""
import argparse
import base64
import http.cookiejar
import json
import os
import socket
from pathlib import Path
import subprocess
import tempfile
import time
from urllib import error, request
import uuid

from group_access import address
from group_cluster_recovery import wait


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--remud", required=True)
    parser.add_argument("--remu", required=True)
    parser.add_argument("--admin", required=True)
    parser.add_argument("--kernel", type=Path, help="exercise active console and screen authorization on a real KVM VM")
    args = parser.parse_args()
    if not os.environ.get("REMU_DATABASE_URL"):
        parser.error("set REMU_DATABASE_URL to a disposable cluster database")
    with tempfile.TemporaryDirectory(prefix="remu-group-admin-cli-") as work:
        root = Path(work)
        controller, web = address(), address()
        token = root / "controller.token"
        token.write_text(uuid.uuid4().hex + "\n")
        token.chmod(0o600)
        database = root / "admin.db"
        web_env = dict(os.environ)
        web_env.pop("REMU_DATABASE_URL", None)
        password = "group-regression-password"
        admin_command = [args.admin, "--db", str(database)]
        subprocess.run([*admin_command, "--username", "admin", "create-admin"],
                       input=password, text=True, check=True, env=web_env,
                       stdout=subprocess.DEVNULL)
        processes = [
            subprocess.Popen([args.remud, "--role", "combined" if args.kernel else "controller", "--listen", controller,
                              "--cluster", "group-cli-" + uuid.uuid4().hex[:12],
                              "--snapshots", str(root), "--token-file", str(token),
                              "--ingress-bind", "127.0.0.1"] +
                             (["--node-listen", address(), "--node-name", "group-cli-node"] if args.kernel else [])),
        ]

        def session():
            cookies=http.cookiejar.CookieJar()
            return {"client": request.build_opener(request.HTTPCookieProcessor(cookies)), "cookies":cookies,
                    "csrf": ""}

        def call(user, method, path, body=None, status=200, group=None, visibility=None):
            headers = {"X-CSRF-Token": user["csrf"]}
            if group:
                headers["X-Remu-Group"] = group
                headers["X-Remu-Group-Mode"] = "true"
            if visibility:
                headers["X-Remu-Visibility"] = visibility
            if body is not None:
                headers["Content-Type"] = "application/json"
            req = request.Request("http://" + web + "/api/" + path, method=method, headers=headers,
                                  data=json.dumps(body).encode() if body is not None else None)
            try:
                response = user["client"].open(req, timeout=15)
            except error.HTTPError as exc:
                response = exc
            with response:
                raw = response.read()
                assert response.status in (status if isinstance(status,tuple) else (status,)), (method, path, response.status, raw)
                return json.loads(raw) if raw else None

        def login(username):
            user = session()
            data = call(user, "POST", "auth/login", {"username":username,"password":password})
            user["csrf"] = data["csrf"]
            return user, data["user"]

        def cli(token_path, *command, success=True):
            result = subprocess.run([args.remu, "--user-api", "--api-url", "http://" + web,
                                     "--token-file", str(token_path), *command],
                                    capture_output=True, text=True, timeout=30)
            assert (result.returncode == 0) == success, (command, result.stdout, result.stderr)
            return json.loads(result.stdout) if success else result.stderr

        def personal(user, name):
            created = call(user, "POST", "auth/tokens", {"name":name,"days":1}, status=201)
            path = root / (name + ".token")
            path.write_text(created["token"] + "\n")
            path.chmod(0o600)
            return path

        def websocket(user, vm, stream):
            host, port=web.split(":")
            connection=socket.create_connection((host,int(port)),timeout=5)
            cookie="; ".join(f"{item.name}={item.value}" for item in user["cookies"])
            key=base64.b64encode(os.urandom(16)).decode()
            connection.sendall((f"GET /api/remu/vms/{vm}/{stream}/ws HTTP/1.1\r\nHost: {web}\r\n"
                                f"Origin: http://{web}\r\nCookie: {cookie}\r\n"
                                f"Upgrade: websocket\r\nConnection: Upgrade\r\n"
                                f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n").encode())
            reply=b""
            while b"\r\n\r\n" not in reply:
                packet=connection.recv(4096)
                assert packet,reply
                reply+=packet
            assert reply.startswith(b"HTTP/1.1 101"),reply[:250]
            connection.settimeout(.1)
            return connection

        def closed(connections):
            deadline=time.monotonic()+5
            pending=list(connections)
            try:
                while pending and time.monotonic()<deadline:
                    for connection in pending[:]:
                        try:
                            if not connection.recv(1<<20):
                                pending.remove(connection)
                        except socket.timeout:
                            pass
                        except ConnectionResetError:
                            pending.remove(connection)
                assert not pending, "VM WebSocket remained connected after permission revocation"
            finally:
                for connection in connections:
                    connection.close()

        try:
            def controller_ready():
                req=request.Request("http://"+controller+"/v1/cluster/status",headers={"Authorization":"Bearer "+token.read_text().strip()})
                with request.urlopen(req, timeout=2) as response:
                    return response.status==200
            wait(controller_ready,"controller unavailable")
            processes.append(subprocess.Popen([*admin_command, "--listen", web, "--remu-url", "http://" + controller,
                              "--token-file", str(token), "--secure-cookie=false", "--web-dir", str(Path(__file__).resolve().parents[1] / "admin-ui/web/dist")], env=web_env))
            wait(lambda: call(session(), "GET", "auth/me", status=401) is not None, "web API unavailable")
            admin, _ = login("admin")
            wait(lambda:call(admin,"GET","groups") is not None,"controller API unavailable")
            for name in ("alice", "bob", "manager"):
                call(admin,"POST","users",{"username":name,"display_name":name,
                                          "role":"viewer","password":password},status=201)
            alice, owner = login("alice")
            bob, recipient = login("bob")
            manager, manager_user = login("manager")
            limit = {"cpus":2,"memory_mib":2048,"disk_bytes":(2 if args.kernel else 1)<<30,"vms":1}
            a = call(admin,"POST","groups",{"name":"A","limits":limit},status=201)["id"]
            b = call(admin,"POST","groups",{"name":"B","limits":limit},status=201)["id"]
            for gid, principal, role in [(a,owner["principal"],"member"),
                                         (a,manager_user["principal"],"group_admin"),
                                         (b,recipient["principal"],"member")]:
                call(admin,"PUT",f"groups/{gid}/members/{principal}",{"role":role},status=204)
            assert call(manager,"GET","auth/me")["groups"] == [{"id":a,"name":"A","role":"group_admin"}]
            assert call(admin,"GET","auth/me")["global_admin"]
            empty=call(admin,"POST","groups",{"name":"Infrastructure","limits":limit},status=201)["id"]
            call(admin,"POST","resources/network/default/adopt",{"group_id":a,"owner_id":owner["principal"]},status=204)
            call(admin,"POST","resources/transfer",{"resource_ids":[{"kind":"network","id":"default"}],
                 "target_group_id":empty,"target_owner_id":"system"},status=204)
            alice_token = personal(alice,"alice-cli")
            bob_token = personal(bob,"bob-cli")
            cli(alice_token,"network","create","--cidr","10.81.0.0/24","missing-group",success=False)
            created = cli(alice_token,"--group",a,"--visibility","public","network","create","--cidr","10.82.0.0/24","cli-lan")
            key = created["name"]
            assert created["group_id"] == a and created["display_name"] == "cli-lan"
            call(manager,"PUT",f"resources/network/{key}/shares/{b}",{"permission":"view"},status=204)
            browser = call(bob,"GET",f"remu/networks/{key}")
            command = cli(bob_token,"--group",b,"network","show",key)
            assert command["permissions"] == browser["permissions"] and "cidr" not in command
            assert cli(bob_token,"--group",b,"network","list")[0]["name"] == key
            call(bob,"DELETE",f"remu/networks/{key}",status=403)
            call(alice,"PUT",f"resources/network/{key}/shares/{b}",{"permission":"use"},status=204)
            assert cli(bob_token,"--group",b,"network","show",key)["cidr"] == "10.82.0.0/24"
            if args.kernel:
                wait(lambda:any(node["state"]=="ready" for node in call(admin,"GET","remu/nodes")),"combined node unavailable")
                kernel=call(admin,"POST","resources/artifacts",{"name":"kernel","node":"group-cli-node",
                    "path":str(args.kernel.resolve()),"size_bytes":args.kernel.stat().st_size,"group_id":a,
                    "owner_id":owner["principal"]},status=201)
                vm=call(alice,"POST","remu/vms",{"name":"websocket-vm","boot":{
                    "kernel":kernel["path"],"disk":str(root/"ws.raw"),"create_disk_gib":1,
                    "firmware":"uefi","cpus":1,"memory_mib":256,"graphics":True,
                    "disk_controller":"virtio-blk","no_network":True,"append":"panic=0 console=ttyS0"}},
                    status=202,group=a,visibility="group")["id"]
                wait(lambda:call(alice,"GET",f"remu/vms/{vm}")["state"]=="running","WebSocket test VM unavailable")
                share_path=f"resources/vm/{vm}/shares/{b}"
                call(alice,"PUT",share_path,{"permission":"use"},status=204)
                streams=[websocket(bob,vm,kind) for kind in ("console","screen")]
                call(alice,"PUT",share_path,{"permission":"view"},status=204)
                closed(streams)
                call(alice,"PUT",share_path,{"permission":"use"},status=204)
                owner_stream=[websocket(alice,vm,"console")]
            call(admin,"DELETE",f"groups/{a}/members/{owner['principal']}",status=204)
            if args.kernel:
                closed(owner_stream)
            cli(alice_token,"network","show",key,success=False)
            assert call(bob,"GET","catalog/resources")[0]["name"]=="cli-lan"
            call(admin,"PATCH",f"users/{owner['id']}",{"display_name":"alice","role":"viewer","active":False},status=204)
            cli(alice_token,"group","list",success=False)
            call(alice,"GET","auth/me",status=401)
            assert call(bob,"GET","catalog/resources")[0]["name"]=="cli-lan"
            if args.kernel:
                streams=[websocket(bob,vm,kind) for kind in ("console","screen")]
                call(admin,"PATCH",f"users/{recipient['id']}",{"display_name":"bob","role":"viewer","active":False},status=204)
                closed(streams)
                cli(bob_token,"group","list",success=False)
                call(admin,"POST",f"remu/vms/{vm}/stop",{},status=(200,202))
                wait(lambda:call(admin,"GET",f"remu/vms/{vm}")["state"] in ("stopped","failed"),"VM stop failed")
                call(admin,"DELETE",f"remu/vms/{vm}?delete_root_volume=true",status=204)
                call(admin,"DELETE",f"resources/artifacts/{kernel['id']}",status=204)
                print("PASS real console and screen connections close on use revocation, membership removal and account disable")
            call(manager,"DELETE",f"remu/networks/{key}",status=204)
            print("PASS browser session/CLI group permissions, view-only JSON, membership removal, account disable and retained publication")
        finally:
            for process in reversed(processes):
                process.terminate()
                try:
                    process.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()


if __name__ == "__main__":
    main()
