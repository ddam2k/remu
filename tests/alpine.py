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

    def start_server(self):
        self.process = subprocess.Popen(
            [self.args.bin / "remud", "--role", "standalone", "--listen", self.address.removeprefix("http://"),
             "--snapshots", self.state],
            cwd=self.directory,
        )

        def ready():
            try:
                self.call()
                return True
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

    def call(self, suffix="", data=None, auth=True, raw=False, status=None, *, resource="/v1/vms", method=None):
        headers = {}
        if auth:
            headers["Authorization"] = "Bearer " + self.token.read_text().strip()
        if isinstance(data, dict):
            headers["Content-Type"] = "application/json"
            data = json.dumps(data).encode()
        request = urllib.request.Request(self.address + resource + suffix, data=data,
                                         headers=headers, method=method)
        try:
            with urllib.request.urlopen(request, timeout=8) as response:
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
        payload.update({"boot": boot} if snapshot is None else {"snapshot_id": snapshot})
        vm = self.call(data=payload, status=202)["id"]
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
        self.call(data={"boot": {"unexpected": True}}, status=400)
        self.cli("disk", "create", "--size", "1", "blank.img", stdout=subprocess.DEVNULL)
        blank = self.directory / "blank.img"
        expect(blank.stat().st_size == 1 << 30 and blank.stat().st_blocks <= 8, "expected sparse 1 GiB image")
        result = subprocess.run([self.args.bin / "remu", "disk", "create", "--size", "1", blank],
                                capture_output=True)
        expect(result.returncode != 0, "disk creation overwrote an existing image")
        print("PASS REST validation, authentication and sparse RAW CLI", flush=True)

        image = self.profile_disk("fast")
        tcp_port, udp_port = port(), port(socket.SOCK_DGRAM)
        vm = self.make_vm("fast", self.config(disk=str(image), fast_boot=True, free_page_reporting=True),
                          hostfwd=[f"tcp:{tcp_port}-:29173", f"udp:{udp_port}-:29174"])
        self.login(vm)
        self.cmd(vm, "grep -c '^processor' /proc/cpuinfo", "2")
        self.cmd(vm, "ip -4 -o addr show dev eth0", rf".*{re.escape(self.call('/' + vm)['lan']['address'])}/24")
        self.cmd(vm, "ping -c 1 -W 2 10.42.0.1 | grep '1 packets received'", "1 packets transmitted, 1 packets received")
        self.expect_dns(vm)
        self.cmd(vm, "test -b /dev/vda && test -e /sys/bus/pci/devices/0000:00:05.0 && echo OK", "OK")
        self.send(vm, "modprobe virtio_balloon; sync; echo 3 >/proc/sys/vm/drop_caches; dd if=/dev/zero of=/dev/shm/report bs=1M count=120; rm /dev/shm/report")
        pages = wait(lambda: self.call("/" + vm).get("reported_pages"), "Alpine returned no free pages", 20)
        print(f"PASS direct/fast boot, SMP, VirtIO, DHCP/DNS/ICMP and free-page reporting ({pages} pages)", flush=True)

        with contextlib.ExitStack() as cleanup:
            class Handler(http.server.BaseHTTPRequestHandler):
                def do_GET(self):
                    self.send_response(200); self.end_headers(); self.wfile.write(b"host-nat-ok\n")
                def log_message(self, *_):
                    pass
            httpd = cleanup.enter_context(http.server.HTTPServer(("127.0.0.1", 0), Handler))
            threading.Thread(target=httpd.serve_forever, daemon=True).start()
            cleanup.callback(httpd.shutdown)
            self.cmd(vm, f"wget -qO- http://10.42.0.1:{httpd.server_port}/", "host-nat-ok")
            self.guest_echo(vm)

            def guest_tcp():
                try:
                    with socket.create_connection(("127.0.0.1", tcp_port), timeout=1) as sock:
                        sock.sendall(b"guest-tcp-ok")
                        return sock.recv(64) == b"guest-tcp-ok"
                except OSError:
                    return False
            wait(guest_tcp, "inbound TCP forwarding did not work", 12)

            def guest_udp():
                with socket.socket(type=socket.SOCK_DGRAM) as sock:
                    sock.settimeout(0.5)
                    sock.sendto(b"guest-udp-ok", ("127.0.0.1", udp_port))
                    try:
                        return sock.recv(64) == b"guest-udp-ok"
                    except TimeoutError:
                        return False
            wait(guest_udp, "inbound UDP forwarding did not work", 12)
        print("PASS NAT TCP and TCP/UDP host forwarding", flush=True)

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

        invalid = self.call(data={"name": "same-disk", "boot": self.config(disk=str(image), fast_boot=True)})["id"]
        self.state_is(invalid, "failed")
        expect("lock writable disk" in self.call("/" + invalid)["error"], "disk lock was bypassed")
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
        self.stop_server()
        self.start_server()

        a = self.make_vm("full", snapshot=full)
        b = self.cli("vm", "restore", "--name", "delta-a", delta, capture_output=True, text=True).stdout.strip()
        c = self.make_vm("delta-b", snapshot=delta)
        for clone, word in [(a, "first"), (b, "second"), (c, "second")]:
            self.cmd(clone, """printf '%s:%s\\n' "$REMU_MEMORY" "$(cat /root/remu-snapshot)" """, f"{word}:{word}")
        self.cmd(b, "echo private >/root/remu-snapshot; sync; cat /root/remu-snapshot", "private")
        self.cmd(c, "cat /root/remu-snapshot", "second")
        branch = self.snapshot(b, "incremental")
        expect(self.snapshot_result(b, branch)["parent"] == delta, "restore did not seed incremental tracking")
        d = self.make_vm("branch", snapshot=branch)
        self.cmd(d, "cat /root/remu-snapshot", "private")
        for clone in (a, b, c, d):
            self.stop(clone)
        print("PASS pause/resume, full/incremental checkpoints, restart, branching, concurrent COW restore and disk locking", flush=True)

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

    def autoscale_check(self):
        def api(suffix="", **kwargs):
            return self.call(suffix, resource="/v1/autoscale", **kwargs)

        group_name = "echo"

        def status():
            return api(f"/{group_name}")

        def exchange(sock, data):
            sock.sendall(data)
            sock.shutdown(socket.SHUT_WR)
            reply = b""
            while chunk := sock.recv(4096):
                reply += chunk
            expect(reply == data, f"incorrect reply: {reply!r} for {data!r}")

        image = self.profile_disk("autoscale")
        template = self.config(disk=str(image), fast_boot=True)
        vm = self.make_vm("autoscale-template", template)
        self.login(vm)
        self.guest_echo(vm)
        self.cmd(vm, "mkdir -p /usr/local/bin /etc/local.d && "
                 "install -m 755 /tmp/remu-echo /usr/local/bin/remu-echo && "
                 "printf '%s\\n' '#!/bin/sh' '(sleep 1; exec /usr/local/bin/remu-echo) >/dev/null 2>&1 &' "
                 ">/etc/local.d/remu-echo.start && chmod +x /etc/local.d/remu-echo.start && sync && echo READY",
                 "READY")
        self.stop(vm)

        before = {path.name for path in self.state.glob("snap-*")}
        options = dict(name="echo", listen="127.0.0.1:0", guest_port=29173,
                       min=0, max=3, connections_per_second=3, idle_timeout_secs=4,
                       request_timeout_secs=25, boot=template)
        api(auth=False, status=401)
        api(data={**options, "min": 4}, status=400)
        group = api(data=options, status=201)
        api(data=options, status=409)
        expect(not group["instances"] and not group["snapshot_id"], "min=0 launched a VM")
        endpoint = ("127.0.0.1", int(group["listen"].rsplit(":", 1)[1]))

        with socket.create_connection(endpoint, timeout=25) as cold:
            payload = b"held before first cold boot"
            cold.sendall(payload)
            cold.shutdown(socket.SHUT_WR)
            cold.settimeout(0.2)
            try:
                early = cold.recv(4096)
            except TimeoutError:
                early = None
            expect(early is None, f"cold connection forwarded before the service started: {early!r}")
            cold.settimeout(25)
            reply = b""
            while chunk := cold.recv(4096):
                reply += chunk
            expect(reply == payload, f"initial connection was not held: {reply!r}")
        first = wait(lambda: status()["instances"] or None, "initial VM missing")
        expect(len(first) == 1, f"single request created extra VMs: {first}")
        self.call(f"/{first[0]['id']}/stop", {}, status=409)

        def burst(count=12, timeout=25):
            with contextlib.ExitStack() as cleanup:
                clients = [cleanup.enter_context(socket.create_connection(endpoint, timeout=timeout))
                           for _ in range(count)]
                messages = [f"burst-{index}".encode() for index in range(len(clients))]
                for client, payload in zip(clients, messages):
                    client.sendall(payload)
                    client.shutdown(socket.SHUT_WR)
                for client, payload in zip(clients, messages):
                    reply = b""
                    while chunk := client.recv(4096):
                        reply += chunk
                    expect(reply == payload, f"burst data was lost: {reply!r} for {payload!r}")

        def ready():
            members = status()["instances"]
            expect(len(members) <= 3, "group exceeded its maximum")
            if len(members) == 3 and all(member["ready"] for member in members):
                return True
            burst()
            return False

        try:
            wait(ready, "sustained demand did not reach three ready replicas", 25)
        except AssertionError as error:
            raise AssertionError(f"{error}, last group status: {status()}") from error

        with socket.create_connection(endpoint, timeout=25) as active:
            wait(lambda: status()["active"] == 1, "open connection was not assigned", 5)
            time.sleep(4.3)
            expect(status()["instances"], "idle timeout stopped the VM with an active client")
            exchange(active, b"active session survives the idle timeout")

        def zero():
            current = status()
            return current if not current["instances"] and current["snapshot_id"] else None

        sleeping = wait(zero, "first idle period did not save a snapshot and stop all VMs", 20)
        snapshot = sleeping["snapshot_id"]
        expect({path.name for path in self.state.glob("snap-*")} - before == {snapshot},
               "scale-to-zero did not save exactly one snapshot")
        with socket.create_connection(endpoint, timeout=25) as client:
            exchange(client, b"held across snapshot restore")
        awake = wait(lambda: status()["instances"] or None, "demand did not restore a VM", 10)
        expect(len(awake) == 1 and awake[0]["id"] != first[0]["id"], "wake did not create one new VM")
        sleeping = wait(zero, "second idle period did not stop the restored VM", 15)
        expect(sleeping["snapshot_id"] == snapshot and
               {path.name for path in self.state.glob("snap-*")} - before == {snapshot},
               "scale-to-zero wrote another snapshot")
        self.cli("autoscale", "delete", "echo")
        api("/echo", status=404)
        try:
            with socket.create_connection(endpoint, timeout=2):
                raise AssertionError("deleted listener still accepts connections")
        except ConnectionRefusedError:
            pass

        group_name = "scale-in"
        reduced = {**options, "name": group_name, "scale_in_delay_secs": 2, "snapshot_id": snapshot}
        del reduced["boot"]
        api(data={**reduced, "scale_in_delay_secs": 0}, status=400)
        group = api(data=reduced, status=201)
        expect(group["scale_in_delay_secs"] == 2, "REST did not set the scale-in delay")
        endpoint = ("127.0.0.1", int(group["listen"].rsplit(":", 1)[1]))
        wait(ready, "snapshot group did not scale out to three ready VMs", 20)
        wait(lambda: status()["active"] == 0, "burst connections did not finish", 5)

        def attempt():
            with socket.create_connection(endpoint, timeout=3) as client:
                exchange(client, b"low-rate request")
            time.sleep(0.45)

        with contextlib.ExitStack() as cleanup:
            held = {}
            for index in range(3):
                client = cleanup.enter_context(socket.create_connection(endpoint, timeout=12))

                def owner():
                    members = status()["instances"]
                    return next((vm["id"] for vm in members if vm["active"] and vm["id"] not in held), None)

                ident = wait(owner, f"open connection {index} was not assigned to a separate VM", 3)
                held[ident] = client

            def drain():
                members = status()["instances"]
                draining = [vm for vm in members if vm["draining"]]
                if draining:
                    expect(len(members) == 3 and len(draining) == 1 and draining[0]["active"] == 1,
                           f"scale-in stopped a VM with an open connection: {members}")
                    return draining[0]["id"]
                return None

            draining = wait(drain, "low demand did not choose one VM to drain", 6)
            for ident, client in held.items():
                if ident != draining:
                    exchange(client, b"existing connection to a serving VM")
            burst(count=3, timeout=3)
            for _ in range(6):
                attempt()
                expect(drain() == draining, "the VM was stopped or a second VM began draining too soon")
            exchange(held[draining], b"last connection to the draining VM")

        def low_until(count):
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                members = status()["instances"]
                expect(len(members) >= count, f"scale-in skipped {count} VMs under live traffic")
                if len(members) == count:
                    return time.monotonic()
                attempt()
            raise AssertionError(f"low, ongoing connection rate did not scale to {count}: {status()}")

        reduced_to_two = low_until(2)
        reduced_to_one = low_until(1)
        expect(reduced_to_one - reduced_to_two >= 1.4, "the next VM stopped without a fresh low-rate interval")
        for _ in range(10):
            attempt()
            expect(len(status()["instances"]) == 1, "low ongoing traffic scaled the last VM to zero")
        time.sleep(1.1)
        with contextlib.ExitStack() as cleanup:
            clients = []
            for count in range(1, 5):
                clients.append(cleanup.enter_context(socket.create_connection(endpoint, timeout=10)))

                def counted():
                    current = status()
                    expect(current["connection_demand"] <= count,
                           f"recent connections were counted twice: {current}")
                    return current["active"] == count and current["connection_demand"] == count

                wait(counted, f"connection {count} was not included in demand", 5)
                if count < 4:
                    wait(lambda: status()["connections_last_second"] == 0,
                         "recent connection did not age out", 3)
                    current = status()
                    expect(current["connection_demand"] == count and len(current["instances"]) == 1,
                           f"aged connections disappeared or triggered too much capacity: {current}")

            wait(lambda: len(status()["instances"]) == 2,
                 "four live connections at a low arrival rate did not scale out", 10)
            wait(lambda: status()["connections_last_second"] == 0, "arrival window did not clear", 3)
            time.sleep(2.4)
            current = status()
            expect(current["connections_last_second"] == 0 and current["connection_demand"] == 4
                   and len(current["instances"]) == 2 and not any(vm["draining"] for vm in current["instances"]),
                   f"ongoing sessions did not maintain required capacity: {current}")
            for client in clients:
                exchange(client, b"active connection counted for scaling")
        low_until(1)
        print("PASS four ongoing TCP connections maintain two VMs after the arrival window clears",
              flush=True)

        time.sleep(1)
        expect(len(status()["instances"]) == 1, "the last VM stopped before the full idle timeout")
        sleeping = wait(zero, "the last VM did not stop after the original idle timeout", 12)
        expect(sleeping["snapshot_id"] == snapshot, "scale-to-zero stopped reusing the snapshot")
        self.cli("autoscale", "delete", group_name)
        print("PASS sustained low-rate scale-in: 3 to 2 to 1, existing TCP drain, and unchanged scale-to-zero",
              flush=True)

        warm = json.loads(self.cli("autoscale", "create", "--name", "warm", "--guest-port", "29173",
                                   "--snapshot", snapshot, "--min", "1", "--max", "2",
                                   "--idle-timeout-secs", "1", capture_output=True, text=True).stdout)
        expect(warm["snapshot_id"] == snapshot, "CLI failed to pass a snapshot source")
        wait(lambda: len(api("/warm")["instances"]) == 1, "min=1 did not maintain a VM")
        time.sleep(1.3)
        listed = json.loads(self.cli("autoscale", "list", capture_output=True, text=True).stdout)
        expect(len(listed) == 1 and len(listed[0]["instances"]) == 1, "idle group ignored its minimum")
        self.cli("autoscale", "status", "warm", stdout=subprocess.DEVNULL)
        self.cli("autoscale", "delete", "warm")

        blocked = api(data={**options, "name": "blocked", "guest_port": 1, "max": 1,
                            "max_pending": 1, "request_timeout_secs": 2, "idle_timeout_secs": 1}, status=201)
        endpoint = ("127.0.0.1", int(blocked["listen"].rsplit(":", 1)[1]))

        def closed(client, seconds):
            client.settimeout(seconds)
            try:
                return client.recv(1) == b""
            except ConnectionResetError:
                return True

        with socket.create_connection(endpoint, timeout=5) as queued:
            wait(lambda: api("/blocked")["queued"] == 1, "unready port did not hold the first connection")
            with socket.create_connection(endpoint, timeout=5) as overflow:
                expect(closed(overflow, 1), "a full hold queue did not close the excess connection")
            expect(closed(queued, 5), "the hold deadline did not close the original connection")
        wait(lambda: not api("/blocked")["instances"], "expired, unready worker remained active")
        expect(not api("/blocked")["snapshot_id"], "unready application became the group snapshot")
        self.cli("autoscale", "delete", "blocked")
        print("PASS TCP autoscale: rate and max, active drain, one idle snapshot, held wake, min floor and bounded hold",
              flush=True)

        def resource_status(name):
            return api(f"/{name}")

        def stable(name, count):
            current = resource_status(name)
            expect(current["connection_demand"] == 0, f"{name} test unexpectedly generated TCP demand")
            return current if current["resource_metrics_ready"] and len(current["instances"]) == count else None

        def wait_resources(name, count, message):
            try:
                return wait(lambda: stable(name, count), message, 30)
            except AssertionError as error:
                raise AssertionError(f"{error}: {resource_status(name)}") from error

        service = dict(listen="127.0.0.1:0", guest_port=29173, min=1, max=2, scale_in_delay_secs=2)
        api(data={**service, "name": "invalid-cpu", "boot": template, "cpu_target_percent": 0}, status=400)
        api(data={**service, "name": "legacy-memory", "snapshot_id": snapshot, "memory_target_percent": 45},
            status=400)

        cpu = json.loads(self.cli("autoscale", "create", "--name", "cpu", "--guest-port", "29173",
                                  "--disk", str(image), "--cpus", "2", "--min", "1", "--max", "2",
                                  "--cpu-target-percent", "30", "--scale-in-delay-secs", "2",
                                  capture_output=True, text=True).stdout)
        expect(cpu["cpu_target_percent"] == 30, "CLI did not set the CPU scaling target")
        initial = wait_resources("cpu", 1, "CPU group did not become measurable")
        owner = initial["instances"][0]["id"]
        self.login(owner)
        task = self.cmd(owner, "sh -c 'while :; do :; done' >/dev/null 2>&1 & echo $!", r"(\d+)")[1]
        hot = wait_resources("cpu", 2, "CPU load did not scale the zero-TCP-demand group out")
        expect(any(instance["cpu_percent"] > 30 for instance in hot["instances"]),
               f"no source vCPU usage exceeded target: {hot}")
        self.cmd(owner, f"kill {task} && echo STOPPED", "STOPPED")
        wait_resources("cpu", 1, "CPU group did not scale in after the workload ended")
        self.cli("autoscale", "delete", "cpu")
        print("PASS CPU autoscale out and in with zero TCP demand", flush=True)

        memory = api(data={**service, "name": "memory", "boot": {**template, "free_page_reporting": True},
                           "memory_target_percent": 45}, status=201)
        expect(memory["memory_target_percent"] == 45, "REST omitted the memory scaling target")
        initial = wait_resources("memory", 1, "Alpine did not report VirtIO guest memory stats")
        owner = initial["instances"][0]["id"]
        self.login(owner)
        self.cmd(owner, "dd if=/dev/zero of=/tmp/remu-memory-load bs=1M count=210 2>/dev/null && echo ALLOCATED",
                 "ALLOCATED")
        hot = wait_resources("memory", 2, "memory use did not scale the zero-TCP-demand group out")
        expect(any(instance["memory_percent"] > 45 for instance in hot["instances"]),
               f"no source VM exceeded the memory target: {hot}")
        self.cmd(owner, "rm /tmp/remu-memory-load && echo RELEASED", "RELEASED")
        reduced_memory = wait_resources("memory", 1, "memory group did not scale in after release")
        owner = reduced_memory["instances"][0]["id"]
        expect(self.call(f"/{owner}")["reported_pages"] > 0, "stats queue broke free-page reporting")
        memory_snapshot = self.snapshot(owner)
        self.snapshot_result(owner, memory_snapshot)
        self.cli("autoscale", "delete", "memory")
        api(data={**service, "name": "memory-restored", "snapshot_id": memory_snapshot,
                  "memory_target_percent": 45}, status=201)
        wait_resources("memory-restored", 1, "restored VM did not refresh its guest memory stats")
        self.cli("autoscale", "delete", "memory-restored")
        print("PASS memory autoscale out and in, free-page reporting, and fresh stats after snapshot restore",
              flush=True)

    def restore_clock_check(self):
        def clocks(vm):
            match = self.cmd(
                vm,
                'printf "%s %s %s %s\\n" "$(date -u +%s)" '
                '"$(cat /sys/class/rtc/rtc0/since_epoch)" '
                '"$(cut -d " " -f 1 /proc/uptime)" '
                '"$(cat /sys/devices/system/clocksource/clocksource0/current_clocksource)"',
                r"(\d+) (\d+) (\d+\.\d+) ([\w-]+)\r?\n",
            )
            return int(match[1]), int(match[2]), float(match[3]), match[4]

        image = self.profile_disk("clock")
        boot = self.config(disk=str(image), fast_boot=True, no_network=True)
        self.call(data={"boot": boot, "restore_clock": "rtc"}, status=400)
        vm = self.make_vm("clock-source", boot)
        self.login(vm)
        # Select the time source explicitly so this test also covers the
        # kvmclock path on machines where Alpine defaults to TSC.
        self.cmd(vm, "echo kvm-clock >/sys/devices/system/clocksource/clocksource0/current_clocksource && echo OK", "OK")
        before = clocks(vm)
        saved_skew = before[0] - time.time()
        expect(before[3] == "kvm-clock", f"expected kvm-clock, got {before[3]}")
        self.cli("vm", "pause", vm, stdout=subprocess.DEVNULL)
        snap = self.snapshot(vm)
        self.snapshot_result(vm, snap)
        self.stop(vm)
        manifest = self.state / snap / "manifest.json"
        metadata = json.loads(manifest.read_text())
        # Older KVM hosts can still check both RTC modes.
        has_realtime = "host_realtime_ns" in metadata["kvm"]
        time.sleep(8)

        rtc = self.make_vm("clock-rtc", snapshot=snap)
        default = clocks(rtc)
        now = time.time()
        expect(abs(default[1] - now) <= 2, f"default RTC missed host UTC: {default[1]} vs {now}")
        expect(default[0] <= now - 6 and default[2] < before[2] + 3,
               f"default restore jumped guest clocks: before={before} after={default}")
        self.stop(rtc)

        snapshot = self.make_vm("clock-snapshot", snapshot=snap, restore_clock="snapshot")
        kept = clocks(snapshot)
        expect(abs(kept[1] - before[1]) <= 2, f"snapshot restore changed RTC: {before[1]} -> {kept[1]}")
        self.stop(snapshot)

        if has_realtime:
            realtime = self.cli("vm", "restore", "--name", "clock-realtime", "--clock", "realtime",
                                snap, capture_output=True, text=True).stdout.strip()
            current = clocks(realtime)
            now = time.time()
            restored_skew = current[0] - now
            expect(abs(restored_skew - saved_skew) <= 2 and abs(current[1] - now) <= 2,
                   f"realtime restore skew changed: {saved_skew:.2f} -> {restored_skew:.2f} s, RTC {current[1]} vs {now}")
            expect(current[2] >= before[2] + 6, f"kvmclock did not include downtime: {before} -> {current}")
            self.stop(realtime)
            print(f"PASS agentless realtime restore with kvm-clock, wall skew "
                  f"{saved_skew:.2f} -> {restored_skew:.2f} s and uptime {before[2]:.2f} -> {current[2]:.2f} s",
                  flush=True)

            # A legacy manifest still supports RTC synchronization. A caller
            # explicitly asking to advance kvmclock gets a meaningful failure.
            del metadata["kvm"]["host_realtime_ns"]
            manifest.write_text(json.dumps(metadata))
            legacy = self.make_vm("clock-legacy", snapshot=snap)
            expect(abs(clocks(legacy)[1] - time.time()) <= 2, "legacy snapshot RTC missed host UTC")
            self.stop(legacy)
        unavailable = self.call(data={"name": "clock-unavailable", "snapshot_id": snap,
                                      "restore_clock": "realtime"}, status=202)["id"]
        self.state_is(unavailable, "failed")
        expect("host clock timestamp" in self.call("/" + unavailable)["error"],
               "missing KVM host timestamp was not reported")
        print(f"PASS default/snapshot RTC modes and legacy snapshot handling, "
              f"saved RTC {before[1]}, default {default[1]}, preserved {kept[1]}", flush=True)

    def guest_echo(self, vm, tcp_port=29173):
        executable = self.directory / "echo-fixture"
        source = Path(__file__).resolve().with_name("echo.c")
        subprocess.run(["cc", "-Os", "-static", "-nostdlib", "-fno-stack-protector", "-fno-pie",
            "-no-pie", "-Wl,--build-id=none,-z,noseparate-code", f"-DTEST_TCP_PORT={tcp_port}",
            "-s", "-o", executable, source], check=True)
        encoded = base64.b64encode(executable.read_bytes()).decode()
        path = "/tmp/remu-echo" if tcp_port == 29173 else f"/tmp/remu-echo-{tcp_port}"
        for start in range(0, len(encoded), 384):
            mode = ">" if start == 0 else ">>"
            self.cmd(vm, f"printf '%s' '{encoded[start:start+384]}' {mode}{path}.b64 && echo OK", "OK")
        self.cmd(vm, f"base64 -d {path}.b64 >{path} && chmod +x {path} && echo OK", "OK")
        self.cmd(vm, f"{path} >{path}.log 2>&1 & p=$!; sleep 0.15; kill -0 $p && echo OK", "OK")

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

    def lan_check(self):
        name = "peer-lan"
        cidr = "10.44.16.0/27"
        images = [self.profile_disk(f"lan-{i}") for i in range(3)]
        boots = [self.config(disk=str(image), fast_boot=True) for image in images]
        request = {"network": "lan", "lan": name}
        self.call(data={"boot": boots[0], "network": "lan"}, status=400)
        self.call(data={"boot": boots[0], "lan": name}, status=400)
        self.call(data={"boot": boots[0], **request, "lan_cidr": "10.44.16.2/27"}, status=400)

        a = self.cli("vm", "start", "--name", "lan-a", "--fast-boot", "--mem", "512",
                     "--network", "lan", "--lan", name, "--lan-cidr", cidr, str(images[0]),
                     capture_output=True, text=True).stdout.strip()
        self.logs["lan-a"] = a
        self.call(data={"boot": boots[1], **request, "lan_cidr": "10.44.17.0/27"}, status=409)
        b = self.make_vm("lan-b", boots[1], **request)
        other = self.make_vm("lan-other", boots[2], network="lan", lan="other-lan", lan_cidr=cidr)

        addrs = {}
        for guest, group in [(a, name), (b, name), (other, "other-lan")]:
            self.login(guest)
            lease = self.call("/" + guest)["lan"]
            expect(lease["name"] == group and lease["cidr"] == cidr, f"incorrect LAN lease: {lease}")
            address = lease["address"]
            self.cmd(guest, "ip -4 -o addr show dev eth0", rf".* {re.escape(address)}/27 ")
            addrs[guest] = address
        expect(addrs[a] != addrs[b], f"LAN assigned an address twice: {addrs}")
        expect(addrs[a] == addrs[other], "separate LANs did not allocate independently")

        for guest, peer in ((a, b), (b, a)):
            self.cmd(guest, f"ping -c 1 -W 2 {addrs[peer]} | grep '1 packets received'",
                     "1 packets transmitted, 1 packets received")
        self.guest_echo(b)
        self.cmd(a, f"printf remu-lan-payload | nc -w 3 {addrs[b]} 29173", "remu-lan-payload")
        self.cmd(other, f"ping -c 1 -W 1 {addrs[b]} >/dev/null 2>&1 || echo ISOLATED", "ISOLATED")

        snapshot = self.snapshot(a)
        self.snapshot_result(a, snapshot)
        self.call(data={"snapshot_id": snapshot}, status=409)
        self.call(data={"snapshot_id": snapshot, "lan_cidr": "10.44.17.0/27"}, status=400)
        clone = self.make_vm("lan-isolated-clone", snapshot=snapshot, lan="clone-lan")
        expect(self.call("/" + clone)["lan"] == {"name": "clone-lan", "cidr": cidr, "address": addrs[a]},
               "LAN clone did not retain the restored address in its own LAN")
        self.cmd(clone, f"ping -c 1 -W 1 {addrs[b]} >/dev/null 2>&1 || echo ISOLATED", "ISOLATED")
        self.stop(clone)

        self.stop(a)
        restored = self.make_vm("lan-restored", snapshot=snapshot)
        expect(self.call("/" + restored)["lan"] == {"name": name, "cidr": cidr, "address": addrs[a]},
               "snapshot restore did not rejoin its LAN with the saved lease")
        self.cmd(restored, f"ping -c 1 -W 2 {addrs[b]} | grep '1 packets received'",
                 "1 packets transmitted, 1 packets received")
        self.cmd(b, f"ping -c 1 -W 2 {addrs[a]} | grep '1 packets received'",
                 "1 packets transmitted, 1 packets received")
        for guest in (restored, b, other):
            self.stop(guest)
        print("PASS shared virtual LAN: DHCP subnet and unique leases, ICMP/TCP, isolation, and snapshot identity",
              flush=True)

    def multi_lan_check(self):
        names = ("multi-app", "multi-db")
        subnets = ("10.45.10.0/24", "10.45.20.0/24")
        configs = [{"name": name, "cidr": cidr} for name, cidr in zip(names, subnets)]
        images = [self.profile_disk(f"multi-lan-{i}") for i in range(3)]
        boots = [self.config(disk=str(image), fast_boot=True) for image in images]
        request = {"boot": boots[0], "network": "lan"}
        self.call(data={**request, "lans": [configs[0], configs[0]]}, status=400)
        self.call(data={**request, "lan": names[0], "lans": configs}, status=400)
        self.call(data={**request, "lans": [configs[0], {"name": names[1], "cidr": "10.45.10.128/25"}]},
                  status=409)

        vm = self.cli("vm", "start", "--name", "multi-lan", "--fast-boot", "--mem", "512",
                      "--network", "lan", "--lan", "=".join((names[0], subnets[0])),
                      "--lan", "=".join((names[1], subnets[1])), str(images[0]),
                      capture_output=True, text=True).stdout.strip()
        self.logs["multi-lan"] = vm
        peers = [self.make_vm(name, boot, network="lan", lans=[{"name": name}])
                 for name, boot in zip(names, boots[1:])]
        self.login(vm)
        for peer in peers:
            self.login(peer)
            self.guest_echo(peer)

        leases = self.call("/" + vm)["lans"]
        expect([(lease["name"], lease["cidr"]) for lease in leases] == list(zip(names, subnets)),
               f"incorrect multi-LAN leases: {leases}")
        self.cmd(vm, "ip link set eth1 up && udhcpc -n -q -i eth1 && echo DHCP-READY",
                 r"[\s\S]*?\nDHCP-READY", seconds=15)
        peer_ips = [self.call("/" + peer)["lan"]["address"] for peer in peers]

        def check(guest):
            for i, (lease, peer, peer_ip) in enumerate(zip(leases, peers, peer_ips)):
                address = lease["address"]
                self.cmd(guest, f"ip -4 -o addr show dev eth{i}", rf".* {re.escape(address)}/24 ")
                self.cmd(guest, f"ping -I eth{i} -c 1 -W 2 {peer_ip} | grep '1 packets received'",
                         "1 packets transmitted, 1 packets received")
                self.cmd(peer, f"ping -c 1 -W 2 {address} | grep '1 packets received'",
                         "1 packets transmitted, 1 packets received")
                self.cmd(guest, f"printf lan-{i} | nc -w 3 {peer_ip} 29173", f"lan-{i}")

        check(vm)
        self.cmd(peers[0], f"ping -c 1 -W 1 {peer_ips[1]} >/dev/null 2>&1 || echo ISOLATED", "ISOLATED")
        snapshot = self.snapshot(vm)
        self.snapshot_result(vm, snapshot)
        self.call(data={"snapshot_id": snapshot}, status=409)
        self.call(data={"snapshot_id": snapshot, "lan": names[0]}, status=400)
        self.call(data={"snapshot_id": snapshot, "lans": list(reversed(configs))}, status=400)
        self.call(data={"snapshot_id": snapshot, "lans": [{"name": "unused-app"}, configs[1]]}, status=409)
        self.stop(vm)
        restored = self.make_vm("multi-lan-restored", snapshot=snapshot)
        expect(self.call("/" + restored)["lans"] == leases, "multi-LAN restore changed the saved leases")
        check(restored)
        for guest in (restored, *peers):
            self.stop(guest)
        print("PASS multi-LAN: two DHCP interfaces, bidirectional ICMP and TCP on each LAN, isolation and restore",
              flush=True)

        uefi = self.directory / "multi-lan-uefi.img"
        copy(self.args.uefi_disk, uefi)
        boot = self.config(disk=str(uefi), firmware="uefi")
        attachments = [{"name": f"multi-uefi-{i}", "cidr": f"10.46.{i}.0/24"} for i in range(9)]
        self.call(data={"boot": boot, "network": "lan", "lans": attachments}, status=400)
        firmware_vm = self.make_vm("multi-lan-uefi", boot, network="lan", lans=attachments[:8])
        self.login(firmware_vm)
        self.cmd(firmware_vm, "test -d /sys/firmware/efi && echo UEFI", "UEFI")
        expect(len(self.call("/" + firmware_vm)["lans"]) == 8, "wrong number of LAN leases")
        for i in range(8):
            if i:
                self.cmd(firmware_vm, f"ip link set eth{i} up && udhcpc -n -q -i eth{i} && echo DHCP-READY",
                         r"[\s\S]*?\nDHCP-READY", seconds=15)
            self.cmd(firmware_vm, f"ip -4 -o addr show dev eth{i}", rf".* 10\.46\.{i}\.2/24 ")
        self.stop(firmware_vm)
        print("PASS UEFI Alpine: DHCP on eight LAN interfaces and attachment limit", flush=True)

    def nat_lan_check(self):
        name, cidr = "nat-lan-shared", "10.47.20.0/24"
        image = self.profile_disk("nat-lan")
        boot = self.config(disk=str(image), fast_boot=True)
        request = {"boot": boot, "network": "lan", "lan": name, "lan_cidr": cidr, "lan_nat": True}
        self.call(data={"boot": boot, "network": "nat"}, status=400)
        self.call(data={"boot": boot, "network": "lan", "lan": name,
                        "hostfwd": [f"tcp:{port()}-:29173"]}, status=400)
        self.call(data={**request, "boot": {**boot, "no_network": True}}, status=400)
        excessive = [{"name": f"nat-lan-{i}", "cidr": f"10.47.{i}.0/24"} for i in range(9)]
        self.call(data={"boot": boot, "network": "lan", "lans": excessive}, status=400)

        tcp_port = port()
        hostfwd = f"tcp:{tcp_port}-:29173"
        vm = self.cli("vm", "start", "--name", "nat-lan", "--fast-boot", "--mem", "512",
                      "--network", "lan", "--lan", f"{name}={cidr}", "--lan-nat", "--hostfwd", hostfwd,
                      str(image), capture_output=True, text=True).stdout.strip()
        self.logs["nat-lan"] = vm
        peer_image = self.profile_disk("nat-lan-peer")
        peer = self.make_vm("nat-lan-peer", self.config(disk=str(peer_image), fast_boot=True),
                            network="lan", lan=name, lan_nat=True)
        self.login(vm)
        self.login(peer)
        self.guest_echo(vm)
        self.guest_echo(peer)
        lease, = self.call("/" + vm)["lans"]
        peer_ip = self.call("/" + peer)["lan"]["address"]
        expect(lease["name"] == name and lease["cidr"] == cidr and lease["nat"],
               f"incorrect LAN NAT lease: {lease}")
        self.call(data={"boot": boot, "network": "lan", "lan": name}, status=409)

        def check(guest):
            self.cmd(guest, "ip -4 -o addr show dev eth0", rf".* {re.escape(lease['address'])}/24 ")
            self.cmd(guest, "ip -4 route show default", r"default via 10\.47\.20\.1 dev eth0\b")
            self.cmd(guest, "grep '^nameserver ' /etc/resolv.conf", r"nameserver 10\.47\.20\.1\b")
            self.cmd(guest, f"ping -c 1 -W 2 {peer_ip} | grep '1 packets received'",
                     "1 packets transmitted, 1 packets received")
            self.cmd(peer, f"ping -c 1 -W 2 {lease['address']} | grep '1 packets received'",
                     "1 packets transmitted, 1 packets received")
            self.cmd(guest, f"printf nat-lan-data | nc -w 3 {peer_ip} 29173", "nat-lan-data")
            self.cmd(guest, "wget -Y off -T 12 -O /tmp/remu-mirrors https://dl-cdn.alpinelinux.org/alpine/MIRRORS.txt"
                     " && grep -Fq 'dl-cdn.alpinelinux.org/alpine/' /tmp/remu-mirrors && echo HTTPS-OK",
                     r"[\s\S]*?\nHTTPS-OK", seconds=25)
            with socket.create_connection(("127.0.0.1", tcp_port), timeout=5) as conn:
                conn.sendall(b"nat-forward")
                expect(conn.recv(32) == b"nat-forward", "NAT forwarding failed on a VM attached to a LAN")

        check(vm)
        snapshot = self.snapshot(vm)
        self.snapshot_result(vm, snapshot)
        self.call(data={"snapshot_id": snapshot}, status=409)
        self.call(data={"snapshot_id": snapshot, "network": "nat"}, status=400)
        self.stop(vm)
        restored = self.make_vm("nat-lan-restored", snapshot=snapshot, hostfwd=[hostfwd])
        expect(self.call("/" + restored)["lans"] == [lease], "LAN NAT restore changed the LAN lease")
        check(restored)
        self.stop(restored)
        self.stop(peer)
        print("PASS LAN NAT: public HTTPS, LAN ICMP/TCP, port forwarding, and snapshot restore", flush=True)

    def network_metrics_check(self):
        def start(name, **network):
            boot = self.config(disk=str(self.profile_disk(name)), fast_boot=True)
            guest = self.make_vm(name, boot, **network)
            self.login(guest)
            return guest

        lan = "metered"
        a = start("network-metrics-a", network="lan", lans=[
            {"name": "default", "nat": True}, {"name": lan, "cidr": "10.50.10.0/24"}])
        b = start("network-metrics-b", network="lan", lan=lan)
        self.cmd(a, "ip link set eth1 up && udhcpc -n -q -i eth1 && echo DHCP-READY",
                 r"[\s\S]*?\nDHCP-READY", seconds=15)
        self.guest_echo(b)
        peer = self.call("/" + b)["lan"]["address"]
        fields = ("rx_bytes", "tx_bytes", "rx_packets", "tx_packets")

        def stats(guest):
            result = self.call("/" + guest)["network_stats"]
            for field in fields:
                expect(result[field] == sum(nic[field] for nic in result["interfaces"]),
                       f"inconsistent VM total for {field}: {result}")
            return result

        start_a = stats(a)["interfaces"]
        start_b = stats(b)["interfaces"][0]
        expect([(nic["index"], nic["network"], nic.get("lan")) for nic in start_a] ==
               [(0, "lan", "default"), (1, "lan", lan)], f"unexpected NIC counters: {start_a}")
        expect(start_b["network"] == "lan" and start_b["lan"] == lan, f"unexpected peer NIC: {start_b}")
        self.cmd(a, f"for i in 1 2 3 4; do n=$(head -c 384 /dev/zero | nc -w 3 {peer} 29173 | wc -c); "
                    'test "$n" -eq 384 || break; done; test "$n" -eq 384 && echo LAN-OK', "LAN-OK")
        after_a = stats(a)["interfaces"][1]
        after_b = stats(b)["interfaces"][0]
        for before, after in ((start_a[1], after_a), (start_b, after_b)):
            for field in ("tx_bytes", "rx_bytes"):
                expect(after[field] - before[field] >= 4 * 384, f"LAN traffic was not counted on both NICs: {after}")
            for field in ("tx_packets", "rx_packets"):
                expect(after[field] > before[field], f"LAN packet count did not grow: {after}")

        payload = b"x" * 32768

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                self.send_response(200)
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, *_):
                pass

        start_nat = stats(a)["interfaces"][0]
        with contextlib.ExitStack() as cleanup:
            httpd = cleanup.enter_context(http.server.HTTPServer(("127.0.0.1", 0), Handler))
            threading.Thread(target=httpd.serve_forever, daemon=True).start()
            cleanup.callback(httpd.shutdown)
            self.cmd(a, f"wget -qO /tmp/network-download http://10.42.0.1:{httpd.server_port}/ && "
                        f'test "$(wc -c </tmp/network-download)" -eq {len(payload)} && echo NAT-OK', "NAT-OK")
        after_nat = stats(a)["interfaces"][0]
        expect(after_nat["rx_bytes"] - start_nat["rx_bytes"] >= len(payload), "NAT download bytes were not counted")
        for field in ("tx_bytes", "rx_packets", "tx_packets"):
            expect(after_nat[field] > start_nat[field], f"NAT {field} did not grow")

        before_reboot = stats(a)
        cli_stats = json.loads(self.cli("vm", "status", a, capture_output=True, text=True).stdout)["network_stats"]
        expect(all(cli_stats[field] >= before_reboot[field] for field in fields), "CLI omitted VM network counters")
        self.send(a, "reboot -f")
        wait(lambda: self.console(a).count(" login: ") > 1, "VM did not reboot for the counter lifetime check")
        after_reboot = stats(a)
        for before, after in zip(before_reboot["interfaces"], after_reboot["interfaces"]):
            expect(all(after[field] >= before[field] for field in fields), "NIC counters reset on reboot")
        self.stop(a)
        self.stop(b)
        stopped = stats(a)
        expect(stopped == stats(a) and stopped["rx_bytes"] >= after_reboot["rx_bytes"], "final counters were lost")
        print("PASS VM network metrics: per-NIC LAN and NAT byte/packet counts, REST/CLI, reboot and stop", flush=True)

    def iptables_lan_check(self):
        lan1, lan2 = "lan1", "lan2"
        cidr1, cidr2 = "10.42.10.0/24", "10.42.20.0/24"
        relay_disk = self.profile_disk("iptables-lan-b")
        relay_boot = self.config(disk=str(relay_disk), fast_boot=True)
        setup = self.make_vm("iptables-lan-setup", relay_boot)
        self.login(setup)
        self.cmd(setup, "apk add --no-cache iptables busybox-extras && sync && echo PACKAGES-READY",
                 r"[\s\S]*?\nPACKAGES-READY", seconds=90)
        self.send(setup, "poweroff")
        self.state_is(setup, "stopped")

        server_disk = self.directory / "iptables-lan-c.img"
        copy(relay_disk, server_disk)
        copy(relay_disk.with_suffix(".img.boot.json"), server_disk.with_suffix(".img.boot.json"))
        client_disk = self.profile_disk("iptables-lan-a")

        a = self.make_vm("iptables-lan-a", self.config(disk=str(client_disk), fast_boot=True),
                         network="lan", lan=lan1, lan_cidr=cidr1)
        b = self.make_vm("iptables-lan-b", relay_boot, network="lan",
                         lans=[{"name": lan1}, {"name": lan2, "cidr": cidr2}])
        c = self.make_vm("iptables-lan-c", self.config(disk=str(server_disk), fast_boot=True),
                         network="lan", lan=lan2)

        for guest in (a, b, c):
            self.login(guest)
            self.cmd(guest, 'test -z "$(ip -4 route show default)" && echo NO-DEFAULT', "NO-DEFAULT")
        self.cmd(b, "ip link set eth1 up && udhcpc -n -q -i eth1 && echo DHCP-READY",
                 r"[\s\S]*?\nDHCP-READY", seconds=15)
        leases = [self.call("/" + guest)["lans"] for guest in (a, b, c)]
        expect([[lease["name"] for lease in group] for group in leases] == [[lan1], [lan1, lan2], [lan2]],
               f"incorrect iptables test topology: {leases}")
        a_ip, = (lease["address"] for lease in leases[0])
        b_lan1, b_lan2 = (lease["address"] for lease in leases[1])
        c_ip, = (lease["address"] for lease in leases[2])
        for guest, iface, address in ((a, "eth0", a_ip), (b, "eth0", b_lan1),
                                      (b, "eth1", b_lan2), (c, "eth0", c_ip)):
            self.cmd(guest, f"ip -4 -o addr show dev {iface}", rf".* {re.escape(address)}/24 ")

        body = "pong-from-C-" + os.urandom(5).hex()
        self.cmd(c, f"mkdir -p /tmp/ping-http && echo {body} >/tmp/ping-http/ping && echo READY", "READY")
        self.cmd(c, f"/bin/busybox-extras httpd -f -vv -p {c_ip}:80 -h /tmp/ping-http "
                    ">/tmp/ping-http.log 2>&1 & p=$!; sleep 0.2; kill -0 $p && echo LISTENING", "LISTENING")
        self.cmd(b, f"wget -qO- -T 5 http://{c_ip}/ping", body)
        self.cmd(c, ": > /tmp/ping-http.log && echo LOG-CLEARED", "LOG-CLEARED")

        def check_blocked(address):
            self.cmd(a, f"if wget -T 2 -qO /dev/null http://{address}/ping 2>/dev/null; "
                        "then echo UNEXPECTED; else echo BLOCKED; fi", "BLOCKED", seconds=10)

        check_blocked(b_lan1)
        rules = [
            "iptables -P FORWARD DROP",
            f"iptables -A FORWARD -i eth0 -o eth1 -s {cidr1} -p tcp -d {c_ip} --dport 80 "
            f"-m conntrack --ctstate NEW,ESTABLISHED --ctorigdst {b_lan1} --ctorigdstport 80 -j ACCEPT",
            f"iptables -A FORWARD -i eth1 -o eth0 -s {c_ip} -p tcp --sport 80 "
            f"-m conntrack --ctstate ESTABLISHED --ctorigdst {b_lan1} --ctorigdstport 80 -j ACCEPT",
            f"iptables -t nat -A PREROUTING -i eth0 -s {cidr1} -p tcp -d {b_lan1} --dport 80 "
            f"-j DNAT --to-destination {c_ip}:80",
            f"iptables -t nat -A POSTROUTING -o eth1 -p tcp -d {c_ip} --dport 80 "
            f"-m conntrack --ctorigdst {b_lan1} --ctorigdstport 80 -j MASQUERADE",
            "sysctl -qw net.ipv4.ip_forward=1",
        ]
        for rule in rules:
            self.cmd(b, rule + " && echo RULE-APPLIED", "RULE-APPLIED", seconds=8)

        self.cmd(a, f"wget -T 5 -S -O /tmp/relayed-ping http://{b_lan1}/ping "
                    "&& printf 'BODY=' && cat /tmp/relayed-ping",
                 rf"[\s\S]*?HTTP/1\.[01] 200 OK[\s\S]*?BODY={body}", seconds=12)
        self.cmd(c, "cat /tmp/ping-http.log", rf"[\s\S]*?{re.escape(b_lan2)}:\d+[\s\S]*?/ping")
        for table, chain, target, count in (("nat", "PREROUTING", "DNAT", 1),
                                            ("nat", "POSTROUTING", "MASQUERADE", 1),
                                            ("filter", "FORWARD", "ACCEPT", 2)):
            self.cmd(b, f"iptables -t {table} -vnxL {chain} | "
                        f"awk '$3==\"{target}\" {{ printf \"%s \", $1 }} END {{ print \"END\" }}'",
                     r"[1-9]\d* " * count + "END")

        self.cmd(a, f"ip route add {c_ip}/32 via {b_lan1} && echo ROUTE-ADDED", "ROUTE-ADDED")
        check_blocked(c_ip)
        for guest in (a, b, c):
            self.stop(guest)
        print(f"PASS iptables LAN forwarding: A {a_ip} -> B {b_lan1}:80 -> C {c_ip}:80 returned HTTP 200; "
              "direct A-to-C traffic dropped", flush=True)

    def router_check(self):
        routers = "/v1/routers"
        resource = "/lan-router"
        config = {
            "name": "lan-router",
            "interfaces": [
                {"lan": "route-a", "cidr": "10.48.10.0/24", "gateway": "10.48.10.2"},
                {"lan": "route-b", "cidr": "10.48.20.0/24"},
            ],
            "rules": [{"from": "route-a", "to": "route-b", "source": "10.48.10.3/32",
                       "destination": "10.48.20.2", "protocol": "tcp", "port": 29173, "action": "allow"}],
        }
        path = self.directory / "router.json"
        path.write_text(json.dumps(config))
        self.call(resource=routers, auth=False, status=401)
        created = json.loads(self.cli("router", "create", "--config", str(path), capture_output=True, text=True).stdout)
        expect(created["interfaces"][1]["gateway"] == "10.48.20.1", "default gateway address was not filled in")
        expect(self.call(resource, resource=routers) == created, "REST and CLI router configuration differ")
        self.call(data=config, resource=routers, status=409)
        self.call(data={**config, "name": "conflict"}, resource=routers, status=400)
        self.call(data={"name": "overlap", "interfaces": [{"lan": "overlap1", "cidr": "10.50.0.0/24"},
                                                            {"lan": "overlap2", "cidr": "10.50.0.0/25"}]},
                  resource=routers, status=400)

        a = self.make_vm("router-a", self.config(disk=str(self.profile_disk("router-a")), fast_boot=True),
                         network="lan", lans=[{"name": "default", "nat": True}, {"name": "route-a"}])
        b = self.make_vm("router-b", self.config(disk=str(self.profile_disk("router-b")), fast_boot=True),
                         network="lan", lan="route-b")
        for guest in (a, b):
            self.login(guest)
            self.guest_echo(guest)
        self.guest_echo(b, tcp_port=29175)
        self.cmd(a, "ip link set eth1 up && udhcpc -n -q -i eth1 && echo DHCP-READY",
                 r"[\s\S]*?\nDHCP-READY", seconds=15)
        self.cmd(a, "ip -4 -o addr show dev eth1", r".* 10\.48\.10\.3/24 ")
        self.cmd(a, "ip -4 route show exact 10.48.20.0/24", r"10\.48\.20\.0/24 via 10\.48\.10\.2 dev eth1\b")
        self.cmd(a, "ip -4 route show default", r"default via 10\.42\.0\.1 dev eth0\b")
        self.cmd(b, "ip -4 route show exact 10.48.10.0/24", r"10\.48\.10\.0/24 via 10\.48\.20\.1 dev eth0\b")
        self.cmd(b, "printf local-open | nc -w 3 10.48.20.2 29175", "local-open")

        def allowed():
            self.cmd(a, "printf routed-payload | nc -w 3 10.48.20.2 29173", "routed-payload", seconds=8)

        def blocked(guest, destination, port):
            self.cmd(guest, f"if printf deny-test | timeout 3 nc -w 2 {destination} {port} >/dev/null 2>&1; "
                            "then echo UNEXPECTED; else echo BLOCKED; fi", "BLOCKED", seconds=8)

        allowed()
        blocked(a, "10.48.20.2", 29175)
        blocked(b, "10.48.10.3", 29173)
        invalid = {**config, "interfaces": [{**config["interfaces"][0], "gateway": "10.48.10.3"},
                                            config["interfaces"][1]]}
        self.call(resource, data=invalid, resource=routers, method="PUT", status=400)
        allowed()

        tcp = config["rules"][0]
        deny = {**tcp, "action": "deny"}
        udp = {**tcp, "protocol": "udp", "port": 29174}
        icmp = {key: value for key, value in tcp.items() if key != "port"}
        icmp["protocol"] = "icmp"
        self.call(resource, data={**config, "rules": [deny, tcp, udp, icmp]}, resource=routers, method="PUT")
        blocked(a, "10.48.20.2", 29173)
        self.cmd(a, "printf udp-routed | nc -u -w 2 10.48.20.2 29174", "udp-routed", seconds=8)
        self.cmd(a, "ping -c 1 -W 2 10.48.20.2 | grep '1 packets received'",
                 "1 packets transmitted, 1 packets received", seconds=8)

        interfaces = [config["interfaces"][0], {**config["interfaces"][1], "advertise_routes": False}]
        self.call(resource, data={**config, "interfaces": interfaces}, resource=routers, method="PUT")
        c = self.make_vm("router-c", self.config(disk=str(self.profile_disk("router-c")), fast_boot=True),
                         network="lan", lan="route-b")
        self.login(c)
        self.cmd(c, 'test -z "$(ip -4 route show exact 10.48.10.0/24)" && echo NOT-ADVERTISED',
                 "NOT-ADVERTISED")
        self.cli("router", "update", "--config", str(path), stdout=subprocess.DEVNULL)
        allowed()
        self.cli("router", "delete", "lan-router")
        self.call(resource, resource=routers, status=404)
        expect(self.call(resource=routers) == [], "router deletion did not remove the resource")
        blocked(a, "10.48.20.2", 29173)
        for guest in (a, b, c):
            self.stop(guest)
        print("PASS virtual router: DHCP routes and opt-out, NAT default, TCP/UDP/ICMP firewall and lifecycle",
              flush=True)

    def router_service_check(self):
        router = "/v1/routers/wake-router"
        services = router + "/services"
        self.call(data={"name": "wake-router", "interfaces": [
            {"lan": "wake-clients", "cidr": "10.49.10.0/24"},
            {"lan": "wake-backend", "cidr": "10.49.20.0/24"},
        ]}, resource="/v1/routers", status=201)

        def start(name, lan):
            boot = self.config(disk=str(self.profile_disk(name)), fast_boot=True)
            guest = self.make_vm(name, boot, network="lan", lan=lan)
            self.login(guest)
            return guest

        client = start("wake-client", "wake-clients")
        template = start("wake-template", "wake-backend")
        self.guest_echo(template)
        self.cmd(template, "killall remu-echo && echo STOPPED", "STOPPED")
        self.cmd(template, "(sleep 3; exec /tmp/remu-echo) >/tmp/service-wake.log 2>&1 & echo ARMED", "ARMED")
        snapshot = self.snapshot(template)
        self.snapshot_result(template, snapshot)
        self.stop(template)

        config = {"name": "echo", "lan": "wake-clients", "address": "10.49.10.3", "port": 18080,
                  "source": "10.49.10.2/32", "guest_port": 29173, "snapshot_id": snapshot,
                  "idle_timeout_secs": 2, "request_timeout_secs": 15}
        path = self.directory / "service.json"
        path.write_text(json.dumps(config))
        status = json.loads(self.cli("router", "service", "create", "wake-router", "--config", str(path),
                                     capture_output=True, text=True).stdout)
        expect(self.call(resource=services) == [status], "REST service list differs from CLI registration")
        expect(not status["instances"], "registering the service started an idle VM")
        counts = ("connections_last_second", "connections_total", "queued", "active")
        expect(all(status[field] == 0 for field in counts), "new service counters are not zero")
        self.call(data=config, resource=services, status=409)
        self.call(data={**config, "name": "duplicate"}, resource=services, status=400)
        self.call(data={"snapshot_id": snapshot}, status=409)
        self.call(resource=router, method="DELETE", status=400)
        denied = start("wake-denied", "wake-clients")
        expect(self.call("/" + denied)["lan"]["address"] == "10.49.10.4", "VIP was not reserved from DHCP")

        def blocked(guest, address, port):
            self.cmd(guest, f"if nc -z -w 2 {address} {port} >/dev/null 2>&1; "
                            "then echo UNEXPECTED; else echo BLOCKED; fi", "BLOCKED", seconds=8)

        blocked(denied, "10.49.10.3", 18080)
        blocked(client, "10.49.10.3", 18081)
        status = self.call("/echo", resource=services)
        expect(not status["instances"] and all(status[field] == 0 for field in counts),
               "blocked access woke the VM or counted as a service connection")

        def connection_state(field, value):
            status = self.call("/echo", resource=services)
            return status if status[field] == value else None

        instance_ids = []
        for sequence, suffix in enumerate(("first", "again"), 1):
            fifo = f"/tmp/wake-input-{sequence}"
            reply = f"/tmp/wake-reply-{sequence}"
            self.cmd(client, f"mkfifo {fifo} && {{ nc -w 15 10.49.10.3 18080 <{fifo} >{reply} & "
                             f"reader=$!; exec 3>{fifo}; echo CLIENT-OPEN; }}", "CLIENT-OPEN")
            queued = wait(lambda: connection_state("queued", 1),
                          "first connection was not held while the VM was waking", 10)
            expect(queued["active"] == 0 and queued["connections_last_second"] == 1
                   and queued["connections_total"] == sequence, f"wrong queued counters: {queued}")
            served = wait(lambda: connection_state("active", 1), "connection never became active", 12)
            cli = json.loads(self.cli("router", "service", "status", "wake-router", "echo",
                                      capture_output=True, text=True).stdout)
            expect(cli["active"] == 1 and cli["queued"] == 0 and cli["connections_total"] == sequence,
                   f"wrong CLI active counters: {cli}")
            expect(len(served["instances"]) == 1 and served["config"]["snapshot_id"] == snapshot,
                   "service did not restore its backend snapshot")
            instance_ids.append(served["instances"][0]["id"])
            backend = self.call("/" + instance_ids[-1])
            expect(backend["snapshot_base"] == snapshot and backend["lan"]["name"] == "wake-backend",
                   "restored instance did not use the saved LAN and snapshot")
            expect(backend["network_stats"]["tx_packets"] > 0 and backend["network_stats"]["rx_packets"] > 0,
                   "the backend NIC did not count the proxied TCP handshake")
            self.cmd(client, f"printf '%s%s' wake-lan- {suffix} >&3 && exec 3>&-; "
                             f'wait "$reader"; cat {reply}', rf"[\s\S]*?wake-lan-{suffix}", seconds=15)
            wait(lambda: not self.call("/echo", resource=services)["instances"],
                 "service did not return to zero running VMs", 15)
            idle = self.call("/echo", resource=services)
            expect(idle["active"] == idle["queued"] == 0 and idle["connections_total"] == sequence,
                   f"wrong idle counters: {idle}")
        expect(instance_ids[0] != instance_ids[1], "second request did not restore a fresh instance")
        self.call("/echo", resource=services, method="DELETE", status=204)
        blocked(client, "10.49.10.3", 18080)
        restored = self.make_vm("wake-manual", snapshot=snapshot)
        self.stop(restored)
        self.call(resource=router, method="DELETE", status=204)
        for guest in (client, denied):
            self.stop(guest)
        print("PASS router service: LAN snapshot wake, REST/CLI new/queued/active TCP counts, idle shutdown and repeat wake",
              flush=True)

    def bridge_check(self):
        suffix = os.urandom(2).hex()
        bridge, tap = "rmb" + suffix, "rmt" + suffix
        with contextlib.ExitStack() as cleanup:
            def ip(*args):
                subprocess.run(["ip", *args], check=True)
            ip("link", "add", bridge, "type", "bridge")
            cleanup.callback(ip, "link", "del", bridge)
            ip("tuntap", "add", "dev", tap, "mode", "tap")
            cleanup.callback(ip, "link", "del", tap)
            ip("link", "set", tap, "master", bridge)
            ip("addr", "add", "192.168.91.1/24", "dev", bridge)
            ip("link", "set", bridge, "up")
            ip("link", "set", tap, "up")
            dhcp = subprocess.Popen(["dnsmasq", "--no-daemon", "--port=0", "--bind-interfaces",
                "--interface=" + bridge, "--dhcp-range=192.168.91.15,192.168.91.20,1h",
                "--dhcp-leasefile=" + str(self.directory / "leases")], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            def stop_dhcp():
                dhcp.terminate()
                dhcp.wait(5)
            cleanup.callback(stop_dhcp)
            image = self.profile_disk("bridge")
            vm = self.make_vm("bridge", self.config(disk=str(image), fast_boot=True),
                              network="bridge", bridge_interface=tap)
            try:
                self.login(vm)
                self.cmd(vm, "ip -4 -o addr show dev eth0", r".*192\.168\.91\.(?:1[5-9]|20)/24")
                self.cmd(vm, "ping -c 1 -W 2 192.168.91.1 | grep '1 packets received'", "1 packets transmitted, 1 packets received")
            finally:
                self.stop(vm)
        print("PASS Linux TAP bridge, DHCP and Ethernet reachability", flush=True)


    def bridge_link_check(self):
        key = os.urandom(32)
        key_file = self.directory / "bridge.key"
        key_file.write_bytes(key)
        with contextlib.ExitStack() as cleanup:
            listener = cleanup.enter_context(socket.socket())
            listener.bind(("127.0.0.1", 0))
            listener.listen()
            listener.settimeout(0.2)
            address = f"127.0.0.1:{listener.getsockname()[1]}"
            lock = threading.Lock()
            peers = {}
            done = threading.Event()
            cleanup.callback(done.set)

            def exact(conn, size):
                data = b""
                while len(data) < size:
                    chunk = conn.recv(size-len(data))
                    if not chunk:
                        raise EOFError
                    data += chunk
                return data

            def relay(conn):
                with conn:
                    mac = None
                    try:
                        hello = exact(conn, 38)
                        with lock:
                            if hello[:32] != key or hello[32:] in peers:
                                conn.sendall(b"\0")
                                return
                            mac = hello[32:]
                            peers[mac] = conn
                        conn.sendall(b"\1")
                        while not done.is_set():
                            header = exact(conn, 2)
                            length, = struct.unpack("<H", header)
                            if not 14 <= length <= 1518:
                                raise ValueError("invalid Ethernet frame")
                            frame = exact(conn, length)
                            with lock:
                                for target, peer in peers.items():
                                    if target != mac and (frame[:6] == target or frame[0] & 1):
                                        peer.sendall(header + frame)
                    except (EOFError, OSError):
                        pass
                    finally:
                        if mac is not None:
                            with lock:
                                peers.pop(mac, None)

            def accept():
                while not done.is_set():
                    try:
                        conn, _ = listener.accept()
                        threading.Thread(target=relay, args=(conn,), daemon=True).start()
                    except TimeoutError:
                        continue
                    except OSError:
                        break

            threading.Thread(target=accept, daemon=True).start()
            guests = []
            try:
                for index in (1, 2):
                    name = f"relay-{index}"
                    image = self.profile_disk(name)
                    helper = {"bridge_helper": str(self.args.bin / "remu-bridge-relay")} if index == 2 else {}
                    vm = self.make_vm(name, self.config(disk=str(image), fast_boot=True), network="bridge",
                                      bridge_link=address, bridge_key=str(key_file), **helper)
                    guests.append(vm)
                for index, vm in enumerate(guests, 1):
                    self.login(vm)
                    self.cmd(vm, f"ip link set eth0 up && ip addr add 192.168.119.{index}/24 dev eth0 && echo OK", "OK")
                self.cmd(guests[0], "ping -c 1 -W 2 192.168.119.2 | grep '1 packets received'",
                         "1 packets transmitted, 1 packets received")
                bad_key = self.directory / "invalid-bridge.key"
                bad_key.write_bytes(bytes(32))
                invalid = self.call(data={"name": "invalid-bridge", "network": "bridge", "bridge_link": address,
                    "bridge_key": str(bad_key), "boot": self.config(disk=str(self.profile_disk("invalid-bridge")), fast_boot=True)
                })["id"]
                self.state_is(invalid, "failed")
                expect("bridge rejected" in self.call("/" + invalid)["error"], "invalid bridge key accepted")
            finally:
                for vm in guests:
                    self.stop(vm)
        print("PASS authenticated bridge link, Ethernet frames, stdio helper and key rejection", flush=True)


def termios_flags(fd):
    import termios
    return termios.tcgetattr(fd)[3]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("bin", "disk", "profile", "uefi-disk", "bios-disk", "bios-rom", "iso", "standard-iso", "seed", "password-file"):
        parser.add_argument("--" + name, type=lambda value: Path(value).resolve(), required=True)
    parser.add_argument("--bridge", action="store_true", help="also test a temporary TAP bridge and DHCP")
    parser.add_argument("--work-dir", type=Path, help="save the test directory instead of removing it")
    parser.add_argument("--only", choices=("function", "boot", "bridge", "link", "clock", "autoscale", "lan",
                                           "multi-lan", "nat-lan", "iptables-lan", "router", "router-service",
                                           "network-metrics"))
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
        if args.only in (None, "autoscale"):
            rig.autoscale_check()
        if args.only in (None, "clock"):
            rig.restore_clock_check()
        if args.only in (None, "boot"):
            rig.boot_checks()
        if args.only in (None, "lan"):
            rig.lan_check()
        if args.only in (None, "multi-lan"):
            rig.multi_lan_check()
        if args.only in (None, "nat-lan"):
            rig.nat_lan_check()
        if args.only in (None, "iptables-lan"):
            rig.iptables_lan_check()
        if args.only in (None, "router"):
            rig.router_check()
        if args.only in (None, "router-service"):
            rig.router_service_check()
        if args.only in (None, "network-metrics"):
            rig.network_metrics_check()
        if args.only in (None, "link"):
            rig.bridge_link_check()
        if args.bridge or args.only == "bridge":
            rig.bridge_check()

if __name__ == "__main__":
    main()
