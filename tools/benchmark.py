#!/usr/bin/env python3
"""Compare remud and Firecracker with the same installed Alpine image."""
import argparse
import contextlib
import csv
import errno
import http.client
import json
import math
import os
from pathlib import Path
import platform
import pty
import re
import socket
import statistics
import subprocess
import tempfile
import time
import urllib.request
import uuid


HZ = os.sysconf("SC_CLK_TCK")


def sample_cpu(pid):
    fields = Path(f"/proc/{pid}/stat").read_text().rsplit(") ", 1)[1].split()
    return (int(fields[11]) + int(fields[12])) / HZ


def sample_io_pressure():
    try:
        for line in Path("/proc/pressure/io").read_text().splitlines():
            if line.startswith("some "):
                return int(line.rsplit(" total=", 1)[1])
    except OSError:
        pass
    return None


def sample_memory(pid):
    rollup = Path(f"/proc/{pid}/smaps_rollup").read_text()
    return {name: int(re.search(rf"^{name}:\s+(\d+)", rollup, re.M)[1]) for name in ("Pss", "Rss")}


def wait_until(predicate, label, timeout=45, interval=0.004):
    limit = time.monotonic() + timeout
    while time.monotonic() < limit:
        if result := predicate():
            return result
        time.sleep(interval)
    raise TimeoutError(label)


class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, path):
        super().__init__("localhost", timeout=5)
        self.path = path

    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(self.timeout)
        self.sock.connect(str(self.path))


class Guest:
    def __init__(self):
        self.history = bytearray()

    def expect(self, pattern, timeout=45, from_offset=0):
        return wait_until(
            lambda: self._match(pattern, from_offset),
            f"guest did not print {pattern!r}", timeout,
        )

    def boot_timings(self, started, acknowledged):
        deadline = acknowledged + 45
        last_poll = acknowledged
        max_poll_gap = 0
        first_serial = None
        openrc = None
        while time.perf_counter() < deadline:
            self.history.extend(self.read())
            now = time.perf_counter()
            max_poll_gap = max(max_poll_gap, now - last_poll)
            last_poll = now
            if self.history and first_serial is None:
                first_serial = now
            if openrc is None and b"OpenRC" in self.history:
                openrc = now
            if b"login: " in self.history:
                return dict(
                    boot_ms=round((now - started) * 1000, 2),
                    start_ack_ms=round((acknowledged - started) * 1000, 2),
                    first_serial_ms=round((first_serial - started) * 1000, 2),
                    openrc_ms=round((openrc - started) * 1000, 2) if openrc else None,
                    console_poll_max_gap_ms=round(max_poll_gap * 1000, 2),
                )
            time.sleep(0.004)
        raise TimeoutError("guest did not print a login prompt")

    def _match(self, pattern, position):
        self.history.extend(self.read())
        return re.search(pattern, self.history[position:])

    def run(self, command, result):
        tag = os.urandom(5).hex().encode()
        offset = len(self.history)
        self.write(b"printf '\\n%s%s:' '" + tag[:5] + b"' '" + tag[5:] + b"'; " + command + b"\r")
        return self.expect(rb"\n" + tag + b":" + result, from_offset=offset)

    def login(self, secret):
        self.write(b"root\r")
        self.expect(rb"Password: ")
        self.write(secret + b"\r")
        self.expect(rb":~# ")
        self.run(b"id -u", rb"0")

    def workloads(self):
        result = self.run(
            b"read start idle </proc/uptime; dd if=/dev/zero bs=1M count=256 2>/dev/null "
            b"| sha256sum >/dev/null; read end idle </proc/uptime; printf '%s %s\\n' \"$start\" \"$end\"",
            rb"([0-9]+\.[0-9]{2}) ([0-9]+\.[0-9]{2})\r*\n",
        )
        hash_seconds = float(result[2]) - float(result[1])
        result = self.run(
            b"read start idle </proc/uptime; "
            b"dd if=/dev/zero of=/root/remu-benchmark.dat bs=1M count=128 >/dev/null 2>&1 "
            b"&& read written idle </proc/uptime && sync && read end idle </proc/uptime "
            b"&& printf '%s %s %s\\n' \"$start\" \"$written\" \"$end\"",
            rb"([0-9]+\.[0-9]{2}) ([0-9]+\.[0-9]{2}) ([0-9]+\.[0-9]{2})\r*\n",
        )
        start, written, end = (float(value) for value in result.groups())
        if end <= start:
            raise ValueError("disk workload was below the guest clock resolution")
        return dict(
            sha256_256mib_seconds=round(hash_seconds, 3),
            write_128mib_seconds=round(written - start, 3),
            sync_seconds=round(end - written, 3),
            sync_write_mib_s=round(128 / (end - start), 2),
        )


class Remu(Guest):
    def __init__(self, args, directory, disk, profile, cleanup, *, snapshots=None):
        super().__init__()
        root = snapshots if snapshots is not None else directory / "snapshots"
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
        address = f"127.0.0.1:{port}"
        if not os.environ.get("REMU_DATABASE_URL"):
            raise RuntimeError("REMU_DATABASE_URL is required")
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            node = f"127.0.0.1:{sock.getsockname()[1]}"
        self.vmm = cleanup.enter_context(subprocess.Popen(
            [args.remud, "--role", "combined", "--listen", address, "--node-listen", node, "--cluster", "benchmark-" + uuid.uuid4().hex[:12], "--node-name", "benchmark", "--snapshots", root], stderr=subprocess.DEVNULL))
        cleanup.callback(stop_process, self.vmm)
        self.addr = "http://" + address
        self.token = root / "api.token"
        self.offset = 0
        self.profile = dict(
            kernel=profile["kernel"], initrd=profile["initrd"], append=profile["args"],
            memory_mib=args.memory, cpus=args.cpus, disk=str(disk),
            disk_controller="virtio-blk", no_network=True,
        )

        def ready():
            if not self.token.is_file():
                return False
            try:
                nodes,_=self.http("/v1/nodes")
                return any(node["state"]=="ready" for node in json.loads(nodes))
            except OSError:
                return False
        wait_until(ready, "remud REST server failed to start", 10)

    def http(self, path, data=None):
        request = urllib.request.Request(self.addr + path, data=data, headers={
            "Authorization": "Bearer " + self.token.read_text().strip(),
        })
        with urllib.request.urlopen(request, timeout=5) as response:
            return response.read(), response.headers

    def start(self):
        data, _ = self.http("/v1/vms", json.dumps({"name":"benchmark","boot": self.profile}).encode())
        self.vm = "/v1/vms/" + json.loads(data)["id"]

    def read(self):
        data, headers = self.http(f"{self.vm}/console?offset={self.offset}")
        self.offset = int(headers["X-Remu-Console-Offset"])
        return data

    def write(self, data):
        self.http(self.vm + "/console", data)

    def stop(self):
        self.http(self.vm + "/stop", b"{}")
        wait_until(lambda: json.loads(self.http(self.vm)[0])["state"] == "stopped", "remu stop", 10)


class Firecracker(Guest):
    def __init__(self, args, directory, disk, profile, cleanup, *, configure=True):
        super().__init__()
        self.path = (directory / "fc.sock").resolve()
        master, slave = pty.openpty()
        self.serial = master
        os.set_blocking(master, False)
        cleanup.callback(os.close, master)
        self.vmm = cleanup.enter_context(subprocess.Popen(
            [args.firecracker, "--api-sock", self.path], stdin=slave,
            stdout=slave, stderr=subprocess.DEVNULL, cwd=directory,
        ))
        os.close(slave)
        cleanup.callback(stop_process, self.vmm)
        wait_until(lambda: self.path.exists(), "Firecracker API socket", 10)
        if not configure:
            return
        self.put("/machine-config", {"vcpu_count": args.cpus, "mem_size_mib": args.memory})
        self.put("/boot-source", {"kernel_image_path": profile["kernel"], "initrd_path": profile["initrd"],
                                 "boot_args": "console=ttyS0,115200n8 " + profile["args"]})
        self.put("/drives/rootfs", {
            "drive_id": "rootfs", "path_on_host": os.path.relpath(disk, directory),
            "is_root_device": False, "is_read_only": False, "cache_type": "Writeback",
        })

    def put(self, path, data):
        self.request("PUT", path, data)

    def request(self, method, path, data):
        with contextlib.closing(UnixHTTP(self.path)) as conn:
            conn.request(method, path, body=json.dumps(data), headers={"Content-Type": "application/json"})
            response = conn.getresponse()
            if response.status != 204:
                raise RuntimeError(f"Firecracker {path}: {response.status} {response.read()!r}")

    def start(self):
        self.put("/actions", {"action_type": "InstanceStart"})

    def read(self):
        try:
            return os.read(self.serial, 65536)
        except BlockingIOError:
            return b""
        except OSError as error:
            if error.errno == errno.EIO and self.vmm.poll() is None:
                return b""
            raise

    def write(self, data):
        os.write(self.serial, data)

    def stop(self):
        stop_process(self.vmm)


def stop_process(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def sample(name, number, impl, args, profile, password):
    with tempfile.TemporaryDirectory(prefix="remu-bench-", dir=args.tmp_dir) as tmp:
        with contextlib.ExitStack() as cleanup:
            directory = Path(tmp)
            disk = directory / "root.img"
            subprocess.run(["cp", "--sparse=always", "--reflink=auto", args.disk, disk], check=True)
            if args.sync_copy:
                with disk.open("rb+") as image:
                    os.fsync(image.fileno())

            guest = impl(args, directory, disk, profile, cleanup)
            pid = guest.vmm.pid
            baseline = None if args.boot_only else sample_memory(pid)
            cpu = sample_cpu(pid)
            pressure_before = sample_io_pressure()
            begin = time.perf_counter()
            try:
                guest.start()
                timings = guest.boot_timings(begin, time.perf_counter())
            except Exception as error:
                serial = guest.history[-3000:]
                raise RuntimeError(f"{name} boot failed: {error}; serial tail: {serial!r}") from error
            timings["boot_cpu_ms"] = round((sample_cpu(pid) - cpu) * 1000, 2)
            pressure_after = sample_io_pressure()
            timings["host_io_some_ms"] = (
                round((pressure_after - pressure_before) / 1000, 2)
                if pressure_before is not None and pressure_after is not None else None
            )
            row = dict(vmm=name, run=number, **timings)
            if args.boot_only:
                guest.stop()
                return row
            time.sleep(0.25)
            memory = sample_memory(pid)
            idle_begin = time.perf_counter()
            idle_cpu = sample_cpu(pid)
            time.sleep(1)
            idle_pct = (sample_cpu(pid) - idle_cpu) / (time.perf_counter() - idle_begin) * 100
            try:
                guest.login(password)
                workloads = guest.workloads()
            except Exception as error:
                serial = bytes(guest.history[-3000:]).replace(password, b"<redacted>")
                raise RuntimeError(f"{name} workload failed: {error}; serial tail: {serial!r}") from error
            guest.stop()
            return dict(
                row, rss_kib=memory["Rss"], pss_kib=memory["Pss"],
                delta_pss_kib=memory["Pss"] - baseline["Pss"],
                idle_cpu_pct=round(idle_pct, 2), **workloads,
            )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for flag in ("remud", "firecracker", "disk", "profile", "csv"):
        parser.add_argument("--" + flag, type=lambda path: Path(path).resolve(), required=True)
    parser.add_argument("--password-file", type=Path, help="guest root password for workload runs")
    parser.add_argument("--baseline-remud", type=lambda path: Path(path).resolve(),
                        help="interleave an earlier remud binary in the same benchmark")
    parser.add_argument("--tmp-dir", type=Path, default=Path("/var/tmp"))
    parser.add_argument("--runs", type=int, default=10)
    parser.add_argument("--boot-only", action="store_true", help="stop each VM at the serial login prompt")
    parser.add_argument("--sync-copy", action="store_true", help="fsync each disk copy before starting the VM")
    parser.add_argument("--cpus", type=int, default=1)
    parser.add_argument("--memory", type=int, default=512)
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")
    if not args.boot_only and args.password_file is None:
        parser.error("--password-file is required for workload runs")
    profile = json.loads(args.profile.read_text())
    for key in ("kernel", "initrd"):
        profile[key] = str((args.profile.parent / profile[key]).resolve())
    password = b"" if args.boot_only else args.password_file.read_bytes().strip()
    if not args.boot_only and not password:
        parser.error("--password-file is empty")
    mode = "boot only" if args.boot_only else "boot and guest workloads"
    print(f"{platform.release()}, {args.cpus} vCPU, {args.memory} MiB, "
          f"{args.runs} samples per VMM, {mode}, disk copy fsync={args.sync_copy}")
    methods = [("remu", Remu, args), ("firecracker", Firecracker, args)]
    if args.baseline_remud:
        baseline = argparse.Namespace(**vars(args))
        baseline.remud = args.baseline_remud
        methods.insert(0, ("remu-baseline", Remu, baseline))
    rows = []
    for number in range(0, args.runs + 1):
        shift = (number - 1) % len(methods)
        for name, impl, config in methods[shift:] + methods[:shift]:
            row = sample(name, number, impl, config, profile, password)
            if number:
                rows.append(row)
            print("warmup" if not number else f"run {number}", json.dumps(row), flush=True)
    with args.csv.open("w", newline="") as dest:
        writer = csv.DictWriter(dest, fieldnames=list(rows[0]))
        writer.writeheader()
        writer.writerows(rows)
    for name, _, _ in methods:
        runs = [row for row in rows if row["vmm"] == name]
        medians = {}
        for key in runs[0]:
            if key not in ("vmm", "run"):
                values = [row[key] for row in runs if row[key] is not None]
                if values:
                    medians[key] = statistics.median(values)
        times = sorted(row["boot_ms"] for row in runs)
        medians["boot_p95_ms"] = times[math.ceil(len(times) * 0.95) - 1]
        print(name, json.dumps(medians))


if __name__ == "__main__":
    main()
