#!/usr/bin/env python3
"""Exercise an Alpine VM on node B using the shared NAT gateway on node A.

Run inside `unshare -Urn` with REMU_DATABASE_URL set to a PostgreSQL Unix
socket proxy visible in both network namespaces.
"""
import argparse
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import uuid

from alpine import port, wait


def run(*command):
    subprocess.run(command, check=True, stdout=subprocess.DEVNULL)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=lambda path: Path(path).resolve(), required=True)
    parser.add_argument("--iso", type=lambda path: Path(path).resolve(), required=True)
    args = parser.parse_args()
    if not os.environ.get("REMU_DATABASE_URL"):
        parser.error("set REMU_DATABASE_URL")
    cluster = "nat-" + uuid.uuid4().hex[:12]
    peer = subprocess.Popen(["unshare", "-n", "sleep", "1000"])
    processes = []
    try:
        run("ip", "link", "set", "lo", "up")
        run("ip", "link", "add", "underlay-a", "type", "veth", "peer", "name", "underlay-b")
        run("ip", "link", "set", "underlay-b", "netns", str(peer.pid))
        run("ip", "addr", "add", "10.230.0.1/24", "dev", "underlay-a")
        run("ip", "link", "set", "underlay-a", "up")
        run("nsenter", "-t", str(peer.pid), "-n", "ip", "link", "set", "lo", "up")
        run("nsenter", "-t", str(peer.pid), "-n", "ip", "addr", "add", "10.230.0.2/24", "dev", "underlay-b")
        run("nsenter", "-t", str(peer.pid), "-n", "ip", "link", "set", "underlay-b", "up")
        with tempfile.TemporaryDirectory(prefix="remu-cluster-nat-") as directory:
            root = Path(directory)
            state_a, state_b = root / "a", root / "b"
            api_a = f"http://127.0.0.1:{port()}"
            api_b = f"http://127.0.0.1:{port()}"
            local_a, local_b = port(), port()
            public_b = port()

            def cli(*command, check=True):
                result = subprocess.run([str(args.bin / "remu"), "--api-url", api_a,
                    "--token-file", str(state_a / "api.token"), *command],
                    text=True, errors="replace", capture_output=True, timeout=35)
                if check and result.returncode:
                    raise AssertionError(f"{command}: {result.stderr.strip()}")
                return result

            def json_cli(*command):
                return json.loads(cli(*command).stdout)

            with (root / "proxy-b.log").open("w") as output:
                proxy = subprocess.Popen(["nsenter", "-t", str(peer.pid), "-n", "socat",
                    f"TCP-LISTEN:{public_b},fork,reuseaddr",
                    f"TCP:127.0.0.1:{local_b}"], stdout=output, stderr=output)
            processes.append(proxy)
            with (root / "proxy-a.log").open("w") as output:
                proxy_a = subprocess.Popen(["socat",
                    f"TCP-LISTEN:{public_b},bind=127.0.0.1,fork,reuseaddr",
                    f"TCP:10.230.0.2:{public_b}"], stdout=output, stderr=output)
            processes.append(proxy_a)
            with (root / "b.log").open("w") as output:
                daemon_b = subprocess.Popen(["nsenter", "-t", str(peer.pid), "-n",
                    str(args.bin / "remud"), "--listen", api_b.removeprefix("http://"),
                    "--node-listen", f"127.0.0.1:{local_b}", "--node-url",
                    f"http://127.0.0.1:{public_b}", "--cluster", cluster,
                    "--node-name", "node-b", "--underlay-ip", "10.230.0.2",
                    "--snapshots", str(state_b)], stdout=output, stderr=output)
            processes.append(daemon_b)
            with (root / "a.log").open("w") as output:
                daemon_a = subprocess.Popen([str(args.bin / "remud"), "--listen",
                    api_a.removeprefix("http://"), "--node-listen", f"127.0.0.1:{local_a}",
                    "--cluster", cluster, "--node-name", "node-a", "--underlay-ip",
                    "10.230.0.1", "--snapshots", str(state_a)], stdout=output, stderr=output)
            processes.append(daemon_a)
            try:
                wait(lambda: cli("cluster", "status", check=False).returncode == 0,
                    "controller did not start", 20)
                wait(lambda: json_cli("cluster", "status")["nodes"] == 2,
                    "both nodes did not join", 20)
                json_cli("network", "create", "egress", "--cidr", "10.42.30.0/24",
                    "--nat-gateway-node", "node-a")
                wait(lambda: len(json_cli("network", "show", "egress")["nodes"]) == 2
                    and all(item["ready"] for item in json_cli("network", "show", "egress")["nodes"])
                    and json_cli("network", "show", "egress")["gateway_ready"],
                    "cross-node NAT LAN was not applied", 30)
                vm = cli("vm", "start", "--node", "node-b", "--name", "remote-nat",
                    "--mem", "512", "--cdrom", str(args.iso), "--lan", "egress").stdout.strip()
                wait(lambda: "login:" in cli("vm", "console", "--log", vm).stdout,
                    "remote VM login did not appear", 90)
                cli("vm", "send", vm, "root")
                wait(lambda: ":~#" in cli("vm", "console", "--log", vm).stdout,
                    "remote VM login failed", 20)
                with socket.socket() as server:
                    server.bind(("10.230.0.1", 0))
                    server.listen(1)
                    server.settimeout(25)
                    host_port = server.getsockname()[1]
                    cli("vm", "send", vm,
                        "ip link set eth0 up && udhcpc -i eth0 -q -n >/dev/null 2>&1 && "
                        f"echo REMOTE_REQUEST | busybox nc -w 8 10.230.0.1 {host_port}; "
                        "printf '\\nREMOTE_RESULT:%s\\n' \"$?\"")
                    connection, address = server.accept()
                    with connection:
                        assert address[0] == "10.230.0.1", address
                        assert b"REMOTE_REQUEST" in connection.recv(128)
                        connection.sendall(b"REMOTE_OK\n")
                wait(lambda: "REMOTE_RESULT:0" in cli("vm", "console", "--log", vm).stdout
                    and "REMOTE_OK" in cli("vm", "console", "--log", vm).stdout,
                    "remote VM NAT TCP response was lost", 20)
                print(f"PASS {cluster}: node B Alpine VM → VXLAN → node A shared NAT → host TCP")
            except Exception:
                print((root / "a.log").read_text()[-3000:])
                print((root / "b.log").read_text()[-3000:])
                if "vm" in locals():
                    print(cli("vm", "console", "--log", vm, check=False).stdout[-3000:])
                raise
    finally:
        for process in reversed(processes):
            process.terminate()
        for process in reversed(processes):
            process.wait(timeout=15)
        peer.terminate()
        peer.wait(timeout=15)


if __name__ == "__main__":
    main()
