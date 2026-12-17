#!/usr/bin/env python3
"""Exercise an Alpine VM on node B using the shared NAT gateway on node A.

Run inside `unshare -Urn` with REMU_DATABASE_URL set to a PostgreSQL Unix
socket proxy visible in both network namespaces.
"""
import argparse
import json
import os
from pathlib import Path
import re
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
    parser.add_argument("--snapshot", type=lambda path: Path(path).resolve())
    parser.add_argument("--forward-check", action="store_true")
    parser.add_argument("--networkonly", action="store_true",
        help="Run node A without VM hosting and verify remote TCP and UDP forwarding")
    parser.add_argument("--networkonly-bin", type=lambda path: Path(path).resolve(), nargs="+",
        help="Command to run the network-only daemon, such as an ARM64 emulator and binary")
    args = parser.parse_args()
    if args.networkonly and args.snapshot:
        parser.error("--snapshot requires VM storage on node A")
    if args.networkonly_bin and not args.networkonly:
        parser.error("--networkonly-bin requires --networkonly")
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
            if args.snapshot:
                assert (args.snapshot / "manifest.json").is_file()
                state_a.mkdir()
                (state_a / args.snapshot.name).symlink_to(args.snapshot, target_is_directory=True)
            api_a = f"http://127.0.0.1:{port()}"
            api_b = f"http://127.0.0.1:{port()}"
            local_a, local_b = port(), port()
            public_b = port()

            def cli(*command, check=True, timeout=35):
                result = subprocess.run([str(args.bin / "remu"), "--api-url", api_a,
                    "--token-file", str(state_a / "api.token"), *command],
                    text=True, errors="replace", capture_output=True, timeout=timeout)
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
                command_a = [str(args.bin / "remud"), "--listen",
                    api_a.removeprefix("http://"), "--cluster", cluster, "--snapshots", str(state_a)]
                if args.networkonly:
                    command_a += ["--role", "controller"]
                else:
                    command_a += ["--node-listen", f"127.0.0.1:{local_a}",
                        "--node-name", "node-a", "--underlay-ip", "10.230.0.1"]
                daemon_a = subprocess.Popen(command_a, stdout=output, stderr=output)
            processes.append(daemon_a)
            try:
                wait(lambda: cli("cluster", "status", check=False).returncode == 0,
                    "controller did not start", 20)
                if args.networkonly:
                    network_state = root / "network-a"
                    network_url = f"http://127.0.0.1:{local_a}"
                    node_token = network_state / "api.token"
                    network_command = args.networkonly_bin or [args.bin / "remud"]
                    with (root / "network-a.log").open("w") as output:
                        processes.append(subprocess.Popen([*map(str, network_command), "--networkonly",
                            "--listen", network_url.removeprefix("http://"),
                            "--snapshots", str(network_state)], stdout=output, stderr=output))
                    wait(node_token.is_file, "network-only token was not created", 20)
                    wait(lambda: cli("node", "add", "node-a", "--url", network_url,
                        "--node-token-file", str(node_token), "--underlay-ip", "10.230.0.1",
                        check=False).returncode == 0, "network-only node did not join", 20)
                    wait(lambda: json_cli("node", "show", "node-a")["network_only"],
                        "controller did not observe network-only mode", 20)
                    node = json_cli("node", "show", "node-a")
                    assert node["available"] == {"cpus": 0, "memory_mib": 0, "disk_bytes": 0}
                    rejected = cli("vm", "start", "--node", "node-a", "--name", "blocked",
                        "--cdrom", str(args.iso), check=False)
                    assert rejected.returncode, "controller accepted a VM on the network-only node"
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
                if args.forward_check or args.networkonly:
                    cli("vm", "send", vm,
                        "busybox nc -lk -p 8080 -e /bin/cat >/tmp/forward.log 2>&1 & echo FORWARD_STARTED")
                    wait(lambda: "FORWARD_STARTED" in cli("vm", "console", "--log", vm).stdout,
                        "guest forward service did not start", 20)
                    guest_ip = json_cli("vm", "status", vm)["lan"]["address"]

                    forward_port = port()
                    json_cli("network", "forward", "create", "remote-web", "--external-port",
                        str(forward_port), "--lan", "egress", "--target", f"{guest_ip}:8080")
                    wait(lambda: len(json_cli("network", "forward", "show", "remote-web")["nodes"]) == 2
                        and all(item["ready"] for item in
                            json_cli("network", "forward", "show", "remote-web")["nodes"]),
                        "cluster forward did not bind on both nodes", 20)
                    json_cli("node", "update", "node-b", "--ingress-bind-ip", "10.230.0.2")
                    wait(lambda: next(item for item in
                        json_cli("network", "forward", "show", "remote-web")["nodes"]
                        if item["name"] == "node-b")["bind_ip"] == "10.230.0.2",
                        "node B forward did not rebind", 20)

                    def check_forward(command, destination, external_port, expected_peer):
                        script = ("import socket,sys,time; "
                            f"s=socket.create_connection(('{destination}',{external_port}),timeout=10); "
                            "s.sendall(b'FORWARD_ECHO'); "
                            "sys.stdout.write(s.recv(12).decode()+'\\n'); sys.stdout.flush(); time.sleep(5)")
                        client = subprocess.Popen([*command, "python3", "-c", script],
                            text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                        try:
                            reply = client.stdout.readline().strip()
                            if reply != "FORWARD_ECHO":
                                raise AssertionError(f"forward TCP reply {reply!r}, stderr={client.stderr.read()!r}")
                            cli("vm", "send", vm, "netstat -nt; echo FORWARD_PEERS")
                            pattern = (rf"(?:::ffff:)?{re.escape(guest_ip)}:8080\s+"
                                rf"(?:::ffff:)?{re.escape(expected_peer)}:\d+")
                            wait(lambda: re.search(pattern, cli("vm", "console", "--log", vm).stdout),
                                f"guest did not see original client IP {expected_peer}", 4)
                        finally:
                            client.terminate()
                            client.wait(timeout=10)

                    check_forward(["nsenter", "-t", str(peer.pid), "-n"], "10.230.0.1",
                        forward_port, "10.230.0.2")
                    check_forward([], "10.230.0.2", forward_port, "10.230.0.1")
                    with socket.create_connection(("10.230.0.2", forward_port), timeout=5) as old_client:
                        old_client.settimeout(5)
                        old_client.sendall(b"BEFORE_UPDATE")
                        assert old_client.recv(32) == b"BEFORE_UPDATE"
                        cli("vm", "send", vm,
                            "busybox nc -lk -p 8083 -e /bin/cat >/tmp/forward-new.log 2>&1 & echo FORWARD_NEW")
                        wait(lambda: "FORWARD_NEW" in cli("vm", "console", "--log", vm).stdout,
                            "new guest TCP service did not start", 20)
                        json_cli("network", "forward", "update", "remote-web", "--lan", "egress",
                            "--target", f"{guest_ip}:8083")
                        wait(lambda: all(item["ready"] and item["targets"] == [f"{guest_ip}:8083"]
                            for item in json_cli("network", "forward", "show", "remote-web")["nodes"]),
                            "forward target update did not reach both nodes", 20)
                        old_client.sendall(b"AFTER_UPDATE")
                        assert old_client.recv(32) == b"AFTER_UPDATE"
                        with socket.create_connection(("10.230.0.2", forward_port), timeout=5) as new_client:
                            new_client.settimeout(5)
                            new_client.sendall(b"NEW_TARGET")
                            assert new_client.recv(32) == b"NEW_TARGET"
                            cli("vm", "send", vm, "netstat -nt; echo UPDATED_TARGET")
                            wait(lambda: re.search(rf"{re.escape(guest_ip)}:8083\s+",
                                cli("vm", "console", "--log", vm).stdout),
                                "new TCP connection did not use updated target", 5)
                    cli("vm", "send", vm,
                        "busybox nc -u -lk -p 8081 -e /bin/cat >/tmp/udp.log 2>&1 & echo UDP_STARTED")
                    wait(lambda: "UDP_STARTED" in cli("vm", "console", "--log", vm).stdout,
                        "guest UDP service did not start", 20)
                    udp_port = port()
                    json_cli("network", "forward", "create", "remote-udp", "--protocol", "udp",
                        "--external-port", str(udp_port), "--lan", "egress",
                        "--target", f"{guest_ip}:8081")
                    wait(lambda: all(item["ready"] for item in
                        json_cli("network", "forward", "show", "remote-udp")["nodes"]),
                        "cluster UDP forward did not bind on both nodes", 20)
                    assert cli("network", "forward", "create", "duplicate-udp", "--protocol",
                        "udp", "--external-port", str(port()), "--lan", "egress",
                        "--target", f"{guest_ip}:8081", check=False).returncode != 0
                    udp_client = ("import socket; s=socket.socket(socket.AF_INET,socket.SOCK_DGRAM); "
                        "s.settimeout(5); s.sendto(b'UDP_ECHO', ('%s', %d)); "
                        "assert s.recv(32)==b'UDP_ECHO'")
                    subprocess.run(["nsenter", "-t", str(peer.pid), "-n", "python3", "-c",
                        udp_client % ("10.230.0.1", udp_port)], check=True, timeout=12)
                    cli("vm", "send", vm,
                        "busybox nc -u -lk -p 8082 -e /bin/cat >/tmp/udp-b.log 2>&1 & echo UDP_B_STARTED")
                    wait(lambda: "UDP_B_STARTED" in cli("vm", "console", "--log", vm).stdout,
                        "second guest UDP service did not start", 20)
                    udp_port_b = port()
                    json_cli("network", "forward", "create", "remote-udp-b", "--protocol", "udp",
                        "--external-port", str(udp_port_b), "--lan", "egress",
                        "--target", f"{guest_ip}:8082")
                    wait(lambda: all(item["ready"] for item in
                        json_cli("network", "forward", "show", "remote-udp-b")["nodes"]),
                        "second UDP forward did not bind on both nodes", 20)
                    subprocess.run(["python3", "-c", udp_client % ("10.230.0.2", udp_port_b)],
                        check=True, timeout=12)
                    cli("network", "forward", "delete", "remote-udp-b")
                    cli("network", "forward", "delete", "remote-udp")
                    wait(lambda: cli("network", "forward", "show", "remote-udp",
                        check=False).returncode != 0, "cluster UDP forward did not delete", 20)
                    cli("network", "forward", "delete", "remote-web")
                    wait(lambda: cli("network", "forward", "show", "remote-web",
                        check=False).returncode != 0, "cluster forward did not delete", 20)
                if args.snapshot:
                    cloned = cli("vm", "start", "--node", "node-b", "--source-node", "node-a",
                        "--snapshot-template", args.snapshot.name, "--name", "cold-clone",
                        "--lan", "egress", timeout=600).stdout.strip()
                    assert json_cli("vm", "status", cloned)["node"] == "node-b"
                    wait(lambda: "login:" in cli("vm", "console", "--log", cloned).stdout,
                        "copied snapshot did not cold boot on node B", 90)
                    cli("vm", "stop", cloned)
                suffix = ", cross-node cold snapshot boot" if args.snapshot else ""
                if args.forward_check or args.networkonly:
                    suffix += ", original-IP TCP and UDP forward"
                if args.networkonly:
                    suffix += ", network-only node A"
                print(f"PASS {cluster}: node B Alpine VM → VXLAN → node A shared NAT → host TCP{suffix}")
            except Exception:
                print((root / "a.log").read_text()[-3000:])
                print((root / "b.log").read_text()[-3000:])
                if args.networkonly and (root / "network-a.log").is_file():
                    print((root / "network-a.log").read_text()[-3000:])
                for label, command in [("a", ["bridge", "fdb", "show"]),
                    ("b", ["nsenter", "-t", str(peer.pid), "-n", "bridge", "fdb", "show"])]:
                    output = subprocess.check_output(command, text=True)
                    print(label, "FDB:", "\n".join(line for line in output.splitlines()
                        if "02:fd:" in line or "02:ff:" in line or "02:00:0a:2a:1e:02" in line))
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
