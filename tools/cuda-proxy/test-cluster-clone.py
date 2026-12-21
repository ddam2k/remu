#!/usr/bin/env python3
"""Exercise CUDA memory clones through an isolated cluster and management API."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import http.cookiejar
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
import uuid


def address():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return f"127.0.0.1:{sock.getsockname()[1]}"


def wait_for(predicate, timeout=180):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.25)
    raise RuntimeError("cluster clone test timed out")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("snapshot", "remud", "cuda-sdk"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--admin", type=Path, help="optional management server executable")
    parser.add_argument("--web-dir", type=Path)
    args = parser.parse_args()
    assert bool(args.admin) == bool(args.web_dir)
    work = Path(tempfile.mkdtemp(prefix="remu-cuda-cluster-clone-", dir="/var/tmp"))
    print(f"Logs: {work}", flush=True)
    source = args.snapshot.resolve()
    state = work / "node"
    snapshot = state / source.name
    snapshot.mkdir(parents=True)
    for name in ("ram.raw", "disk.raw", "cuda.raw", "video.raw"):
        if (source / name).is_file():
            os.link(source / name, snapshot / name)
    for name in ("manifest.json", "catalog.json"):
        shutil.copy2(source / name, snapshot / name)
    token_path = state / "controller.token"
    token_path.write_text(uuid.uuid4().hex + "\n")
    token_path.chmod(0o600)
    db = "remu-cuda-clone-" + uuid.uuid4().hex[:12]
    password = uuid.uuid4().hex
    env = dict(os.environ, REMU_CUDA_DRIVER="/usr/lib/wsl/lib/libcuda.so.1",
               REMU_CUDA_PROXY_WORKER=str(Path(__file__).resolve().parent / "remu-cuda-worker-compat"),
               REMU_EXPERIMENTAL_DXG_PROXY="1", REMU_CUDA_COLD_SNAPSHOT="1",
               REMU_CUDART_LIBRARY=str(args.cuda_sdk / "lib/libcudart.so.13"),
               REMU_CUBLAS_LIBRARY=str(args.cuda_sdk / "lib/libcublas.so.13"))
    env.pop("REMU_CUDA_PROXY_SOCKET", None)
    processes = []
    logs = []
    controller, node = address(), address()

    def launch(name, command, environment):
        log = (work / (name + ".log")).open("w")
        logs.append(log)
        process = subprocess.Popen(command, env=environment, stdout=log, stderr=log)
        processes.append(process)
        return process

    def controller_request(path, body=None, extra=None, method=None):
        headers = {"Authorization": "Bearer " + token_path.read_text().strip(), "Content-Type": "application/json"}
        headers.update(extra or {})
        data = body if isinstance(body, bytes) else None if body is None else json.dumps(body).encode()
        req = urllib.request.Request("http://" + controller + "/v1/" + path, data, headers, method=method)
        with urllib.request.urlopen(req, timeout=300) as response:
            return response.read()

    try:
        subprocess.run(["docker", "run", "--rm", "-d", "--name", db, "-p", "127.0.0.1::5432",
                        "-e", "POSTGRES_PASSWORD=" + password, "postgres:16-alpine"], check=True, stdout=subprocess.DEVNULL)
        wait_for(lambda: subprocess.run(["docker", "exec", db, "pg_isready", "-h", "127.0.0.1", "-U", "postgres"],
                                        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0, 60)
        db_addr = subprocess.check_output(["docker", "port", db, "5432/tcp"], text=True).strip()
        env["REMU_DATABASE_URL"] = f"postgresql://postgres:{password}@{db_addr}/postgres"
        daemon = launch("remud", [str(args.remud), "--role", "combined", "--listen", controller,
                                    "--node-listen", node, "--node-name", "cuda-clone-node", "--cluster", db,
                                    "--snapshots", str(state), "--token-file", str(token_path), "--ingress-bind", "127.0.0.1"], env)

        def node_ready():
            try:
                return next((n for n in json.loads(controller_request("nodes")) if n["name"] == "cuda-clone-node"
                             and n["state"] == "ready" and n.get("dxg_proxy_available")), None)
            except OSError:
                return None
        wait_for(node_ready, 90)
        listed = next(s for s in json.loads(controller_request("snapshots")) if s["id"] == snapshot.name)
        assert listed["cuda_memory_clone_available"], listed
        print("PASS: controller exposes CUDA memory clone capability", flush=True)

        if args.admin:
            admin_env = dict(env)
            admin_env.pop("REMU_DATABASE_URL", None)
            admin_db = work / "admin.db"
            admin_password = uuid.uuid4().hex
            subprocess.run([str(args.admin), "--db", str(admin_db), "--username", "admin", "create-admin"],
                           input=admin_password, text=True, check=True, env=admin_env, stdout=subprocess.DEVNULL)
            web = address()
            launch("admin", [str(args.admin), "--listen", web, "--remu-url", "http://" + controller,
                             "--token-file", str(token_path), "--db", str(admin_db), "--web-dir", str(args.web_dir),
                             "--secure-cookie=false"], admin_env)
            cookies = http.cookiejar.CookieJar()
            opener = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(cookies))
            csrf = ""

            def admin_request(path, body=None, extra=None, method=None):
                headers = {"X-CSRF-Token": csrf, "Content-Type": "application/json"}
                headers.update(extra or {})
                data = body if isinstance(body, bytes) else None if body is None else json.dumps(body).encode()
                request = urllib.request.Request("http://" + web + "/api/" + path, data, headers, method=method)
                try:
                    with opener.open(request, timeout=300) as response:
                        return response.read()
                except urllib.error.HTTPError as error:
                    raise RuntimeError(f"management request {path} failed ({error.code}): {error.read().decode(errors='replace')}") from error

            def login():
                try:
                    return json.loads(admin_request("auth/login", {"username": "admin", "password": admin_password}))
                except OSError:
                    return None
            csrf = wait_for(login, 30)["csrf"]
            listed = next(s for s in json.loads(admin_request("remu/snapshots")) if s["id"] == snapshot.name)
            assert listed["cuda_memory_clone_available"], listed
            print("PASS: management API exposes CUDA memory clone capability", flush=True)

        def create(number):
            request = {"name": f"cuda-memory-clone-{number}", "snapshot_template_id": snapshot.name,
                       "snapshot_memory_clone": True, "source_node": "cuda-clone-node"}
            headers = {"X-Remu-Target-Node": "cuda-clone-node", "Idempotency-Key": f"clone-{number}"}
            if args.admin:
                result = json.loads(admin_request("remu/vms", request, headers))
                repeated = json.loads(admin_request("remu/vms", request, headers))
            else:
                result = json.loads(controller_request("vms", request, headers))
                repeated = json.loads(controller_request("vms", request, headers))
            assert result["id"] == repeated["id"], "idempotency conflict"
            return result["id"]

        # The admin opener shares its session cookie jar, and each request
        # receives a separate idempotency key as the UI does for batch creation.
        with ThreadPoolExecutor(max_workers=2) as executor:
            vms = list(executor.map(create, (1, 2)))
        assert len(set(vms)) == 2
        print("PASS: two clone VM create requests from one snapshot, including idempotent retries", vms, flush=True)

        def running():
            statuses = [json.loads(controller_request(f"vms/{vm}")) for vm in vms]
            for status in statuses:
                if status["state"] == "failed":
                    raise RuntimeError(status)
            return all(s["state"] == "running" for s in statuses)
        wait_for(running, 600)
        for vm, marker in zip(vms, (17, 29)):
            controller_request(f"vms/{vm}/console", f"resume {marker}\n".encode())

        def console(vm):
            text = controller_request(f"vms/{vm}/console?offset=0").decode(errors="replace")
            (work / (vm + ".log")).write_text(text)
            return text

        def ready():
            logs = [console(vm) for vm in vms]
            return logs if all("CUDA_CLONE_ISOLATION_READY" in log for log in logs) else None
        barriers = wait_for(ready, 120)
        lines = [next(line for line in log.splitlines() if "CUDA_CLONE_ISOLATION_READY" in line) for log in barriers]
        assert lines[0].split("pointer=")[1] == lines[1].split("pointer=")[1], lines
        print("\n".join(lines), flush=True)
        for vm in vms:
            controller_request(f"vms/{vm}/console", b"verify\n")
        wait_for(lambda: all(json.loads(controller_request(f"vms/{vm}"))["state"] == "stopped" for vm in vms), 300)
        for vm, marker in zip(vms, (17, 29)):
            text = console(vm)
            assert "PYTORCH_COLD_EXIT=0" in text, text[-3000:]
            assert f"marker={marker}" in next(line for line in text.splitlines() if "PASS: independent GPU memory" in line)
        print("PASS: controller-created CUDA clones ran PyTorch independently at identical GPU addresses", flush=True)
        for vm in vms:
            controller_request(f"vms/{vm}?delete_root_volume=true", method="DELETE")
        wait_for(lambda: not json.loads(controller_request("vms")), 120)
        print("PASS: test clone records and root volumes cleaned via controller", flush=True)
    finally:
        for process in reversed(processes):
            process.terminate()
            try:
                process.wait(timeout=15)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
        for log in logs:
            log.close()
        subprocess.run(["docker", "stop", db], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


if __name__ == "__main__":
    main()
