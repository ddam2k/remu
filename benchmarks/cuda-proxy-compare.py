#!/usr/bin/env python3
"""Compare DXG and CUDA Proxy using a common initramfs and GPU on a WSL KVM node."""
import argparse
import datetime
import json
import os
from pathlib import Path
import re
import shutil
import socket
import statistics
import subprocess
import tempfile
import time
import urllib.request
import uuid

REPO = Path(__file__).resolve().parents[1]
GPU_QUERY = ["/usr/lib/wsl/lib/nvidia-smi", "--query-gpu=name,driver_version,pstate,utilization.gpu,memory.used,temperature.gpu,clocks.sm,clocks.mem", "--format=csv,noheader"]


def run(*args, **kwargs):
    return subprocess.run(args, check=True, **kwargs)


def telemetry():
    try:
        return subprocess.check_output(GPU_QUERY, text=True).strip()
    except (OSError, subprocess.CalledProcessError):
        return None


def prepare(work, args):
    root = work / "root"
    root.mkdir()
    with (work / "runtime.cpio").open("wb") as out:
        run("gzip", "-dc", str(args.dxg_runtime), stdout=out)
    with (work / "runtime.cpio").open("rb") as archive:
        run("cpio", "-id", "--quiet", "--no-absolute-filenames", cwd=root, stdin=archive)
    for directory in ("bin", "dev", "proc", "sys", "tmp"):
        (root / directory).mkdir(exist_ok=True)
    shutil.copy(args.busybox, root / "bin/busybox")
    module = work / "module"
    module.mkdir()
    for file in ("Makefile", "remu_dxg.c"):
        shutil.copy(REPO / "tools/dxg-proxy" / file, module)
    run("make", "-C", str(module), f"KDIR={args.headers}")
    shutil.copy(module / "remu_dxg.ko", root)
    tools = REPO / "tools/cuda-proxy"
    run("make", "-C", str(tools))
    shutil.copy(tools / "libcuda.so.1", root / "proxy-libcuda.so.1")
    run("cc", "-O2", "-Wall", "-Wextra", "-Werror", str(REPO / "benchmarks/cuda-proxy-compare.c"), "-ldl", "-lm", "-o", str(root / "bench"))
    # Both backends use the same guest libc, WSL runtime and VirtIO module.
    libraries = [root / "bench", root / "proxy-libcuda.so.1"]
    libraries += [p for p in (root / "usr/lib/wsl").rglob("*.so*") if p.is_file() and not p.is_symlink()]
    dependencies = subprocess.run(["ldd", *map(str, libraries)], text=True, capture_output=True)
    for line in dependencies.stdout.splitlines():
        for word in line.split():
            if word.startswith("/") and Path(word).is_file():
                target = root / word.lstrip("/")
                target.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy(word, target)
                break
    # WSL's driver can dlopen compatibility libraries that are not DT_NEEDED entries.
    for library in ("libdl.so.2", "libpthread.so.0", "librt.so.1", "libstdc++.so.6", "libgcc_s.so.1"):
        source = Path("/lib/x86_64-linux-gnu") / library
        target = root / source.relative_to("/")
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy(source, target)
    init = root / "init"
    init.write_text("""#!/bin/busybox sh
/bin/busybox mount -t devtmpfs devtmpfs /dev
/bin/busybox mount -t proc proc /proc
/bin/busybox mount -t sysfs sysfs /sys
/bin/busybox insmod /remu_dxg.ko || exit 1
export LD_LIBRARY_PATH=/usr/lib/wsl/lib
case "$(/bin/busybox cat /proc/cmdline)" in
  *remu_bench=cuda*) library=/proxy-libcuda.so.1 ;;
  *) library=/usr/lib/wsl/lib/libcuda.so.1 ;;
esac
/bench "$library"
echo BENCH_EXIT=$?
/bin/busybox sleep 2
/bin/busybox poweroff -f
""")
    init.chmod(0o755)
    archive = work / "initrd.cpio"
    with archive.open("wb") as out:
        listing = subprocess.check_output(["find", ".", "-print0"], cwd=root)
        run("cpio", "--null", "--quiet", "-o", "-H", "newc", cwd=root, input=listing, stdout=out)
    run("gzip", "-1", str(archive))
    return tools / "remu-cuda-worker", str(archive) + ".gz"


def terminate(process):
    if process is None:
        return
    process.terminate()
    try:
        process.wait(timeout=15)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait()


def measure(work, mode, worker, initrd, args):
    work.mkdir()
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    env = dict(os.environ, REMU_EXPERIMENTAL_DXG_PROXY="1", REMU_CUDA_DRIVER=args.driver)
    env.pop("REMU_CUDA_PROXY_WORKER", None)
    env.pop("REMU_CUDA_PROXY_SOCKET", None)
    daemon = None
    before = telemetry()
    started = datetime.datetime.now(datetime.timezone.utc).isoformat()
    with (work / "remud.log").open("w") as remud_log:
        try:
            if mode == "cuda":
                env["REMU_CUDA_PROXY_WORKER"] = str(worker)
            daemon = subprocess.Popen([str(args.remud), "--role", "node", "--listen", f"127.0.0.1:{port}",
                                       "--snapshots", str(work / "node")], env=env, stderr=remud_log)
            token_path = work / "node/api.token"
            deadline = time.monotonic() + 30
            while not token_path.exists():
                if time.monotonic() > deadline or daemon.poll() is not None:
                    raise RuntimeError("benchmark service failed to start")
                time.sleep(.1)
            token = token_path.read_text().strip()

            def request(path, body=None, headers=None):
                h = {"Authorization": "Bearer " + token, "Content-Type": "application/json"}
                h.update(headers or {})
                req = urllib.request.Request(f"http://127.0.0.1:{port}" + path, None if body is None else json.dumps(body).encode(), h)
                with urllib.request.urlopen(req, timeout=15) as response:
                    return response.read()

            for _ in range(100):
                try:
                    resources = json.loads(request("/v1/node/resources"))
                    break
                except OSError:
                    time.sleep(.1)
            else:
                raise RuntimeError("test node did not respond")
            assert resources["dxg_proxy_available"]
            vm = "vm-" + uuid.uuid4().hex
            body = {"name": "cuda-bench-" + mode, "boot": {
                "kernel": str(args.kernel), "initrd": initrd,
                "append": f"console=ttyS0 rdinit=/init panic=-1 remu_bench={mode}",
                "memory_mib": 2048, "cpus": 2, "dxg_proxy": True, "no_network": True}}
            request("/v1/vms", body, {"x-remu-vm-id": vm, "x-remu-node-instance": resources["instance"]})
            deadline = time.monotonic() + 180
            while time.monotonic() < deadline:
                log = request(f"/v1/vms/{vm}/console?offset=0").decode(errors="replace")
                (work / "console.log").write_text(log)
                state = json.loads(request(f"/v1/vms/{vm}"))["state"]
                if state in ("stopped", "failed"):
                    break
                time.sleep(.25)
            else:
                raise RuntimeError("guest benchmark timed out")
            if state != "stopped" or "BENCH_PASS checked GPU output" not in log or "BENCH_EXIT=0" not in log:
                raise RuntimeError(f"{mode} guest benchmark failed, see {work / 'console.log'}")
            measurements = []
            for line in log.splitlines():
                match = re.fullmatch(r"BENCH (\w+) (\d+) (\d+) ([0-9.]+)", line.strip())
                if match:
                    name, amount, iterations, elapsed = match.groups()
                    measurements.append(dict(name=name, amount=int(amount), iterations=int(iterations), elapsed_s=float(elapsed)))
            assert len(measurements) == 17, measurements
            return dict(mode=mode, started_utc=started, gpu_before=before, gpu_after=telemetry(), measurements=measurements, log=str(work / "console.log"))
        finally:
            terminate(daemon)


def aggregate(results):
    groups = {}
    for result in results:
        for m in result["measurements"]:
            name, amount, n, elapsed = m["name"], m["amount"], m["iterations"], m["elapsed_s"]
            if name.startswith("launch"):
                value, unit = elapsed * 1e6 / n, "us/launch"
            elif name == "fp32_fma":
                value, unit = amount * n / elapsed / 1e9, "GFLOP/s"
            else:
                value, unit = amount * n / elapsed / (1024 ** 2), "MiB/s"
            groups.setdefault((name, amount, unit), {}).setdefault(result["mode"], []).append(value)
    summary = []
    for (name, amount, unit), values in groups.items():
        row = dict(name=name, amount=amount, unit=unit)
        for mode, samples in values.items():
            row[mode] = dict(median=statistics.median(samples), min=min(samples), max=max(samples), samples=samples)
        summary.append(row)
    return summary


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("kernel", "headers", "busybox", "remud", "dxg-runtime", "output"):
        parser.add_argument("--" + name, required=True, type=Path)
    parser.add_argument("--driver", default="/usr/lib/wsl/lib/libcuda.so.1")
    parser.add_argument("--order", default="dxg,cuda,cuda,dxg,dxg,cuda")
    args = parser.parse_args()
    modes = args.order.split(",")
    assert set(modes) == {"dxg", "cuda"}
    work = Path(tempfile.mkdtemp(prefix="remu-cuda-compare-"))
    print(f"Logs: {work}", flush=True)
    worker, initrd = prepare(work, args)
    results = []
    for i, mode in enumerate(modes):
        result = measure(work / f"{i + 1}-{mode}", mode, worker, initrd, args)
        results.append(result)
        output = dict(vm={"memory_mib": 2048, "cpus": 2, "kernel": str(args.kernel)}, host_kernel=os.uname().release,
                      driver=args.driver, dxg_runtime=str(args.dxg_runtime), order=modes, runs=results, summary=aggregate(results))
        args.output.write_text(json.dumps(output, indent=2) + "\n")
        print(f"PASS {i + 1}/{len(modes)} {mode}: {result['gpu_before']}", flush=True)
        time.sleep(2)
    for row in output["summary"]:
        print(row["name"], row["amount"], row["unit"], *(f"{m}={row[m]['median']:.3f}" for m in ("dxg", "cuda")), flush=True)


if __name__ == "__main__":
    main()
