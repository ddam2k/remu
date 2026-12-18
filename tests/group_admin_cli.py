#!/usr/bin/env python3
"""Exercise the real management HTTP server, session cookies and personal CLI credentials."""
import argparse
import http.cookiejar
import json
import os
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
            subprocess.Popen([args.remud, "--role", "controller", "--listen", controller,
                              "--cluster", "group-cli-" + uuid.uuid4().hex[:12],
                              "--snapshots", str(root), "--token-file", str(token),
                              "--ingress-bind", "127.0.0.1"]),
        ]

        def session():
            return {"client": request.build_opener(request.HTTPCookieProcessor(http.cookiejar.CookieJar())),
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
                assert response.status == status, (method, path, response.status, raw)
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
            limit = {"cpus":2,"memory_mib":2048,"disk_bytes":1<<30,"vms":1}
            a = call(admin,"POST","groups",{"name":"A","limits":limit},status=201)["id"]
            b = call(admin,"POST","groups",{"name":"B","limits":limit},status=201)["id"]
            for gid, principal, role in [(a,owner["principal"],"member"),
                                         (a,manager_user["principal"],"group_admin"),
                                         (b,recipient["principal"],"member")]:
                call(admin,"PUT",f"groups/{gid}/members/{principal}",{"role":role},status=204)
            assert call(manager,"GET","auth/me")["groups"] == [{"id":a,"name":"A","role":"group_admin"}]
            assert call(admin,"GET","auth/me")["global_admin"]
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
            call(admin,"DELETE",f"groups/{a}/members/{owner['principal']}",status=204)
            cli(alice_token,"network","show",key,success=False)
            assert call(bob,"GET","catalog/resources")[0]["name"]=="cli-lan"
            call(admin,"PATCH",f"users/{owner['id']}",{"display_name":"alice","role":"viewer","active":False},status=204)
            cli(alice_token,"group","list",success=False)
            call(alice,"GET","auth/me",status=401)
            assert call(bob,"GET","catalog/resources")[0]["name"]=="cli-lan"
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
