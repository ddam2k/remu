#!/usr/bin/env python3
"""Boot two isolated REMu guests and verify CUDA proxy operations on real GPUs."""
import argparse
import json
import os
from pathlib import Path
import platform
import shutil
import shlex
import socket
import subprocess
import tempfile
import time
import urllib.request
import uuid


def run(*args, **kwargs):
    return subprocess.run(args, check=True, **kwargs)


def prepare(work, args):
    tools = Path(__file__).resolve().parent
    dxg = tools.parent / "dxg-proxy"
    module = work / "module"
    module.mkdir()
    if args.module_file:
        shutil.copy(args.module_file, module / "remu_dxg.ko")
    else:
        for file in ("Makefile", "remu_dxg.c"):
            shutil.copy(dxg / file, module)
        run("make", "-C", str(module), f"KDIR={args.headers}")
    if args.cudnn_sdk:
        run("make", "-C", str(tools), "cudnn", f"CUDA_INCLUDE={args.cuda_sdk / 'include'}",
            f"CUDNN_INCLUDE={args.cudnn_sdk / 'include'}")
    elif args.cuda_sdk:
        run("make", "-C", str(tools), "compat", f"CUDA_INCLUDE={args.cuda_sdk / 'include'}")
    else:
        run("make", "-C", str(tools))
    root = work / "root"
    root.mkdir()
    if args.guest_initrd:
        from gzip import open as gzip_open
        with gzip_open(args.guest_initrd, "rb") as archive:
            run("cpio", "-id", "--quiet", cwd=root, input=archive.read())
    for directory in ("bin", "dev", "proc", "sys", "tmp"):
        (root / directory).mkdir(parents=True, exist_ok=True)
    shutil.copy(args.busybox, root / "bin/busybox")
    shutil.copy(module / "remu_dxg.ko", root)
    shutil.copy(tools / "libcuda.so.1", root)
    run("cc", "-O2", str(dxg / "cuda_probe.c"), "-ldl", "-o", str(root / "cuda-probe"))
    # Only the guest's ordinary Linux libc/loader is required.
    for line in subprocess.check_output(["ldd", str(root / "cuda-probe"), str(root / "libcuda.so.1")], text=True).splitlines():
        for word in line.split():
            if word.startswith("/") and Path(word).is_file():
                target = root / word.lstrip("/")
                target.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy(word, target)
                break
    init = root / "init"
    init.write_text("""#!/bin/busybox sh
/bin/busybox mount -t devtmpfs devtmpfs /dev
/bin/busybox mount -t proc proc /proc
/bin/busybox mount -t sysfs sysfs /sys
/bin/busybox modprobe virtio_mmio 2>/dev/null || true
/bin/busybox insmod /remu_dxg.ko || exit 1
export REMU_CUDA_LIBRARY=/libcuda.so.1
export REMU_CUDA_HOLD_SECONDS=5
# The packed launch form is supported by CUDA 10.2 (Jetson Nano).
REMU_CUDA_PACKED_ARGS=1 /cuda-probe
r=$?
echo CUDA_PROXY_PACKED_EXIT=$r
unset REMU_CUDA_HOLD_SECONDS
/cuda-probe
r=$?
echo CUDA_PROXY_PARAMS_EXIT=$r
/bin/busybox sleep 2
/bin/busybox poweroff -f
""")
    if args.packed_only:
        init.write_text(init.read_text().replace("/cuda-probe\nr=$?\necho CUDA_PROXY_PARAMS_EXIT=$r\n", ""))
    if args.vram_snapshot and not args.pytorch_disk:
        init.write_text(init.read_text().replace("export REMU_CUDA_LIBRARY=", "export REMU_CUDA_SNAPSHOT_PROBE=1\nexport REMU_CUDA_LIBRARY="))
    if args.pytorch_disk:
        (root / "torch").mkdir(exist_ok=True)
        wsl = root / "usr/lib/wsl"
        (wsl / "lib").mkdir(parents=True)
        shutil.copy(tools / ("libcuda-compat.so.1" if args.cuda_sdk else "libcuda.so.1"), wsl / "lib/libcuda.so.1")
        (wsl / "lib/libcuda.so").symlink_to("libcuda.so.1")
        if args.cuda_sdk:
            library = "libremu-cuda-cudnn-compat.so" if args.cudnn_sdk else "libremu-cuda-compat.so"
            shutil.copy(tools / library, wsl / "lib/libremu-cuda-compat.so")
        for name in ("gpu_pytorch.py", "gpu_pytorch_cuda_proxy.py", "gpu_pytorch_cuda_snapshot.py", "gpu_pytorch_cuda_cold_snapshot.py", "gpu_pytorch_cnn.py", "gpu_pytorch_resnet.py", "gpu_pytorch_cudnn_graph.py", "gpu_pytorch_blaslt.py", "gpu_pytorch_transformer.py"):
            shutil.copy(tools.parent.parent / "tests" / name, wsl)
        torch_init = """#!/bin/busybox sh
set -e
bb=/bin/busybox
"$bb" mount -t devtmpfs devtmpfs /dev
"$bb" mount -t proc proc /proc
"$bb" mount -t sysfs sysfs /sys
"$bb" mkdir -p /dev/shm
"$bb" mount -t tmpfs tmpfs /dev/shm
"$bb" modprobe virtio_mmio 2>/dev/null || true
"$bb" modprobe virtio_blk 2>/dev/null || true
"$bb" modprobe crc32c_generic 2>/dev/null || true
"$bb" modprobe ext4 2>/dev/null || true
"$bb" insmod /remu_dxg.ko
"$bb" mount -t ext4 -o ro,noload /dev/vda /torch
"$bb" mount -o bind /usr/lib/wsl /torch/usr/lib/wsl
"$bb" mount -o bind /dev /torch/dev
"$bb" mount -o bind /proc /torch/proc
"$bb" mount -o bind /sys /torch/sys
"$bb" mount -t tmpfs tmpfs /torch/tmp
export LD_LIBRARY_PATH=/usr/lib/wsl/lib PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1 HOME=/tmp OMP_NUM_THREADS=2
set +e
if [ -f /usr/lib/wsl/lib/libremu-cuda-compat.so ]; then
    LD_PRELOAD=/usr/lib/wsl/lib/libremu-cuda-compat.so REMU_CUDA_TRACE_MISSING=1 "$bb" chroot /torch /usr/bin/python3.14 /usr/lib/wsl/gpu_pytorch.py --size 1024
else
    REMU_CUDA_TRACE_MISSING=1 "$bb" chroot /torch /usr/bin/python3.14 /usr/lib/wsl/gpu_pytorch.py --size 1024
fi
echo PYTORCH_NATIVE_EXIT=$?
"""
        if args.native_ops:
            torch_init = torch_init.replace("--size 1024", "--size 1024 --native-ops")
        if args.cnn_training:
            torch_init += """LD_PRELOAD=/usr/lib/wsl/lib/libremu-cuda-compat.so TORCH_CUDNN_V8_API_DISABLED=1 REMU_CUDA_TRACE_MISSING=1 "$bb" chroot /torch /usr/bin/python3.14 /usr/lib/wsl/gpu_pytorch_cnn.py
echo PYTORCH_CNN_EXIT=$?
"""
        if args.resnet_training:
            if os.environ.get("REMU_CUDNN_TRACE"):
                torch_init += "export REMU_CUDNN_TRACE=1\n"
            resnet_options = " --standard" if args.standard_resnet_training else ""
            torch_init += """LD_PRELOAD=/usr/lib/wsl/lib/libremu-cuda-compat.so REMU_CUDA_TRACE_MISSING=1 "$bb" chroot /torch /usr/bin/python3.14 /usr/lib/wsl/gpu_pytorch_resnet.py""" + resnet_options + """
echo PYTORCH_RESNET_EXIT=$?
LD_PRELOAD=/usr/lib/wsl/lib/libremu-cuda-compat.so "$bb" chroot /torch /usr/bin/python3.14 /usr/lib/wsl/gpu_pytorch_cudnn_graph.py
echo PYTORCH_GRAPH_EXIT=$?
"""
        if args.transformer_training:
            torch_init += """LD_PRELOAD=/usr/lib/wsl/lib/libremu-cuda-compat.so REMU_CUDA_TRACE_MISSING=1 "$bb" chroot /torch /usr/bin/python3.14 /usr/lib/wsl/gpu_pytorch_transformer.py
echo PYTORCH_TRANSFORMER_EXIT=$?
"""
        if args.standard_resnet_training or args.transformer_training:
            torch_init += """LD_PRELOAD=/usr/lib/wsl/lib/libremu-cuda-compat.so "$bb" chroot /torch /usr/bin/python3.14 /usr/lib/wsl/gpu_pytorch_blaslt.py
echo PYTORCH_BLASLT_EXIT=$?
"""
        if args.custom_only:
            torch_init = torch_init[:torch_init.index("if [ -f /usr/lib/wsl/lib/libremu-cuda-compat.so ];")]
        if args.vram_snapshot:
            torch_init += """LD_PRELOAD=/usr/lib/wsl/lib/libremu-cuda-compat.so "$bb" chroot /torch /usr/bin/python3.14 /usr/lib/wsl/gpu_pytorch_cuda_snapshot.py
echo PYTORCH_SNAPSHOT_EXIT=$?
"""
        if args.cold_snapshot:
            torch_init += """LD_PRELOAD=/usr/lib/wsl/lib/libremu-cuda-compat.so "$bb" chroot /torch /usr/bin/python3.14 /usr/lib/wsl/gpu_pytorch_cuda_cold_snapshot.py
echo PYTORCH_COLD_EXIT=$?
"""
        if not args.native_only:
            torch_init += """"$bb" chroot /torch /usr/bin/python3.14 /usr/lib/wsl/gpu_pytorch_cuda_proxy.py --library /usr/lib/wsl/lib/libcuda.so.1 --sizes 256 1024
echo PYTORCH_CUSTOM_EXIT=$?
"""
        if args.pytorch_python != "/usr/bin/python3.14":
            torch_init = torch_init.replace("/usr/bin/python3.14", shlex.quote(args.pytorch_python))
        torch_init += """
"$bb" sleep 2
"$bb" poweroff -f
"""
        init.write_text(torch_init)
    init.chmod(0o755)
    archive = work / "initrd.cpio"
    with archive.open("wb") as out:
        listing = subprocess.check_output(["find", ".", "-print0"], cwd=root)
        run("cpio", "--null", "--quiet", "-o", "-H", "newc", cwd=root, input=listing, stdout=out)
    run("gzip", str(archive))
    worker = "remu-cuda-worker-cudnn" if args.cudnn_sdk else "remu-cuda-worker-compat" if args.cuda_sdk else "remu-cuda-worker"
    return tools / worker, str(archive) + ".gz"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("kernel", "busybox", "remud"):
        parser.add_argument("--" + name, required=True, type=Path)
    module = parser.add_mutually_exclusive_group(required=True)
    module.add_argument("--headers", type=Path)
    module.add_argument("--module-file", type=Path, help="prebuilt remu_dxg.ko matching the guest kernel")
    parser.add_argument("--guest-initrd", type=Path, help="gzip cpio containing guest kernel modules")
    parser.add_argument("--packed-only", action="store_true", help="test packed argument launches on CUDA drivers before 12.4")
    parser.add_argument("--custom-only", action="store_true", help="run the explicit PyTorch CUDA proxy operator only")
    parser.add_argument("--memory-mib", type=int, help="VM memory in MiB")
    parser.add_argument("--driver", default="libcuda.so.1")
    parser.add_argument("--pytorch-disk", type=Path, help="ext4 RAW test image with Python and PyTorch")
    parser.add_argument("--pytorch-python", default="/usr/bin/python3.14", help="Python interpreter inside the PyTorch test image")
    parser.add_argument("--work-dir", type=Path, help="create a new test directory beneath this existing directory")
    parser.add_argument("--cuda-sdk", type=Path, help="native CUDA SDK include/ and lib/ directories for Runtime/cuBLAS compatibility")
    parser.add_argument("--cudnn-sdk", type=Path, help="native cuDNN SDK include/ and lib/ directories")
    parser.add_argument("--cnn-training", action="store_true", help="validate cuDNN convolution training against CPU results")
    parser.add_argument("--resnet-training", action="store_true", help="validate ResNet-18 training and BatchNorm with native cuDNN")
    parser.add_argument("--standard-resnet-training", action="store_true", help="train full-width ResNet-18 and verify cuBLASLt")
    parser.add_argument("--transformer-training", action="store_true", help="train a Transformer encoder and verify the cuBLASLt bias epilogue")
    parser.add_argument("--reuse-pytorch-disk", action="store_true", help="use an already disposable RAW test image, mounted read-only inside the VM")
    parser.add_argument("--require-native-pytorch", action="store_true", help="fail if torch.cuda cannot initialize")
    parser.add_argument("--native-only", action="store_true", help="run only the standard torch.cuda test")
    parser.add_argument("--native-ops", action="store_true", help="also test direct CUDA tensor initialization and addition")
    parser.add_argument("--vram-snapshot", action="store_true", help="test live-session VRAM snapshot and restore with PyTorch or the legacy CUDA Driver probe")
    parser.add_argument("--cold-snapshot", action="store_true", help="stop a PyTorch VM, restore its full snapshot, and resume its original CUDA tensors")
    parser.add_argument("--cold-clones", type=int, choices=(1, 2), default=1, help="restore one or two VMs from the captured CUDA snapshot; two VMs test memory isolation at identical GPU addresses")
    args = parser.parse_args()
    if args.standard_resnet_training:
        args.resnet_training = True
    if args.cudnn_sdk and not args.cuda_sdk:
        parser.error("--cudnn-sdk requires --cuda-sdk")
    if (args.cnn_training or args.resnet_training) and (not args.cudnn_sdk or not args.require_native_pytorch or args.vram_snapshot or args.cold_snapshot):
        parser.error("CNN and ResNet training require --cudnn-sdk and --require-native-pytorch without snapshots")
    if args.transformer_training and (not args.cuda_sdk or not args.require_native_pytorch or args.vram_snapshot or args.cold_snapshot):
        parser.error("Transformer training requires --cuda-sdk and --require-native-pytorch without snapshots")
    architecture = platform.machine()
    if architecture == "aarch64" and (args.vram_snapshot or args.cold_snapshot):
        parser.error("ARM64 CUDA proxy does not support VM GPU snapshots")
    if args.custom_only and (not args.pytorch_disk or args.require_native_pytorch or args.native_only or args.native_ops or args.vram_snapshot or args.cold_snapshot):
        parser.error("--custom-only requires --pytorch-disk and excludes native and snapshot tests")
    if args.require_native_pytorch and not args.pytorch_disk:
        parser.error("--require-native-pytorch requires --pytorch-disk")
    if args.native_only and not args.require_native_pytorch:
        parser.error("--native-only requires --require-native-pytorch")
    if args.native_ops and not args.require_native_pytorch:
        parser.error("--native-ops requires --require-native-pytorch")
    if args.vram_snapshot and args.pytorch_disk and (not args.cuda_sdk or not args.require_native_pytorch):
        parser.error("--vram-snapshot with --pytorch-disk requires --cuda-sdk and --require-native-pytorch")
    if args.cold_snapshot and (not args.cuda_sdk or not args.native_only or not args.pytorch_disk):
        parser.error("--cold-snapshot requires --cuda-sdk, --native-only and --pytorch-disk")
    if args.cold_clones != 1 and not args.cold_snapshot:
        parser.error("--cold-clones requires --cold-snapshot")
    if args.reuse_pytorch_disk and not args.pytorch_disk:
        parser.error("--reuse-pytorch-disk requires --pytorch-disk")
    if not args.pytorch_python.startswith("/"):
        parser.error("--pytorch-python must be an absolute guest path")
    work_parent = args.work_dir if args.work_dir else Path("/var/tmp") if args.cold_snapshot else None
    work = Path(tempfile.mkdtemp(prefix="remu-cuda-test-", dir=work_parent))
    print(f"Logs: {work}", flush=True)
    worker, initrd = prepare(work, args)
    torch_disk = None
    if args.pytorch_disk:
        if args.reuse_pytorch_disk:
            torch_disk = args.pytorch_disk.resolve()
        else:
            torch_disk = work / "torch.raw"
            run("cp", "--reflink=auto", "--sparse=always", str(args.pytorch_disk), str(torch_disk))
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    env = dict(os.environ, REMU_CUDA_DRIVER=args.driver,
               REMU_CUDA_PROXY_WORKER=str(worker), REMU_EXPERIMENTAL_DXG_PROXY="1")
    env.pop("REMU_CUDA_PROXY_SOCKET", None)
    if args.cuda_sdk:
        native = args.cuda_sdk.resolve() / "lib"
        if not native.is_dir():
            native = args.cuda_sdk.resolve() / "lib64"
        for runtime, blas, lt in (("libcudart.so.13", "libcublas.so.13", "libcublasLt.so.13"),
                                  ("libcudart.so.10.2", "libcublas.so.10", "libcublasLt.so.10")):
            if (native / runtime).is_file() and (native / blas).is_file():
                env["REMU_CUDART_LIBRARY"] = str(native / runtime)
                env["REMU_CUBLAS_LIBRARY"] = str(native / blas)
                if (native / lt).is_file():
                    env["REMU_CUBLASLT_LIBRARY"] = str(native / lt)
                elif args.standard_resnet_training or args.transformer_training:
                    parser.error("standard ResNet and Transformer training require libcublasLt")
                break
        else:
            parser.error("CUDA SDK must contain matching libcudart and libcublas libraries")
    if args.cudnn_sdk:
        native_dnn = args.cudnn_sdk.resolve() / "lib"
        for library in ("libcudnn.so.9", "libcudnn.so.8"):
            if (native_dnn / library).is_file():
                env["REMU_CUDNN_LIBRARY"] = str(native_dnn / library)
                break
        else:
            parser.error("cuDNN SDK must contain libcudnn.so.8 or libcudnn.so.9")
        env["LD_LIBRARY_PATH"] = str(native_dnn) + ":" + str(native) + ":" + env.get("LD_LIBRARY_PATH", "")
    if args.cold_snapshot:
        env["REMU_CUDA_COLD_SNAPSHOT"] = "1"
    else:
        env.pop("REMU_CUDA_COLD_SNAPSHOT", None)
    with (work / "remud.log").open("w") as remud_log:
        daemon = subprocess.Popen([str(args.remud), "--role", "node", "--listen", f"127.0.0.1:{port}",
                                   "--snapshots", str(work / "node")], env=env, stderr=remud_log)
        try:
            token_path = work / "node/api.token"
            start = time.monotonic()
            while not token_path.exists():
                if time.monotonic() - start > 30 or daemon.poll() is not None:
                    raise RuntimeError("test service startup failed")
                time.sleep(0.1)
            token = token_path.read_text().strip()
            def request(path, body=None, headers=None, method=None, timeout=15):
                h = {"Authorization": "Bearer " + token, "Content-Type": "application/json"}
                h.update(headers or {})
                data = body if isinstance(body, bytes) else None if body is None else json.dumps(body).encode()
                req = urllib.request.Request(f"http://127.0.0.1:{port}" + path, data, h, method=method)
                with urllib.request.urlopen(req, timeout=timeout) as response:
                    return response.read()
            for _ in range(100):
                try:
                    resources = json.loads(request("/v1/node/resources"))
                    break
                except OSError:
                    time.sleep(0.1)
            else:
                raise RuntimeError("test node did not respond")
            assert resources["dxg_proxy_available"], resources
            guests = []
            for number in range(1 if torch_disk else 2):
                vm = "vm-" + uuid.uuid4().hex
                body = {"name": f"cuda-proxy-{number}", "boot": {
                    "architecture": architecture, "kernel": str(args.kernel), "initrd": initrd,
                    "append": "console=ttyS0 rdinit=/init panic=-1", "memory_mib": 2048,
                    "cpus": 2, "dxg_proxy": True, "no_network": True}}
                if torch_disk:
                    body["boot"].update(disk=str(torch_disk), disk_controller="virtio-blk", memory_mib=4096)
                if args.memory_mib:
                    body["boot"]["memory_mib"] = args.memory_mib
                request("/v1/vms", body, {"x-remu-vm-id": vm, "x-remu-node-instance": resources["instance"]})
                guests.append(vm)
            if args.cold_snapshot:
                def poll_until(predicate, timeout=300):
                    deadline = time.monotonic() + timeout
                    while time.monotonic() < deadline:
                        value = predicate()
                        if value:
                            return value
                        time.sleep(0.25)
                    raise RuntimeError("cold snapshot test timed out")

                def console(stage, vm_id=None):
                    vm_id = vm_id or vm
                    log = request(f"/v1/vms/{vm_id}/console?offset=0").decode(errors="replace")
                    (work / f"{vm_id}-{stage}.log").write_text(log)
                    return log

                def ready():
                    log = console("before")
                    state = json.loads(request(f"/v1/vms/{vm}"))
                    if state["state"] in ("stopped", "failed"):
                        raise RuntimeError(log[-5000:])
                    return log if "CUDA_COLD_READY" in log else None

                before = poll_until(ready)
                print(next(line for line in before.splitlines() if "CUDA_COLD_READY" in line), flush=True)
                snapshot = json.loads(request(f"/v1/vms/{vm}/snapshots", {"type":"full"}))
                def complete():
                    status = json.loads(request(f"/v1/vms/{vm}/snapshots/{snapshot['id']}"))
                    if status["state"] == "failed":
                        raise RuntimeError(status["error"])
                    return status if status["state"] == "complete" else None

                snapshot = poll_until(complete, 600)
                gpu_image = work / "node" / snapshot["id"] / "cuda.raw"
                print(f"PASS: full VM snapshot saved, CUDA_IMAGE_BYTES={gpu_image.stat().st_size}", flush=True)
                request(f"/v1/vms/{vm}/stop", {})
                poll_until(lambda: json.loads(request(f"/v1/vms/{vm}"))["state"] == "stopped")
                def no_workers():
                    for task in Path(f"/proc/{daemon.pid}/task").iterdir():
                        try:
                            if (task / "children").read_text().strip():
                                return False
                        except FileNotFoundError:
                            pass
                    return True
                poll_until(no_workers, 30)
                print("PASS: original VM stopped and CUDA worker reaped", flush=True)
                request(f"/v1/vms/{vm}", method="DELETE")
                restored_guests = []
                if args.cold_clones == 1:
                    body["snapshot_id"] = snapshot["id"]
                    restored_guests.append((vm, body, None))
                else:
                    # Use exactly the same node endpoints as the controller's
                    # snapshot-template creation path, with one source
                    # snapshot and separate managed writable root disks.
                    assert snapshot["cuda_memory_clone_available"], snapshot
                    exported = json.loads(request("/v1/node/artifacts/snapshot-template",
                                                  {"snapshot_id": snapshot["id"]}, timeout=300))
                    for number, marker in enumerate((17, 29), 1):
                        clone_vm = "vm-" + uuid.uuid4().hex
                        copied = json.loads(request("/v1/node/artifacts/disk-copy",
                            {"vm": clone_vm, "source": exported["disk"]["path"], "snapshot_id": snapshot["id"]}, timeout=300))
                        clone_body = {"name": f"cuda-clone-{number}", "boot": {**exported["boot"], "disk": copied["path"]},
                                      "snapshot_id": snapshot["id"], "snapshot_memory_clone": True}
                        restored_guests.append((clone_vm, clone_body, marker))
                    assert restored_guests[0][1]["boot"]["disk"] != restored_guests[1][1]["boot"]["disk"]
                    print(f"PASS: both VMs use snapshot {snapshot['id']} with distinct managed root disks", flush=True)
                for restored_vm, restored_body, _ in restored_guests:
                    request("/v1/vms", restored_body, {"x-remu-vm-id": restored_vm, "x-remu-node-instance": resources["instance"]})

                def restored_running():
                    states = []
                    for restored_vm, _, _ in restored_guests:
                        status = json.loads(request(f"/v1/vms/{restored_vm}"))
                        if status["state"] == "failed":
                            raise RuntimeError(f"VM restore failed: {status}")
                        states.append(status["state"])
                    return all(state == "running" for state in states)
                poll_until(restored_running, 600)
                if args.cold_clones == 2:
                    workers = set()
                    for task in Path(f"/proc/{daemon.pid}/task").iterdir():
                        try:
                            for pid in (task / "children").read_text().split():
                                if Path(f"/proc/{pid}/comm").read_text().startswith("remu-cuda-work"):
                                    workers.add(int(pid))
                        except FileNotFoundError:
                            pass
                    assert len(workers) == 2, f"expected two concurrent CUDA workers: {workers}"
                    print(f"PASS: two restored GPU VM workers running simultaneously: {sorted(workers)}", flush=True)
                for restored_vm, _, marker in restored_guests:
                    message = f"resume {marker}\n" if marker is not None else "resume\n"
                    request(f"/v1/vms/{restored_vm}/console", message.encode())
                if args.cold_clones == 2:
                    def isolation_ready():
                        ready = []
                        for restored_vm, _, marker in restored_guests:
                            log = console("restored", restored_vm)
                            status = json.loads(request(f"/v1/vms/{restored_vm}"))
                            if status["state"] in ("stopped", "failed"):
                                raise RuntimeError(log[-6000:])
                            ready.append(next((line for line in log.splitlines() if f"CUDA_CLONE_ISOLATION_READY marker={marker} " in line), None))
                        return ready if all(ready) else None
                    barriers = poll_until(isolation_ready, 120)
                    pointers = [line.split("pointer=")[1] for line in barriers]
                    assert pointers[0] == pointers[1], barriers
                    for line in barriers:
                        print(line, flush=True)
                    for restored_vm, _, _ in restored_guests:
                        request(f"/v1/vms/{restored_vm}/console", b"verify\n")

                def finished():
                    logs = []
                    for restored_vm, _, _ in restored_guests:
                        log = console("restored", restored_vm)
                        status = json.loads(request(f"/v1/vms/{restored_vm}"))
                        if status["state"] not in ("stopped", "failed"):
                            return None
                        assert status["state"] == "stopped", status
                        logs.append(log)
                    return logs
                restored_logs = poll_until(finished, 300)
                for (restored_vm, _, marker), restored in zip(restored_guests, restored_logs):
                    assert "PYTORCH_COLD_EXIT=0" in restored, restored[-6000:]
                    assert "PASS: PyTorch CUDA computation resumed after stopped VM restore" in restored, restored[-6000:]
                    assert "CUDA_COLD_READY" not in restored, "PyTorch was restarted instead of restored"
                    if marker is not None:
                        assert f"marker={marker}" in next(line for line in restored.splitlines() if "PASS: independent GPU memory" in line)
                    print(f"PASS: original PyTorch computation resumed in restored VM {restored_vm}", flush=True)
                if args.cold_clones == 2:
                    print("PASS: simultaneous VM restores use independent VRAM at identical GPU virtual addresses", flush=True)
                poll_until(no_workers, 30)
                print("PASS: restored CUDA worker reaped", flush=True)
                return
            concurrent = False
            deadline = time.monotonic() + (1200 if args.standard_resnet_training or args.transformer_training else 900 if args.resnet_training else 300 if torch_disk else 180)
            while time.monotonic() < deadline:
                results = []
                logs = []
                for vm in guests:
                    log = request(f"/v1/vms/{vm}/console?offset=0").decode(errors="replace")
                    (work / f"{vm}.log").write_text(log)
                    status = json.loads(request(f"/v1/vms/{vm}"))
                    results.append(status["state"])
                    logs.append(log)
                if all("cuMemAlloc=0" in log and "CUDA_PROXY_PACKED_EXIT=" not in log for log in logs):
                    concurrent = True
                if all(state in ("stopped", "failed") for state in results):
                    break
                time.sleep(0.25)
            else:
                raise RuntimeError("guest test timed out")
            for vm, state, log in zip(guests, results, logs):
                assert state == "stopped", (vm, state)
                if torch_disk:
                    native = "PYTORCH_NATIVE_EXIT=0" in log
                    if not args.custom_only:
                        print(f"Native torch.cuda test: {'PASS' if native else 'FAIL (see VM log)'}", flush=True)
                    if args.cnn_training:
                        assert "PYTORCH_CNN_EXIT=0" in log, log[-6000:]
                        assert "PASS: cuDNN CNN forward, backward gradients and SGD weights" in log, log[-6000:]
                        worker_log = (work / "remud.log").read_text()
                        for direction in ("forward", "backward-data", "backward-filter"):
                            assert f"REMu cuDNN convolution {direction} completed" in worker_log, worker_log[-6000:]
                        print("PASS: native cuDNN CNN training and host convolution calls", flush=True)
                    if args.resnet_training:
                        assert "PYTORCH_RESNET_EXIT=0" in log, log[-6000:]
                        assert "PASS: ResNet-18 forward, backward, SGD, BatchNorm statistics and inference" in log, log[-6000:]
                        worker_log = (work / "remud.log").read_text()
                        for operation in ("forward-training", "backward", "inference"):
                            assert f"REMu cuDNN BatchNorm {operation} completed" in worker_log, worker_log[-6000:]
                        assert "PYTORCH_GRAPH_EXIT=0" in log, log[-6000:]
                        assert "PASS: cuDNN backend convolution graph and GPU result" in log, log[-6000:]
                        assert "REMu cuDNN graph execution completed" in worker_log, worker_log[-6000:]
                        print("PASS: ResNet training, BatchNorm and host cuDNN calls", flush=True)
                        if args.standard_resnet_training:
                            assert "PASS: standard ResNet-18 training with nn.Linear" in log, log[-6000:]
                            assert "PYTORCH_BLASLT_EXIT=0" in log, log[-6000:]
                            assert "PASS: cuBLASLt heuristic, algorithm configuration and " in log, log[-6000:]
                            assert "REMu cuBLASLt matmul completed" in worker_log, worker_log[-6000:]
                            if architecture == "x86_64":
                                training_start = worker_log.index("REMu cuDNN BatchNorm forward-training completed")
                                training_end = worker_log.index("REMu cuDNN BatchNorm inference completed")
                                assert "REMu cuBLASLt matmul completed" in worker_log[training_start:training_end], worker_log[-6000:]
                            print("PASS: standard ResNet-18 and host cuBLASLt matmul", flush=True)
                    if args.transformer_training:
                        assert "PYTORCH_TRANSFORMER_EXIT=0" in log, log[-6000:]
                        assert "PASS: Transformer standard PyTorch training" in log, log[-6000:]
                        assert "PASS: Transformer explicit cuBLASLt bias projections training" in log, log[-6000:]
                        assert "PYTORCH_BLASLT_EXIT=0" in log, log[-6000:]
                        assert "PASS: cuBLASLt heuristic, algorithm configuration and bias GEMM" in log, log[-6000:]
                        worker_log = (work / "remud.log").read_text()
                        legacy = Path(env["REMU_CUBLASLT_LIBRARY"]).name == "libcublasLt.so.10"
                        bias_log = "REMu cuBLASLt bias epilogue compatibility completed" if legacy else "REMu cuBLASLt native bias epilogue completed"
                        assert worker_log.count(bias_log) >= 2, worker_log[-6000:]
                        print("PASS: Transformer training and host cuBLASLt bias epilogue", flush=True)
                    if args.vram_snapshot:
                        assert "PYTORCH_SNAPSHOT_EXIT=0" in log, log[-6000:]
                        assert "PASS: PyTorch CUDA matrix multiplication resumed after VRAM restore" in log
                        print("PASS: live PyTorch CUDA VRAM snapshot and restore", flush=True)
                    if not args.native_only:
                        assert "PYTORCH_CUSTOM_EXIT=0" in log, log[-3000:]
                        assert log.count("PASS: PyTorch remu_cuda::mm CUDA computation") == 2, log[-3000:]
                        print("PASS: PyTorch custom operator, actual CUDA matrix multiplication", flush=True)
                    continue
                launches = 1 if args.packed_only else 2
                assert "CUDA_PROXY_PACKED_EXIT=0" in log, vm
                if not args.packed_only:
                    assert "CUDA_PROXY_PARAMS_EXIT=0" in log, vm
                assert log.count("PASS: pre-init driver version and supported entry point query") == launches, vm
                assert log.count("PASS: CUDA GPU kernel executed and results verified") == launches, vm
                assert log.count("PASS: 768 KiB CUDA roundtrip") == launches, vm
                assert log.count("PASS: 40 MiB CUDA staging boundary roundtrip") == launches, vm
                if args.vram_snapshot:
                    assert log.count("PASS: 40 MiB legacy CUDA VRAM snapshot restored") == launches, vm
                assert log.count("PASS: CUDA module and context released") == launches, vm
                print(f"PASS {vm}: CUDA launches, transfers and GPU computation", flush=True)
            if not torch_disk:
                assert concurrent, "VM contexts did not overlap"
                print("PASS: concurrent CUDA contexts in two REMu guests", flush=True)
                if args.vram_snapshot:
                    print("PASS: 40 MiB legacy VRAM snapshot and restore in both guests", flush=True)
            # Worker processes are children of the vCPU threads that start them.
            for _ in range(50):
                active_children = []
                for task in Path(f"/proc/{daemon.pid}/task").iterdir():
                    try:
                        active_children.extend((task / "children").read_text().split())
                    except FileNotFoundError:
                        pass
                if not active_children:
                    break
                time.sleep(0.1)
            else:
                raise RuntimeError("GPU session process remained after VM shutdown")
            print("PASS: all GPU session processes reaped", flush=True)
            if args.require_native_pytorch and not native:
                raise RuntimeError("native torch.cuda test failed; see VM console log")
        finally:
            daemon.terminate()
            try:
                daemon.wait(timeout=15)
            except subprocess.TimeoutExpired:
                daemon.kill()
                daemon.wait()
            if torch_disk and not args.reuse_pytorch_disk:
                torch_disk.unlink(missing_ok=True)


if __name__ == "__main__":
    main()
