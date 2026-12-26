#!/usr/bin/env python3
"""Exercise a disposable remud node, or its controller with --combined."""

import argparse
import fcntl
import gzip
import hashlib
from http.cookiejar import CookieJar
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import struct
import tempfile
import time
from urllib.error import HTTPError, URLError
from urllib.parse import urlencode
from urllib.request import HTTPCookieProcessor, Request, build_opener, urlopen


def address():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return f"127.0.0.1:{sock.getsockname()[1]}"


def exercise(http, name, number, folder=""):
    base = f"{name}/"
    query = urlencode({"volume": number, "path": folder.rstrip("/")})
    filename = "한글 + #&.bin"
    file = base + "file?" + urlencode({"volume": number, "path": folder + filename})
    listing = base + "files?" + query
    data = bytes(range(256)) * 10003
    http("PUT", file, 201, data)
    http("PUT", file, 409, b"must not overwrite")
    items = http("GET", listing)
    item = next(item for item in items if item["name"] == filename)
    assert item["regular"] and item["size_bytes"] == len(data), item
    assert http("GET", file) == data
    edit = file + "&version=" + item["version"]
    original, tag = http("GET", edit)
    assert original == data and tag == '"' + hashlib.sha256(data).hexdigest() + '"'
    http("GET", file + "&version=stale", 409)
    http("PUT", edit, 400, b"missing tag")
    http("PUT", edit, 409, b"conflict", **{"If-Match": '"' + "0" * 64 + '"'})
    assert http("GET", file) == original
    changed = data[:11] + b"\xff" + data[12:]
    http("PUT", edit, 204, changed, **{"If-Match": tag})
    assert http("GET", file) == changed
    http("PUT", edit, 409, b"stale", **{"If-Match": tag})
    item = next(i for i in http("GET", listing) if i["name"] == filename)
    edit = file + "&version=" + item["version"]
    content, tag = http("GET", edit)
    assert content == changed
    text = "kernel /boot/vmlinuz\r\ninitrd /boot/한글.img\r\n".encode()
    http("PUT", edit, 204, text, **{"If-Match": tag})
    assert http("GET", file) == text
    item = next(i for i in http("GET", listing) if i["name"] == filename)
    http("DELETE", file + "&version=stale", 409)
    http("DELETE", file + "&version=" + item["version"], 204)
    assert not any(item["name"] == filename for item in http("GET", listing))
    http("PUT", file, 201, b"")
    assert http("GET", file) == b""
    print(f"PASS {name} volume {number} round trip, binary and text edits, conflicts and deletion")


def initrd_fixture():
    def archive(paths):
        return subprocess.check_output(["cpio", "-o", "-H", "newc", "--quiet"],
                                       input="\n".join(paths).encode() + b"\n", cwd=fixture)

    with tempfile.TemporaryDirectory() as fixture:
        root = Path(fixture)
        (root / "init").write_bytes(b"#!/bin/sh\necho test\n")
        (root / "init").chmod(0o755)
        (root / "link").symlink_to("init")
        (root / "early").write_bytes(b"early")
        prefix = archive(["early"])
        image = prefix + gzip.compress(archive(["init", "link"]))
    return prefix, image


def exercise_initrd(http, name):
    prefix, image = initrd_fixture()
    filename = "initrd-" + os.urandom(6).hex() + ".img"
    path = f"{name}/file?volume=0&path={filename}"
    http("PUT", path, 201, image)
    item = next(i for i in http("GET", f"{name}/files?volume=0") if i["name"] == filename)
    versioned = path + "&version=" + item["version"] + "&initrd="
    listing, tag = http("GET", versioned + "list")
    assert listing["formats"] == ["Cpio", "Gzip"]
    init = next(i for i in listing["entries"] if i["path"] == "init")
    assert init["mode"] == "0755" and init["editable"]
    assert http("GET", versioned + str(init["id"])) == (b"#!/bin/sh\necho test\n", tag)
    new = b"#!/bin/sh\necho changed\n"
    patch = struct.pack(">II", init["id"], len(new)) + new
    http("PUT", versioned + "edit", 409, patch, **{"If-Match": '"' + "0" * 64 + '"'})
    http("PUT", versioned + "edit", 409, patch[:-1], **{"If-Match": tag})
    assert http("GET", path) == image
    http("PUT", versioned + "edit", 204, patch, **{"If-Match": tag})
    saved = http("GET", path)
    assert saved.startswith(prefix)
    contents = gzip.decompress(saved[len(prefix):])
    assert subprocess.check_output(["cpio", "-i", "--to-stdout", "--quiet", "init"], input=contents) == new
    assert b"link -> init" in subprocess.check_output(["cpio", "-itv", "--quiet"], input=contents)
    print(f"PASS {name} initrd listing, edit, conflict and external cpio verification")


def raw_initrd(http, headers):
    prefix, image = initrd_fixture()
    item = http("POST", "archive/upload/initrd", 201, image, **headers)
    path = item["name"] + "/boot"
    listing, tag = http("GET", path + "?initrd=list", **headers)
    assert tag == '"' + hashlib.sha256(image).hexdigest() + '"'
    assert listing["formats"] == ["Cpio", "Gzip"]
    init = next(i for i in listing["entries"] if i["path"] == "init")
    entry = path + "?initrd=" + str(init["id"])
    assert http("GET", entry, **headers) == (b"#!/bin/sh\necho test\n", tag)
    new = b"#!/bin/sh\necho edited initrd\n"
    patch = struct.pack(">II", init["id"], len(new)) + new
    save = path + "?initrd=edit"
    http("PUT", save, 400, patch, **headers)
    http("PUT", save, 400, patch[:-1], **headers, **{"If-Match": tag})
    assert http("GET", path, **headers) == image
    result = http("PUT", save, 200, patch, **headers, **{"If-Match": tag})
    assert not result["copy"] and result["path"] != item["path"] and result["name"] == item["name"]
    saved = http("GET", path, **headers)
    assert saved.startswith(prefix) and len(saved) == result["size_bytes"]
    contents = gzip.decompress(saved[len(prefix):])
    assert subprocess.check_output(["cpio", "-i", "--to-stdout", "--quiet", "init"], input=contents) == new
    assert b"link -> init" in subprocess.check_output(["cpio", "-itv", "--quiet"], input=contents)
    assert http("GET", entry, **headers) == (new, '"' + hashlib.sha256(saved).hexdigest() + '"')
    http("PUT", save, 409, patch, **headers, **{"If-Match": tag})
    assert next(i for i in http("GET", "", **headers) if i["name"] == item["name"])["path"] == result["path"]
    http("DELETE", path, 204, **headers)
    print("PASS RAW initrd edit, repack, stale ETag and registration update")


def raw_uploads(http, headers=None):
    headers = headers or {}
    kernel = bytes(0x202) + b"HdrS"
    initrd = gzip.compress(b"070701")
    disk = b"\0" * 1024
    values = [("disk", disk, "RAW"), ("kernel", kernel, "bzImage"), ("initrd", initrd, "gzip")]
    created = []
    for kind, data, fmt in values:
        item = http("POST", f"sample-{kind}/upload/{kind}", 201, data, **headers)
        assert item["kind"] == kind and item["format"] == fmt, item
        created.append(item)
        if kind != "disk":
            assert http("GET", item["name"] + "/boot", **headers) == data
        if kind == "kernel":
            http("GET", item["name"] + "/boot?initrd=list", 400, **headers)
    items = http("GET", "", **headers)
    assert {i["name"] for i in created} <= {i["name"] for i in items}, items
    http("POST", "wrong/upload/disk", 400, b"invalid", **headers)
    http("POST", "wrong/upload/kernel", 400, initrd, **headers)
    http("POST", "duplicate/upload/kernel", 409, kernel, **headers)
    for item in created:
        suffix = "" if item["kind"] == "disk" else "/boot"
        http("DELETE", item["name"] + suffix, 204, **headers)
    print("PASS unified RAW disk, kernel and initrd uploads, downloads and removal")
    if shutil.which("cpio"):
        raw_initrd(http, headers)


def admin_test(binary, root, controller, test_rbd):
    """Repeat through the Go gateway with a disposable session and CSRF token."""
    env = os.environ.copy()
    env.pop("REMU_DATABASE_URL", None)
    listen = address()
    command = [binary, "--db", root / "test.db", "--token-file", root / "api.token",
               "--listen", listen, "--web-dir", "admin-ui/web/dist", "--secure-cookie=false",
               "--remu-url", "http://" + controller]
    password = os.urandom(24).hex()
    subprocess.run(command + ["--username", "tester", "create-admin"], env=env, check=True,
                   input=password.encode())
    admin = subprocess.Popen(command, env=env)
    try:
        client = build_opener(HTTPCookieProcessor(CookieJar()))
        login = Request(f"http://{listen}/api/auth/login", headers={"Content-Type": "application/json"},
                        data=json.dumps({"username": "tester", "password": password}).encode())
        for _ in range(50):
            try:
                with client.open(login, timeout=5) as response:
                    csrf = json.load(response)["csrf"]
                break
            except URLError:
                if admin.poll() is not None:
                    raise RuntimeError("admin exited")
                time.sleep(0.2)
        else:
            raise RuntimeError("admin unavailable")

        def http(method, path, status=200, data=None, storage="raw/test-node", **headers):
            url = f"http://{listen}/api/remu/storage/{storage}/{path}".rstrip("/")
            req = Request(url, method=method, data=data, headers={
                "Content-Type": "application/octet-stream", "X-CSRF-Token": csrf, **headers})
            return read_response(client.open, req, status)

        assert http("GET", "linux/volumes")[0]["number"] == 0
        raw_uploads(http)
        exercise(http, "linux", 0, "docs/")
        if shutil.which("cpio"):
            exercise_initrd(http, "linux")
        print("PASS admin session, Go proxy, controller and node")
        if test_rbd:
            def rbd_http(*args, **kwargs):
                return http(*args, storage="rbd", **kwargs)

            def rbd(*args):
                run = ["rbd", "--conf", env["REMU_CEPH_CONF"], "--id",
                       env.get("REMU_CEPH_ID", "remu").removeprefix("client.")]
                if "REMU_CEPH_KEYRING" in env:
                    run += ["--keyring", env["REMU_CEPH_KEYRING"]]
                subprocess.run([*run, *args], check=True, timeout=60)

            name = "test-files-" + os.urandom(12).hex()
            image = "remu-vm/" + name
            rbd("import", "--image-feature", "layering,exclusive-lock", root / "volumes/linux.raw", image)
            try:
                assert rbd_http("GET", name + "/volumes")[0]["number"] == 0
                exercise(rbd_http, name, 0)
                if shutil.which("cpio"):
                    exercise_initrd(rbd_http, name)
                rbd("export", image, root / "rbd.raw")
                subprocess.run(["e2fsck", "-fn", root / "rbd.raw"], check=True)
            finally:
                rbd("rm", image)
    finally:
        admin.terminate()
        admin.wait(timeout=10)


def read_response(opener, req, status):
    try:
        response = opener(req, timeout=30)
    except HTTPError as err:
        response = err
    with response:
        body = response.read()
        assert response.status == status, (req.selector, response.status, body[:512])
        if req.get_method() == "GET" and status == 200 and "initrd=" in req.selector:
            return (json.loads(body) if "initrd=list" in req.selector else body), response.headers["ETag"]
        if req.get_method() == "GET" and status == 200 and response.headers.get_content_type() == "application/octet-stream":
            assert response.headers["Content-Disposition"].startswith("attachment")
            assert response.headers["Cache-Control"] == "no-store"
            if "&version=" in req.selector:
                return body, response.headers["ETag"]
            return body
        return json.loads(body) if body else None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--remud", default="target/debug/remud")
    parser.add_argument("--combined", action="store_true", help="requires disposable REMU_DATABASE_URL")
    parser.add_argument("--admin", help="also test the Go server binary with --combined and a built web UI")
    parser.add_argument("--test-rbd", action="store_true",
                        help="create and remove a temporary image in a disposable remu-vm pool")
    args = parser.parse_args()
    if args.admin and not args.combined:
        parser.error("--admin requires --combined")
    if args.combined and not os.environ.get("REMU_DATABASE_URL"):
        parser.error("set REMU_DATABASE_URL")
    if args.test_rbd and not (args.admin and os.environ.get("REMU_CEPH_CONF")):
        parser.error("--test-rbd requires --admin and REMU_CEPH_CONF for a disposable cluster")
    with tempfile.TemporaryDirectory(prefix="remu-volumes-") as tmp:
        root = Path(tmp)
        volumes = root / "volumes"
        volumes.mkdir()
        token = os.urandom(32).hex()
        (root / "api.token").write_text(token)
        (root / "api.token").chmod(0o600)
        listen = address()
        cmd = [args.remud, "--listen", listen, "--snapshots", tmp]
        if args.combined:
            cmd += ["--role", "combined", "--node-name", "test-node", "--node-listen", address(),
                    "--cluster", "test-" + os.urandom(8).hex(), "--ingress-bind", "127.0.0.1"]
            base = f"http://{listen}/v1/storage/raw/test-node/"
        else:
            cmd += ["--role", "node"]
            base = f"http://{listen}/v1/node/storage/raw/"

        def http(method, path, status=200, data=None, **headers):
            headers.setdefault("Authorization", "Bearer " + token)
            req = Request((base + path).rstrip("/"), method=method, data=data, headers=headers)
            return read_response(urlopen, req, status)

        raw = volumes / "linux.raw"
        raw.touch()
        os.truncate(raw, 64 << 20)
        seed = root / "seed"
        (seed / "docs").mkdir(parents=True)
        (seed / "many").mkdir()
        for i in range(300):
            (seed / "many" / str(i)).touch()
        (seed / "link").symlink_to("docs")
        script = seed / "init"
        script.write_bytes(b"#!/bin/sh\necho ok\n")
        script.chmod(0o755)
        subprocess.run(["mkfs.ext4", "-qF", "-d", seed, raw], check=True)
        daemon = subprocess.Popen(cmd)
        try:
            for _ in range(100):
                try:
                    http("GET", "linux/volumes")
                    break
                except (URLError, AssertionError):
                    if daemon.poll() is not None:
                        raise RuntimeError("remud exited")
                    time.sleep(0.2)
            assert http("GET", "linux/volumes")[0]["number"] == 0
            assert len(http("GET", "linux/files?volume=0&path=many")) == 300
            http("GET", "linux/volumes", 401, Authorization="Bearer invalid")
            if args.combined:
                for resource in ["volumes", "files?volume=0", "file?volume=0&path=docs"]:
                    http("GET", "linux/" + resource, 403, **{"X-Remu-Actor": "reader", "X-Remu-Role": "viewer"})
            with raw.open("rb") as locked:
                fcntl.flock(locked, fcntl.LOCK_EX)
                http("GET", "linux/volumes", 409)
                http("PUT", "linux/file?volume=0&path=busy", 409, b"data")
            for path in ("..", "%2Fetc", "a%2F..%2Fb", "a%00", "a%5Cb", "a%2F%2Fb"):
                http("GET", "linux/files?volume=0&path=" + path, 400)
            http("GET", "linux/files?volume=1", 409)
            http("GET", "linux/files?volume=0&path=link", 409)
            http("PUT", "linux/file?volume=0&path=link/x", 409, b"data")
            http("DELETE", "linux/file?volume=0&path=docs&version=0", 409)
            http("PUT", "linux/file?volume=0&path=short", 409, b"bad", **{"X-Remu-Upload-Length": "9"})
            assert not any(i["name"] == "short" for i in http("GET", "linux/files?volume=0"))
            init = next(i for i in http("GET", "linux/files?volume=0") if i["name"] == "init")
            edit = "linux/file?volume=0&path=init&version=" + init["version"]
            original, tag = http("GET", edit)
            http("PUT", edit, 409, b"short", **{"If-Match": tag, "X-Remu-Upload-Length": "3000"})
            assert http("GET", edit) == (original, tag)
            http("PUT", edit, 204, b"#!/bin/sh\necho edited\n", **{"If-Match": tag})
            stat = subprocess.check_output(["debugfs", "-R", "stat /init", raw], text=True)
            assert "0755" in stat and "Inode: " + init["version"].split("-")[0] in stat, stat
            if args.admin:
                admin_test(args.admin, root, listen, args.test_rbd)
            else:
                if args.combined:
                    raw_uploads(http)
                exercise(http, "linux", 0, "docs/")
                if shutil.which("cpio"):
                    exercise_initrd(http, "linux")
            subprocess.run(["e2fsck", "-fn", raw], check=True)
            http("POST", "child/overlay", 201, json.dumps({"source": {"type": "raw", "name": "linux"}}).encode(),
                 **{"Content-Type": "application/json"})
            http("PUT", "linux/file?volume=0&path=protected", 409, b"data")
            exercise(http, "child", 0)
            assert not any(i["name"].endswith(".bin") for i in http("GET", "linux/files?volume=0"))
            partitioned = volumes / "partitioned.raw"
            for label in ("gpt", "dos"):
                with partitioned.open("wb") as disk:
                    disk.truncate(140 << 20)
                table = f"label: {label}\nstart=2048,size=131072\nstart=133120,size=131072\n".encode()
                subprocess.run(["sfdisk", "--quiet", partitioned], input=table, check=True)
                with partitioned.open("r+b") as disk, raw.open("rb") as source:
                    disk.seek(1 << 20)
                    shutil.copyfileobj(source, disk)
                    source.seek(0)
                    shutil.copyfileobj(source, disk)
                assert [v["number"] for v in http("GET", "partitioned/volumes")] == [1, 2]
                exercise(http, "partitioned", 2)
                assert not any(i["name"].endswith(".bin") for i in http("GET", "partitioned/files?volume=1"))
                subprocess.run(["sfdisk", "--verify", partitioned], check=True)
            for fmt, options, check in (
                ("ext2", ["-qF"], ["e2fsck", "-fn"]),
                ("ext3", ["-qF"], ["e2fsck", "-fn"]),
                ("fat", [], ["fsck.fat", "-n"]),
                ("ntfs", ["-QF"], ["ntfsfix", "-n"]),
                ("xfs", ["-qf"], ["xfs_repair", "-n", "-f"]),
            ):
                tool = "mkfs." + fmt
                if not shutil.which(tool):
                    print("SKIP", tool)
                    continue
                path = volumes / (fmt + ".raw")
                path.touch()
                os.truncate(path, 512 << 20)
                subprocess.run([tool, *options, path], check=True)
                exercise(http, fmt, 0)
                if shutil.which(check[0]):
                    subprocess.run([*check, path], check=True)
            if args.combined:
                def group_api(path, payload, method="POST", status=201):
                    req = Request(f"http://{listen}/v1/{path}", method=method, data=json.dumps(payload).encode(),
                                  headers={"Authorization": "Bearer " + token, "Content-Type": "application/json",
                                           "X-Remu-Role": "admin", "X-Remu-Actor": "admin"})
                    return read_response(urlopen, req, status)
                group = group_api("groups", {"name": "boot-test", "limits": {"disk_bytes": 1 << 30}})["id"]
                group_api(f"groups/{group}/members/owner", {"role": "member"}, "PUT", 204)
                owner = {"X-Remu-Actor": "owner", "X-Remu-Role": "user", "X-Remu-Group": group,
                         "X-Remu-View-Group": group}
                raw_uploads(http, owner)
                legacy = root / "old-initrd"
                legacy.write_bytes(gzip.compress(b"old-initrd"))
                registered = group_api("resources/artifacts", {
                    "name": "old-initrd", "node": "test-node", "path": str(legacy),
                    "size_bytes": legacy.stat().st_size, "group_id": group, "owner_id": "owner"
                })
                old = next(i for i in http("GET", "", **owner) if i["name"] == registered["id"])
                assert old["kind"] == "initrd" and old["path"] == registered["path"]
                assert http("GET", old["name"] + "/boot", **owner) == legacy.read_bytes()
                http("DELETE", old["name"] + "/boot", 204, **owner)
                print("PASS existing boot registration in RAW")
                item = http("POST", "private/upload/initrd", 201, gzip.compress(b"private"), **owner)
                other = {"X-Remu-Actor": "outsider", "X-Remu-Role": "user"}
                assert http("GET", "", **other) == []
                http("GET", item["name"] + "/boot", 404, **other)
                http("GET", item["name"] + "/boot?initrd=list", 404, **other)
                http("PUT", item["name"] + "/boot?initrd=edit", 404, b"missing", **other, **{"If-Match": '"test"'})
                http("DELETE", item["name"] + "/boot", 404, **other)
                print("PASS RAW boot file group isolation")
        finally:
            daemon.terminate()
            try:
                daemon.wait(timeout=40)
            except subprocess.TimeoutExpired:
                daemon.kill()
                daemon.wait()
                raise


if __name__ == "__main__":
    main()
