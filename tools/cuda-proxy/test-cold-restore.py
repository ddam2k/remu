#!/usr/bin/env python3
"""Resume an already captured full CUDA VM snapshot without retaking it."""
import argparse
import json
import os
from pathlib import Path
import socket
import subprocess
import time
import urllib.error
import urllib.request


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--remud", type=Path, required=True)
    parser.add_argument("--cuda-sdk", type=Path, required=True)
    parser.add_argument("--driver", default="/usr/lib/wsl/lib/libcuda.so.1")
    args = parser.parse_args()
    snapshot = args.snapshot.resolve()
    root = snapshot.parent
    manifest = json.loads((snapshot / "manifest.json").read_text())
    catalog = json.loads((snapshot / "catalog.json").read_text())
    assert catalog["state"] == "complete" and manifest["boot"]["dxg_proxy"]
    assert (snapshot / "cuda.raw").is_file()
    vm_id = catalog["vm_id"]
    native = args.cuda_sdk.resolve() / "lib"
    worker = Path(__file__).resolve().parent / "remu-cuda-worker-compat"
    env = dict(os.environ, REMU_EXPERIMENTAL_DXG_PROXY="1", REMU_CUDA_COLD_SNAPSHOT="1",
               REMU_CUDA_DRIVER=args.driver, REMU_CUDA_PROXY_WORKER=str(worker),
               REMU_CUDART_LIBRARY=str(native / "libcudart.so.13"),
               REMU_CUBLAS_LIBRARY=str(native / "libcublas.so.13"))
    env.pop("REMU_CUDA_PROXY_SOCKET", None)
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]

    with (root.parent / "restore-attempt.log").open("a") as log:
        daemon = subprocess.Popen([str(args.remud), "--role", "node", "--listen", f"127.0.0.1:{port}",
                                   "--snapshots", str(root)], env=env, stderr=log)
        try:
            def request(path, data=None, headers=None):
                h = {"Authorization": "Bearer " + (root / "api.token").read_text().strip(),
                     "Content-Type": "application/json"}
                h.update(headers or {})
                body = data if isinstance(data, bytes) else None if data is None else json.dumps(data).encode()
                with urllib.request.urlopen(urllib.request.Request(f"http://127.0.0.1:{port}{path}", body, h), timeout=15) as response:
                    return response.read()

            def wait_for(predicate, timeout=600):
                deadline = time.monotonic() + timeout
                while time.monotonic() < deadline:
                    if daemon.poll() is not None:
                        raise RuntimeError("restore daemon exited")
                    result = predicate()
                    if result:
                        return result
                    time.sleep(0.25)
                raise RuntimeError("restore test timed out")

            def resources():
                try:
                    return json.loads(request("/v1/node/resources"))
                except (OSError, urllib.error.URLError):
                    return None

            node = wait_for(resources, 30)
            request("/v1/vms", {"name": catalog["vm_name"], "boot": manifest["boot"],
                                  "network": manifest["network"], "snapshot_id": snapshot.name},
                    {"x-remu-vm-id": vm_id, "x-remu-node-instance": node["instance"]})

            def running():
                state = json.loads(request(f"/v1/vms/{vm_id}"))
                if state["state"] == "failed":
                    raise RuntimeError(state)
                return state["state"] == "running"

            wait_for(running)
            request(f"/v1/vms/{vm_id}/console", b"resume\n")

            def finished():
                console = request(f"/v1/vms/{vm_id}/console?offset=0").decode(errors="replace")
                (root.parent / f"{vm_id}-restored.log").write_text(console)
                state = json.loads(request(f"/v1/vms/{vm_id}"))
                if state["state"] == "failed":
                    raise RuntimeError(state)
                return console if state["state"] == "stopped" else None

            console = wait_for(finished, 300)
            assert "PYTORCH_COLD_EXIT=0" in console, console[-6000:]
            assert "PASS: PyTorch CUDA computation resumed after stopped VM restore" in console
            assert "CUDA_COLD_READY" not in console, "PyTorch was restarted instead of restored"
            print(console, flush=True)
            print("PASS: original PyTorch computation resumed from saved VM snapshot", flush=True)
        finally:
            daemon.terminate()
            try:
                daemon.wait(timeout=15)
            except subprocess.TimeoutExpired:
                daemon.kill()
                daemon.wait()


if __name__ == "__main__":
    main()
