#!/usr/bin/env python3
"""Compare concurrent restores from a shared full Alpine snapshot in each VMM."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import csv
import json
import math
import os
from pathlib import Path
import platform
import statistics
import subprocess
import tempfile
from threading import Event
import time

from benchmark import Firecracker, Remu, sample_memory, wait_until
from benchmark_fleet import SharedRemu, counters, ensure_alive, enter_cgroup, group_cpu


def copy_disk(source, directory):
    disk = directory / "root.img"
    subprocess.run(["cp", "--sparse=always", "--reflink=auto", source, disk], check=True)
    with disk.open("rb+") as image:
        os.fsync(image.fileno())
    return disk


def make_snapshot(name, args, profile, root, password):
    root.mkdir()
    disk = copy_disk(args.disk, root)
    with ExitStack() as cleanup:
        guest = (Remu if name == "remu" else Firecracker)(args, root, disk, profile, cleanup)
        guest.start()
        guest.expect(rb"login: ")
        guest.login(password)
        guest.run(
            b"export FLEET_SNAPSHOT=restored; printf '%s\\n' disk >/root/fleet-snapshot-bench "
            b"&& sync && printf '%s\\n' SAVED",
            rb"SAVED\r*\n[^\r\n]*:~# ",
        )
        before = time.perf_counter()
        if name == "remu":
            guest.http(guest.vm + "/pause", b"{}")
            wait_until(lambda: json.loads(guest.http(guest.vm)[0])["state"] == "paused", "pause remu")
            endpoint = guest.vm + "/snapshots"
            ident = json.loads(guest.http(endpoint, b'{"type":"full"}')[0])["id"]

            def saved():
                job = json.loads(guest.http(endpoint + "/" + ident)[0])
                if job["state"] == "failed":
                    raise RuntimeError(job["error"])
                return job["state"] == "complete"

            wait_until(saved, "save full remu snapshot", timeout=120, interval=0.02)
            store = guest.token.parent
            snapshot = dict(store=store, ident=ident, ram=store / ident / "ram.raw")
        else:
            guest.request("PATCH", "/vm", {"state": "Paused"})
            state, ram = root / "state", root / "ram.raw"
            guest.put("/snapshot/create", dict(snapshot_type="Full", snapshot_path=str(state), mem_file_path=str(ram)))
            snapshot = dict(state=state, ram=ram, disk=disk)
        print(f"{name} snapshot ready in {time.perf_counter() - before:.3f}s", flush=True)
        guest.stop()
        return snapshot


def restore_remu(guest, ident, index):
    request = json.dumps({"snapshot_id": ident, "name": f"clone-{index}"}).encode()
    guest.vm = "/v1/vms/" + json.loads(guest.http("/v1/vms", request)[0])["id"]

    def running():
        status = json.loads(guest.http(guest.vm)[0])
        if status["state"] == "failed":
            raise RuntimeError(status["error"])
        return status["state"] == "running"

    wait_until(running, f"resume remu clone {index}")


def restore_firecracker(guest, snapshot):
    guest.put("/snapshot/load", dict(
        snapshot_path=str(snapshot["state"]),
        mem_backend=dict(backend_type="File", backend_path=str(snapshot["ram"])),
        resume_vm=True,
    ))


def restore_and_probe(name, guests, snapshot, cgroup):
    start = Event()
    ready = [Event() for _ in guests]

    def probe(index, guest):
        ready[index].set()
        start.wait()
        begin = time.perf_counter()
        if name == "remu":
            restore_remu(guest, snapshot["ident"], index)
        else:
            restore_firecracker(guest, snapshot)
        resumed = time.perf_counter()
        guest.run(b"printf '%s-%s\\n' \"$FLEET_SNAPSHOT\" \"$(cat /root/fleet-snapshot-bench)\"",
                  rb"restored-disk\r*\n")
        return begin, resumed, time.perf_counter()

    with ThreadPoolExecutor(max_workers=len(guests)) as pool:
        futures = [pool.submit(probe, index, guest) for index, guest in enumerate(guests)]
        try:
            for queued in ready:
                if not queued.wait(10):
                    raise TimeoutError("starting snapshot workers")
            cpu = group_cpu(cgroup)
            begin = time.perf_counter()
        finally:
            start.set()
        samples = [future.result() for future in futures]
        elapsed = max(end for _, _, end in samples) - begin
        cpu_s = group_cpu(cgroup) - cpu

    delays = sorted(end - submitted for submitted, _, end in samples)
    return dict(
        restore_wall_s=round(elapsed, 4),
        first_guest_ready_s=round(min(end for _, _, end in samples) - begin, 4),
        last_vm_resumed_s=round(max(resumed for _, resumed, _ in samples) - begin, 4),
        guest_ready_median_s=round(statistics.median(delays), 4),
        guest_ready_p95_s=round(delays[math.ceil(len(delays) * 0.95) - 1], 4),
        restore_cpu_s=round(cpu_s, 4),
        restore_peak_cgroup_mib=round(int((cgroup / "memory.peak").read_text()) / (1 << 20), 3),
    )


def verify_isolation(guests):
    for index, guest in enumerate(guests):
        value = str(index).encode()
        guest.run(b"export FLEET_CLONE=" + value + b"; printf '%s\\n' " + value +
                  b" >/root/fleet-snapshot-private && sync && echo SAVED", rb"SAVED\r*\n")
    for index, guest in enumerate(guests):
        value = str(index).encode()
        guest.run(b"printf '%s-%s\\n' \"$FLEET_CLONE\" \"$(cat /root/fleet-snapshot-private)\"",
                  value + b"-" + value + rb"\r*\n")


def sample_fleet(name, run, args, profile, snapshot, root):
    # Treat each restore as warm without modifying the host's global caches.
    with snapshot["ram"].open("rb") as ram:
        while ram.read(4 << 20):
            pass

    with ExitStack() as cleanup:
        directory = Path(cleanup.enter_context(tempfile.TemporaryDirectory(prefix="run-", dir=root)))
        cgroup = Path(tempfile.mkdtemp(prefix="remu-restore-", dir=args.cgroup_root))
        cleanup.callback(cgroup.rmdir)
        config = argparse.Namespace(**vars(args))
        executable = "remud" if name == "remu" else "firecracker"
        setattr(config, executable, enter_cgroup(getattr(args, executable), cgroup, directory))
        prep_begin = time.perf_counter()
        disks = []
        if name == "firecracker":
            for index in range(args.vms):
                instance = directory / str(index)
                instance.mkdir()
                disks.append(copy_disk(snapshot["disk"], instance))
        disk_prep_s = time.perf_counter() - prep_begin
        if name == "remu":
            server = Remu(config, directory, args.disk, profile, cleanup, snapshots=snapshot["store"])
            guests = [server, *(SharedRemu(server, args.disk) for _ in range(args.vms - 1))]
        else:
            guests = [Firecracker(config, disk.parent, disk, profile, cleanup, configure=False) for disk in disks]
        setup_s = time.perf_counter() - prep_begin - disk_prep_s
        pids = {guest.vmm.pid for guest in guests}
        if set(map(int, (cgroup / "cgroup.procs").read_text().split())) != pids:
            raise RuntimeError("unexpected processes in the restore cgroup")

        boot = restore_and_probe(name, guests, snapshot, cgroup)
        print(f"{name} run {run}: {len(guests)} restored guests answered in {boot['restore_wall_s']}s", flush=True)

        time.sleep(args.settle_seconds)
        start_cpu = group_cpu(cgroup)
        start_idle = time.perf_counter()
        time.sleep(args.idle_seconds)
        idle = time.perf_counter() - start_idle
        idle_cpu = group_cpu(cgroup) - start_cpu
        ensure_alive(guests)
        memory = [sample_memory(pid) for pid in pids]
        stats = counters(cgroup / "memory.stat")
        current = int((cgroup / "memory.current").read_text())

        if run == 1:
            verify_isolation(guests)
            print(f"{name}: RAM and writable disk isolation verified for {len(guests)} guests", flush=True)
        return dict(
            vmm=name, run=run, vms=len(guests), vmm_processes=len(pids),
            **boot,
            disk_prep_s=round(disk_prep_s, 4), api_setup_s=round(setup_s, 4),
            provision_to_ready_s=round(disk_prep_s + setup_s + boot["restore_wall_s"], 4),
            preallocated_disk_mib=round(sum(disk.stat().st_blocks for disk in disks) / 2048, 3),
            idle_s=round(idle, 4), idle_cpu_pct_one_core=round(idle_cpu / idle * 100, 4),
            idle_pss_mib=round(sum(m["Pss"] for m in memory) / 1024, 3),
            idle_cgroup_mib=round(current / (1 << 20), 3),
            idle_cgroup_anon_mib=round(stats["anon"] / (1 << 20), 3),
            idle_cgroup_kernel_mib=round(stats["kernel"] / (1 << 20), 3),
            snapshot_ram_allocated_mib=round(snapshot["ram"].stat().st_blocks / 2048, 3),
        )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for flag in ("remud", "firecracker", "disk", "profile", "password-file", "csv"):
        parser.add_argument("--" + flag, type=lambda path: Path(path).resolve(), required=True)
    parser.add_argument("--vms", type=int, default=20)
    parser.add_argument("--runs", type=int, default=6)
    parser.add_argument("--idle-seconds", type=float, default=5)
    parser.add_argument("--settle-seconds", type=float, default=5)
    parser.add_argument("--cpus", type=int, default=1)
    parser.add_argument("--memory", type=int, default=512)
    parser.add_argument("--tmp-dir", type=Path, default=Path("/var/tmp"))
    parser.add_argument("--cgroup-root", type=Path, default=Path("/sys/fs/cgroup"))
    args = parser.parse_args()
    if min(args.vms, args.runs, args.cpus, args.memory, args.idle_seconds) <= 0 or args.settle_seconds < 0:
        parser.error("counts, memory and idle time must be positive; settling time cannot be negative")
    password = args.password_file.read_bytes().strip()
    if not password:
        parser.error("--password-file is empty")
    profile = json.loads(args.profile.read_text())
    for key in ("kernel", "initrd"):
        profile[key] = str((args.profile.parent / profile[key]).resolve())
    print(f"{platform.release()}, {args.vms} guests, {args.cpus} vCPU, {args.memory} MiB per guest, "
          f"{args.runs} runs per VMM", flush=True)
    with tempfile.TemporaryDirectory(prefix="remu-restore-", dir=args.tmp_dir) as tmp, args.csv.open("w", newline="") as file:
        root = Path(tmp)
        snapshots = {name: make_snapshot(name, args, profile, root / name, password)
                     for name in ("remu", "firecracker")}
        writer = None
        for run in range(1, args.runs + 1):
            order = ("remu", "firecracker") if run % 2 else ("firecracker", "remu")
            for name in order:
                row = sample_fleet(name, run, args, profile, snapshots[name], root)
                if writer is None:
                    writer = csv.DictWriter(file, fieldnames=list(row))
                    writer.writeheader()
                writer.writerow(row)
                file.flush()
                print(json.dumps(row), flush=True)


if __name__ == "__main__":
    main()
