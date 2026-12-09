#!/usr/bin/env python3
"""Compare concurrent Alpine guests with one remud or one Firecracker per VM."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import csv
from itertools import permutations
import json
import os
from pathlib import Path
import platform
from shlex import quote
import statistics
import subprocess
import tempfile
import time

from benchmark import Firecracker, Guest, Remu, sample_memory, wait_until


class SharedRemu(Remu):
    def __init__(self, server, disk):
        Guest.__init__(self)
        self.vmm = server.vmm
        self.addr = server.addr
        self.token = server.token
        self.offset = 0
        self.profile = dict(server.profile, disk=str(disk))


def enter_cgroup(executable, cgroup, directory):
    # Move the wrapper before exec so startup allocations are accounted.
    wrapper = directory / "in-cgroup"
    wrapper.write_text(
        "#!/bin/sh\n"
        f'printf "%s\\n" "$$" > {quote(str(cgroup / "cgroup.procs"))} || exit 1\n'
        f'exec {quote(str(executable))} "$@"\n'
    )
    wrapper.chmod(0o700)
    return wrapper


def counters(path):
    return {key: int(value) for key, value in (line.split() for line in path.read_text().splitlines())}


def group_cpu(cgroup):
    return counters(cgroup / "cpu.stat")["usage_usec"] / 1_000_000


def ensure_alive(guests):
    for index, guest in enumerate(guests, 1):
        if (code := guest.vmm.poll()) is not None:
            raise RuntimeError(f"VMM for guest {index} exited with status {code}")


def start_fleet(guests, cgroup):
    pending = set(range(len(guests)))
    openrc = {}
    login = {}

    def start_guest(guest):
        guest.start()
        return time.perf_counter()

    def all_ready():
        ensure_alive(guests)
        for index in sorted(pending):
            if not starts[index].done():
                continue
            starts[index].result()
            guest = guests[index]
            guest.history.extend(guest.read())
            elapsed = time.perf_counter() - start_time
            if b"OpenRC" in guest.history:
                openrc.setdefault(index, elapsed)
            if b"login: " in guest.history:
                login[index] = elapsed
                pending.remove(index)
        return not pending

    with ThreadPoolExecutor(max_workers=len(guests)) as executor:
        cpu_before = counters(cgroup / "cpu.stat")
        start_time = time.perf_counter()
        starts = [executor.submit(start_guest, guest) for guest in guests]
        try:
            wait_until(all_ready, "waiting for all serial login prompts", timeout=120, interval=0.05)
        except TimeoutError as error:
            raise TimeoutError(f"guests without a login prompt: {sorted(index + 1 for index in pending)}") from error
        boot_wall = time.perf_counter() - start_time
        cpu_after = counters(cgroup / "cpu.stat")
        boot_cpu = (cpu_after["usage_usec"] - cpu_before["usage_usec"]) / 1_000_000

    return dict(
        boot_wall_s=round(boot_wall, 3),
        boot_ack_max_s=round(max(start.result() for start in starts) - start_time, 3),
        boot_openrc_median_s=round(statistics.median(openrc.values()), 3) if openrc else None,
        boot_openrc_max_s=round(max(openrc.values()), 3) if openrc else None,
        boot_first_login_s=round(min(login.values()), 3),
        boot_cpu_s=round(boot_cpu, 3),
        boot_user_cpu_s=round((cpu_after["user_usec"] - cpu_before["user_usec"]) / 1_000_000, 3),
        boot_system_cpu_s=round((cpu_after["system_usec"] - cpu_before["system_usec"]) / 1_000_000, 3),
        boot_avg_cores=round(boot_cpu / boot_wall, 3),
        boot_peak_cgroup_mib=round(int((cgroup / "memory.peak").read_text()) / (1 << 20), 3),
    )


def sample_fleet(name, run, args, profile):
    with ExitStack() as cleanup:
        root = Path(cleanup.enter_context(tempfile.TemporaryDirectory(prefix="remu-fleet-", dir=args.tmp_dir)))
        cgroup = Path(tempfile.mkdtemp(prefix="remu-fleet-", dir=args.cgroup_root))
        cleanup.callback(cgroup.rmdir)
        config = argparse.Namespace(**vars(args))
        executable = "firecracker" if name == "firecracker" else "remud"
        setattr(config, executable, enter_cgroup(getattr(args, executable), cgroup, root))

        # Finish and sync all disk clones outside the timed and accounted phase.
        disks = []
        for index in range(args.vms):
            directory = root / str(index)
            directory.mkdir()
            disk = directory / "root.img"
            subprocess.run(["cp", "--sparse=always", "--reflink=auto", args.disk, disk], check=True)
            with disk.open("rb+") as image:
                os.fsync(image.fileno())
            disks.append(disk)

        if executable == "remud":
            server = Remu(config, disks[0].parent, disks[0], profile, cleanup)
            guests = [server, *(SharedRemu(server, disk) for disk in disks[1:])]
        else:
            guests = [Firecracker(config, disk.parent, disk, profile, cleanup) for disk in disks]

        pids = {guest.vmm.pid for guest in guests}
        members = set(map(int, (cgroup / "cgroup.procs").read_text().split()))
        if members != pids:
            raise RuntimeError(f"expected {len(pids)} VMMs in the cgroup, found {len(members)}")
        boot = start_fleet(guests, cgroup)
        print(f"{name} run {run}: {len(guests)} guests ready in {boot['boot_wall_s']}s", flush=True)

        time.sleep(args.settle_seconds)
        idle_begin = time.perf_counter()
        idle_cpu_before = group_cpu(cgroup)
        time.sleep(args.idle_seconds)
        idle_cpu = group_cpu(cgroup) - idle_cpu_before
        idle_wall = time.perf_counter() - idle_begin
        ensure_alive(guests)

        memory = [sample_memory(pid) for pid in pids]
        stats = counters(cgroup / "memory.stat")
        cgroup_bytes = int((cgroup / "memory.current").read_text())
        return dict(
            vmm=name, run=run, vms=len(guests), vmm_processes=len(pids),
            **boot,
            idle_s=round(idle_wall, 3), idle_cpu_s=round(idle_cpu, 6),
            idle_cpu_pct_one_core=round(idle_cpu / idle_wall * 100, 4),
            idle_pss_mib=round(sum(item["Pss"] for item in memory) / 1024, 3),
            idle_rss_mib=round(sum(item["Rss"] for item in memory) / 1024, 3),
            idle_cgroup_mib=round(cgroup_bytes / (1 << 20), 3),
            idle_cgroup_anon_mib=round(stats["anon"] / (1 << 20), 3),
            idle_cgroup_kernel_mib=round(stats["kernel"] / (1 << 20), 3),
            idle_cgroup_file_mib=round(stats["file"] / (1 << 20), 3),
            idle_cgroup_swap_mib=round(int((cgroup / "memory.swap.current").read_text()) / (1 << 20), 3),
        )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for flag in ("remud", "firecracker", "disk", "profile", "csv"):
        parser.add_argument("--" + flag, type=lambda path: Path(path).resolve(), required=True)
    parser.add_argument("--baseline-remud", type=lambda path: Path(path).resolve(),
                        help="include an earlier remud binary in each round")
    parser.add_argument("--vms", type=int, default=20)
    parser.add_argument("--runs", type=int, default=4)
    parser.add_argument("--idle-seconds", type=float, default=20)
    parser.add_argument("--settle-seconds", type=float, default=5)
    parser.add_argument("--cpus", type=int, default=1)
    parser.add_argument("--memory", type=int, default=512)
    parser.add_argument("--tmp-dir", type=Path, default=Path("/var/tmp"))
    parser.add_argument("--cgroup-root", type=Path, default=Path("/sys/fs/cgroup"),
                        help="writable cgroup v2 parent with CPU and memory accounting")
    args = parser.parse_args()
    if min(args.vms, args.runs, args.cpus, args.memory, args.idle_seconds) <= 0 or args.settle_seconds < 0:
        parser.error("counts, memory and idle time must be positive; settling time cannot be negative")

    profile = json.loads(args.profile.read_text())
    for key in ("kernel", "initrd"):
        profile[key] = str((args.profile.parent / profile[key]).resolve())

    print(f"{platform.release()}, {args.vms} guests per group, {args.cpus} vCPU and "
          f"{args.memory} MiB per guest, {args.runs} repetitions per VMM", flush=True)
    variants = {"remu": args, "firecracker": args}
    if args.baseline_remud:
        baseline = argparse.Namespace(**vars(args))
        baseline.remud = args.baseline_remud
        variants["remu-baseline"] = baseline
    orders = list(permutations(variants))

    rows = []
    with args.csv.open("w", newline="") as dest:
        writer = None
        for run in range(1, args.runs + 1):
            for name in orders[(run - 1) % len(orders)]:
                row = sample_fleet(name, run, variants[name], profile)
                if writer is None:
                    writer = csv.DictWriter(dest, fieldnames=list(row))
                    writer.writeheader()
                writer.writerow(row)
                dest.flush()
                rows.append(row)
                print(json.dumps(row), flush=True)
    for name in variants:
        group = [row for row in rows if row["vmm"] == name]
        medians = {}
        for key in group[0]:
            if key not in ("vmm", "run"):
                values = [row[key] for row in group if row[key] is not None]
                if values:
                    medians[key] = statistics.median(values)
        print(f"{name} medians", json.dumps(medians), flush=True)


if __name__ == "__main__":
    main()
