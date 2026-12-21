#!/usr/bin/env python3
"""Exercise remud with Alpine disk and serial-enabled ISO fixtures on Linux KVM."""
import argparse
import base64
import contextlib
import http.server
import ipaddress
import json
import os
from pathlib import Path
import pty
import re
import socket
import struct
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request
import uuid


def expect(condition, message):
    if not condition:
        raise AssertionError(message)


def wait(predicate, message, seconds=45):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if result := predicate():
            return result
        time.sleep(0.04)
    raise AssertionError(message)


def port(kind=socket.SOCK_STREAM):
    with socket.socket(type=kind) as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def copy(source, dest):
    subprocess.run(["cp", "--sparse=always", "--reflink=auto", source, dest], check=True)


class Rig:
    def __init__(self, args, directory):
        self.args, self.directory = args, Path(directory)
        self.address = f"http://127.0.0.1:{port()}"
        self.state = self.directory / "snapshots"
        self.token = self.state / "api.token"
        self.process = None
        self.logs = {}
        self.cluster = "alpine-" + uuid.uuid4().hex[:12]

    def start_server(self):
        if not os.environ.get("REMU_DATABASE_URL"):
            raise RuntimeError("REMU_DATABASE_URL is required")
        command = [self.args.bin / "remud", "--role", "combined", "--listen", self.address.removeprefix("http://"),
                   "--node-listen", f"127.0.0.1:{port()}", "--cluster", self.cluster, "--node-name", "alpine",
                   "--snapshots", self.state]
        if getattr(self.args, "underlay_ip", None):
            command += ["--underlay-ip", self.args.underlay_ip]
        self.process = subprocess.Popen(command, cwd=self.directory)

        def ready():
            try:
                nodes = self.call(resource="/v1/nodes")
                return any(node["state"] == "ready" for node in nodes)
            except (OSError, urllib.error.URLError):
                if self.process.poll() is not None:
                    raise RuntimeError("remud exited during startup")
                return False
        wait(ready, "remud failed to start", 10)

    def stop_server(self):
        if self.process and self.process.poll() is None:
            self.process.terminate()
            self.process.wait(30)
            expect(self.process.returncode == 0, "remud shutdown failed")

    def call(self, suffix="", data=None, auth=True, raw=False, status=None, *, resource="/v1/vms", method=None, timeout=8):
        headers = {}
        if auth:
            headers["Authorization"] = "Bearer " + self.token.read_text().strip()
        if isinstance(data, dict):
            headers["Content-Type"] = "application/json"
            data = json.dumps(data).encode()
        request = urllib.request.Request(self.address + resource + suffix, data=data,
                                         headers=headers, method=method)
        try:
            with urllib.request.urlopen(request, timeout=timeout) as response:
                body = response.read()
                expect(status is None or status == response.status, f"expected HTTP {status}, got {response.status}")
                if raw:
                    return body.decode(errors="replace"), int(response.headers["X-Remu-Console-Offset"])
                return json.loads(body or b"null")
        except urllib.error.HTTPError as error:
            if error.code == status:
                return error.read()
            raise RuntimeError(f"{request.get_method()} {suffix}: HTTP {error.code}: {error.read()!r}") from error

    def cli(self, *args, **options):
        return subprocess.run(
            [self.args.bin / "remu", "--api-url", self.address, "--token-file", self.token, *args],
            cwd=self.directory, check=True, **options,
        )

    def make_vm(self, name, boot=None, snapshot=None, **network):
        payload = {"name": name, **network}
        payload.update({"boot": boot} if snapshot is None else {"snapshot_template_id": snapshot, "source_node": "alpine"})
        vm = self.call(data=payload, status=202, timeout=120 if snapshot else 8)["id"]
        self.logs[name] = vm
        self.state_is(vm, "running")
        return vm

    def state_is(self, vm, state, seconds=45):
        def check():
            value = self.call("/" + vm)
            if value["state"] == "failed" and state != "failed":
                raise RuntimeError(value["error"])
            return value["state"] == state
        wait(check, f"{vm} did not become {state}", seconds)

    def console(self, vm):
        return self.call(f"/{vm}/console", raw=True)[0]

    def send(self, vm, command):
        self.call(f"/{vm}/console", (command + "\r").encode(), status=204)

    def text(self, vm, pattern, seconds=45):
        try:
            return wait(lambda: re.search(pattern, self.console(vm)), f"{vm} did not print {pattern!r}", seconds)
        except AssertionError as error:
            state = self.call("/" + vm)
            raise AssertionError(f"{error}; {state}; serial tail:\n{self.console(vm)[-2200:]}") from error

    def login(self, vm, live=False):
        self.text(vm, r"login: ")
        self.send(vm, "root")
        if not live:
            self.text(vm, r"Password: ")
            self.send(vm, self.args.password_file.read_text().strip())
        self.text(vm, r":~# ")
        self.cmd(vm, "id -u", r"0")

    def cmd(self, vm, statement, output, seconds=45):
        # The marker appears only in executed output, never in the tty echo.
        marker = "R" + os.urandom(4).hex()
        self.send(vm, f"printf '\\n%s%s:' '{marker[:4]}' '{marker[4:]}'; {statement}")
        return self.text(vm, r"\n" + marker + ":" + output, seconds)

    def stop(self, vm):
        self.call(f"/{vm}/stop", {})
        self.state_is(vm, "stopped")

    def snapshot(self, vm, kind="full"):
        return self.call(f"/{vm}/snapshots", {"type": kind}, status=202)["id"]

    def snapshot_result(self, vm, ident):
        def check():
            status = self.call(f"/{vm}/snapshots/{ident}")
            if status["state"] == "failed":
                raise RuntimeError(status["error"])
            return status if status["state"] == "complete" else None
        return wait(check, f"snapshot {ident} did not complete", 90)

    def config(self, **kwargs):
        return dict(memory_mib=512, cpus=2, disk_controller="virtio-blk", nic="virtio-net", **kwargs)

    def profile_disk(self, name, args=None):
        image = self.directory / f"{name}.img"
        copy(self.args.disk, image)
        profile = json.loads(self.args.profile.read_text())
        for key in ["kernel", "initrd"]:
            profile[key] = str((self.args.profile.parent / profile[key]).resolve())
        if args is not None:
            profile["args"] = args
        image.with_suffix(".img.boot.json").write_text(json.dumps(profile))
        return image

    def expect_dns(self, vm):
        lan = self.call("/" + vm)["lan"]
        gateway = ipaddress.IPv4Network(lan["cidr"]).network_address + 1
        self.cmd(vm, f"nslookup example.com {gateway} | grep -q 'Name:' && echo OK", r"OK", 20)

    def function_checks(self):
        self.call(auth=False, status=401)
        self.call(data={"boot": {"cpus": 17}}, status=400)
        self.call(data={"boot": {"memory_mib": 65537}}, status=400)
        self.call(data={"snapshot_id": "../../x"}, status=400)
        self.call(data={"boot": {"unexpected": True}}, status=422)
        self.cli("disk", "create", "--size", "1", "blank.img", stdout=subprocess.DEVNULL)
        blank = self.directory / "blank.img"
        expect(blank.stat().st_size == 1 << 30 and blank.stat().st_blocks <= 8, "expected sparse 1 GiB image")
        result = subprocess.run([self.args.bin / "remu", "disk", "create", "--size", "1", blank],
                                capture_output=True)
        expect(result.returncode != 0, "disk creation overwrote an existing image")
        print("PASS REST validation, authentication and sparse RAW CLI", flush=True)

        image = self.profile_disk("fast")
        vm = self.make_vm("fast", self.config(disk=str(image), fast_boot=True, free_page_reporting=True, no_network=True))
        self.login(vm)
        self.cmd(vm, "grep -c '^processor' /proc/cpuinfo", "2")
        self.cmd(vm, "test -b /dev/vda && echo OK", "OK")
        self.send(vm, "modprobe virtio_balloon; sync; echo 3 >/proc/sys/vm/drop_caches; dd if=/dev/zero of=/dev/shm/report bs=1M count=120; rm /dev/shm/report")
        pages = wait(lambda: self.call("/" + vm).get("reported_pages"), "Alpine returned no free pages", 20)
        print(f"PASS direct/fast boot, SMP, VirtIO, free-page reporting ({pages} pages)", flush=True)

        self.cli("vm", "list", stdout=subprocess.DEVNULL)
        self.cli("vm", "status", vm, stdout=subprocess.DEVNULL)
        self.cli("vm", "console", "--log", vm, stdout=subprocess.DEVNULL)
        self.cli("vm", "send", vm, "true")
        master, slave = pty.openpty()
        try:
            console = subprocess.Popen(
                [self.args.bin / "remu", "--api-url", self.address, "--token-file", self.token, "vm", "console", vm],
                stdin=slave, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE
            )
            wait(lambda: not (termios_flags(slave) & 2), "console did not enter raw mode", 5)
            os.write(master, b"printf 'PTY:%s\\n' ready\r")
            self.text(vm, r"\nPTY:ready")
            os.write(master, b"\x1d")
            expect(console.wait(5) == 0, "Ctrl+] failed to detach")
            self.state_is(vm, "running")
        finally:
            if console.poll() is None:
                console.kill()
                console.wait()
            os.close(master)
            os.close(slave)
        print("PASS CLI serial I/O, console offsets and Ctrl+] detach", flush=True)

        self.call(f"/{vm}/snapshots", {"type": "incremental"}, status=409)
        self.cmd(vm, "export REMU_MEMORY=first; echo first >/root/remu-snapshot; sync; echo SAVED", "SAVED")
        self.cli("vm", "pause", vm, stdout=subprocess.DEVNULL)
        self.call(f"/{vm}/console", b"true\r", status=409)
        full = self.cli("vm", "snapshot", "--no-wait", vm, capture_output=True, text=True).stdout.strip()
        self.snapshot_result(vm, full)
        self.state_is(vm, "paused")
        self.cli("vm", "resume", vm, stdout=subprocess.DEVNULL)
        self.cmd(vm, "export REMU_MEMORY=second; echo second >/root/remu-snapshot; sync; echo SAVED", "SAVED")
        delta = self.cli("vm", "snapshot", "--incremental", vm, capture_output=True, text=True).stdout.strip()
        result = self.snapshot_result(vm, delta)
        expect(result["parent"] == full and 0 < result["delta"]["memory_bytes"] < 512 << 20
               and 0 < result["delta"]["disk_bytes"] < 4 << 30, "invalid incremental payload")
        self.cli("vm", "snapshot-status", vm, delta, stdout=subprocess.DEVNULL)
        self.cli("vm", "stop", vm, stdout=subprocess.DEVNULL)
        for clone_name, snapshot_id, word in (("full", full, "first"), ("delta", delta, "second")):
            clone = self.make_vm(clone_name, snapshot=snapshot_id)
            self.login(clone)
            self.cmd(clone, "cat /root/remu-snapshot", word)
            self.stop(clone)
        self.call(f"/{clone}/snapshots/{full}/restore", {}, status=409)
        for snapshot_id, word in ((full, "first"), (delta, "second")):
            restored = self.call(f"/{vm}/snapshots/{snapshot_id}/restore", {}, status=202)
            expect(restored["id"] == vm, "restore changed VM identity")
            self.state_is(vm, "running", 90)
            expect(self.call("/" + vm)["snapshot_base"] == snapshot_id, "incorrect restored snapshot base")
            self.cmd(vm, "printf '%s ' \"$REMU_MEMORY\"; cat /root/remu-snapshot", f"{word} {word}")
            self.cmd(vm, "echo changed >/root/remu-snapshot; export REMU_MEMORY=changed; sync; echo OK", "OK")
            self.stop(vm)
        self.call(f"/{vm}/start", {}, status=202)
        self.state_is(vm, "running")
        self.login(vm)
        self.cmd(vm, "cat /root/remu-snapshot", "changed")
        self.stop(vm)
        print("PASS same-VM full/incremental restore, live RAM and persistent disk, cold start and foreign snapshot rejection", flush=True)
        print("PASS full/incremental checkpoints and independent cold-boot disk templates", flush=True)

        idle = self.profile_disk("idle")
        vm = self.make_vm("idle", self.config(disk=str(idle), fast_boot=True, no_network=True))
        self.login(vm)
        time.sleep(0.1)
        self.cli("vm", "pause", vm, stdout=subprocess.DEVNULL)
        self.cli("vm", "resume", vm, stdout=subprocess.DEVNULL)
        self.cmd(vm, "printf '%s\\n' idle-wakeup", "idle-wakeup")
        self.cmd(vm, "test $(cut -c30 /sys/block/vda/device/features) = 1 && echo EVENT_IDX",
                 "EVENT_IDX")
        self.cmd(vm, "dd if=/dev/zero of=/root/event-idx bs=1M count=8 2>/dev/null && sync "
                     "&& test $(wc -c </root/event-idx) = 8388608 "
                     "&& sha256sum /root/event-idx", "2daeb1f36095b44b318410b3f4e8b5d989dcc7bb023d1426c492dab0a3053e74")
        snap = self.snapshot(vm)
        self.snapshot_result(vm, snap)
        self.stop(vm)
        print("PASS EVENT_IDX block read/write/flush and console and lifecycle wakeups with networking disabled", flush=True)

    def boot_checks(self):
        for firmware in ("bios", "uefi"):
            disk = self.directory / f"install-{firmware}.img"
            vm = self.make_vm("iso-" + firmware, self.config(
                cdrom=str(self.args.iso), seed=str(self.args.seed), order="cdrom",
                disk=str(disk), create_disk_gib=1, firmware=firmware))
            self.login(vm, live=True)
            self.cmd(vm, "test -b /dev/sr0 && test -b /dev/sr1 && test -b /dev/vda && echo OK", "OK")
            self.cmd(vm, "mkdir -p /mnt/remu-seed; mount -o ro /dev/sr1 /mnt/remu-seed && ls /mnt/remu-seed | grep -q meta-data && echo OK", "OK")
            self.send(vm, "poweroff")
            self.state_is(vm, "stopped")
        print("PASS SeaBIOS/OVMF El Torito, sparse create-on-boot, second ATAPI ISO and guest poweroff", flush=True)

        bios = self.directory / "bios.img"
        copy(self.args.bios_disk, bios)
        vm = self.make_vm("bios-disk", dict(
            disk=str(bios), bios=str(self.args.bios_rom), firmware="bios", disk_controller="ide",
            memory_mib=3072, cpus=3, nic="virtio-net"))
        self.login(vm)
        self.cmd(vm, r"test -b /dev/sda && grep -q 'MemTotal: *[23][0-9]\{6\} kB' /proc/meminfo && echo OK", "OK")
        self.cmd(vm, "grep -c '^processor' /proc/cpuinfo", "3")
        self.cmd(vm, "ip -4 -o addr show dev eth0", rf".*{re.escape(self.call('/' + vm)['lan']['address'])}/24")
        self.expect_dns(vm)
        self.cmd(vm, "echo ide-dma >/root/remu-ide; sync; cat /root/remu-ide", "ide-dma")
        self.send(vm, "reboot -f")
        wait(lambda: self.console(vm).count(" login: ") > 1, "guest reboot did not boot again")
        self.stop(vm)
        print("PASS BIOS disk boot, custom SeaBIOS, IDE read/write, high RAM, non-power-of-two SMP and reboot", flush=True)

        vm = self.make_vm("rtl8139", dict(
            cdrom=str(self.args.standard_iso), firmware="bios", order="cdrom",
            memory_mib=512, cpus=1, nic="rtl8139"))
        self.login(vm, live=True)
        self.cmd(vm, "ip link set eth0 up && udhcpc -i eth0 -q -n >/dev/null 2>&1 && ip -4 -o addr show dev eth0",
                 rf".*{re.escape(self.call('/' + vm)['lan']['address'])}/24")
        self.expect_dns(vm)
        self.stop(vm)
        print("PASS RTL8139 DMA, DHCP and DNS with Alpine Standard", flush=True)

        uefi = self.directory / "uefi.img"
        copy(self.args.uefi_disk, uefi)
        vm = self.make_vm("uefi-disk", self.config(disk=str(uefi), firmware="uefi", no_network=True,
                                                   debug_firmware=False), exit_on_reboot=True)
        self.login(vm)
        self.cmd(vm, "test -d /sys/firmware/efi && ! test -e /sys/class/net/eth0 && echo OK", "OK")
        self.send(vm, "reboot -f")
        self.state_is(vm, "stopped")
        expect(uefi.with_suffix(".img.uefi-vars.fd").stat().st_size == 540672, "UEFI variable storage missing")
        self.make_vm("missing-profile", self.config(disk=str(uefi), firmware="uefi", fast_boot=True, no_network=True))
        vm = self.logs["missing-profile"]
        self.text(vm, r"fast boot failed.*retrying with uefi")
        self.text(vm, r"login: ")
        self.stop(vm)
        bad = self.profile_disk("bad-profile", "root=UUID=00000000-0000-0000-0000-000000000000 rootdelay=1 panic=0")
        vm = self.make_vm("bad-profile", self.config(disk=str(bad), firmware="uefi", fast_boot=True, no_network=True))
        self.text(vm, r"fast boot failed.*retrying with uefi", 50)
        self.text(vm, r"login: ")
        self.stop(vm)
        print("PASS OVMF disk, persistent variables, networking disabled, exit-on-reboot and both fast-boot fallback paths", flush=True)

def termios_flags(fd):
    import termios
    return termios.tcgetattr(fd)[3]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("bin", "disk", "profile", "uefi-disk", "bios-disk", "bios-rom", "iso", "standard-iso", "seed", "password-file"):
        parser.add_argument("--" + name, type=lambda value: Path(value).resolve(), required=True)
    parser.add_argument("--underlay-ip", help="registered IPv4 underlay for networked boot checks")
    parser.add_argument("--work-dir", type=Path, help="save the test directory instead of removing it")
    parser.add_argument("--only", choices=("function", "boot"))
    args = parser.parse_args()

    with contextlib.ExitStack() as cleanup:
        if args.work_dir:
            args.work_dir.mkdir(mode=0o700, exist_ok=False)
            work = args.work_dir
        else:
            work = cleanup.enter_context(tempfile.TemporaryDirectory(prefix="remu-alpine-"))
        rig = Rig(args, work)
        cleanup.callback(rig.stop_server)
        rig.start_server()
        if args.only in (None, "function"):
            rig.function_checks()
        if args.only in (None, "boot"):
            if not args.underlay_ip:
                parser.error("--underlay-ip is required for networked boot checks")
            rig.boot_checks()


if __name__ == "__main__":
    main()
