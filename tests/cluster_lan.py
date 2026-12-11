#!/usr/bin/env python3
"""Exercise one cluster LAN VM and the TAP uplink in a rootless network namespace.

Run with REMU_DATABASE_URL pointing at a PostgreSQL Unix socket reachable inside
the namespace, for example a temporary socat proxy on the host.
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=lambda path: Path(path).resolve(), required=True)
    parser.add_argument("--iso", type=lambda path: Path(path).resolve(), required=True)
    args = parser.parse_args()
    if not os.environ.get("REMU_DATABASE_URL"):
        parser.error("set REMU_DATABASE_URL")
    subprocess.run(["ip", "link", "set", "lo", "up"], check=True)
    subprocess.run(["ip", "link", "add", "underlay0", "type", "dummy"], check=True)
    subprocess.run(["ip", "addr", "add", "10.230.0.1/24", "dev", "underlay0"], check=True)
    subprocess.run(["ip", "link", "set", "underlay0", "up"], check=True)
    cluster = "lan-" + uuid.uuid4().hex[:12]
    with tempfile.TemporaryDirectory(prefix="remu-cluster-lan-") as directory:
        state = Path(directory) / "state"
        log = Path(directory) / "daemon.log"
        api = f"http://127.0.0.1:{port()}"
        node = f"127.0.0.1:{port()}"

        def cli(*command, check=True):
            result = subprocess.run([str(args.bin / "remu"), "--api-url", api,
                "--token-file", str(state / "api.token"), *command],
                text=True, errors="replace", capture_output=True, timeout=35)
            if check and result.returncode:
                raise AssertionError(f"{command}: {result.stderr.strip()}")
            return result

        def json_cli(*command):
            return json.loads(cli(*command).stdout)

        with log.open("w") as output:
            daemon = subprocess.Popen([str(args.bin / "remud"), "--listen", api.removeprefix("http://"),
                "--node-listen", node, "--cluster", cluster, "--node-name", "node-a",
                "--underlay-ip", "10.230.0.1", "--snapshots", str(state)],
                stdout=output, stderr=output)
        try:
            wait(lambda: cli("cluster", "status", check=False).returncode == 0,
                "controller did not start", 20)
            network = json_cli("network", "create", "app", "--cidr", "10.42.20.0/24")
            wait(lambda: json_cli("network", "show", "app")["nodes"][0]["ready"],
                "LAN was not applied", 20)
            links = json.loads(subprocess.check_output(["ip", "-j", "link"], text=True))
            bridge = next(link["ifname"] for link in links
                if link.get("ifalias") == f"remu:{cluster}:{network['vni']}:bridge")
            subprocess.run(["ip", "addr", "add", "10.42.20.254/24", "dev", bridge], check=True)
            local_start = subprocess.run([str(args.bin / "remu"), "--api-url", f"http://{node}",
                "--token-file", str(state / "node-api.token"), "vm", "start",
                "--name", "unreserved", "--mem", "512", "--cdrom", str(args.iso),
                "--lan", "app"], text=True, capture_output=True, timeout=35)
            assert local_start.returncode != 0 and "managed by a cluster" in local_start.stderr
            vm = cli("vm", "start", "--name", "lan-test", "--mem", "512",
                "--cdrom", str(args.iso), "--lan", "app").stdout.strip()
            lease = json_cli("vm", "status", vm)["lan"]["address"]
            assert lease == "10.42.20.2", lease
            wait(lambda: "login:" in cli("vm", "console", "--log", vm).stdout,
                "guest login did not appear", 90)
            cli("vm", "send", vm, "root")
            wait(lambda: ":~#" in cli("vm", "console", "--log", vm).stdout,
                "guest root login failed", 20)
            cli("vm", "send", vm,
                "ip link set eth0 up && udhcpc -i eth0 -q -n >/dev/null 2>&1 && "
                "ping -c 1 -W 2 10.42.20.254 >/dev/null 2>&1; printf '\\nLANRESULT:%s\\n' \"$?\"")
            wait(lambda: "LANRESULT:0" in cli("vm", "console", "--log", vm).stdout,
                "VM could not ping the host over TAP", 20)
            subprocess.run(["ping", "-c", "1", "-W", "2", lease], check=True,
                stdout=subprocess.DEVNULL)
            json_cli("network", "create", "egress", "--cidr", "10.42.30.0/24",
                "--nat-gateway-node", "node-a")
            wait(lambda: json_cli("network", "show", "egress")["gateway_ready"],
                "shared NAT gateway was not applied", 20)
            nat_vm = cli("vm", "start", "--name", "nat-test", "--mem", "512",
                "--cdrom", str(args.iso), "--lan", "egress").stdout.strip()
            wait(lambda: "login:" in cli("vm", "console", "--log", nat_vm).stdout,
                "NAT guest login did not appear", 90)
            cli("vm", "send", nat_vm, "root")
            wait(lambda: ":~#" in cli("vm", "console", "--log", nat_vm).stdout,
                "NAT guest root login failed", 20)
            with socket.socket() as server:
                server.bind(("10.230.0.1", 0))
                server.listen(1)
                server.settimeout(20)
                host_port = server.getsockname()[1]
                cli("vm", "send", nat_vm,
                    "ip link set eth0 up && udhcpc -i eth0 -q -n >/dev/null 2>&1 && "
                    f"echo NAT_REQUEST | busybox nc -w 5 10.230.0.1 {host_port}; "
                    "printf '\\nNATRESULT:%s\\n' \"$?\"")
                connection, peer = server.accept()
                with connection:
                    assert peer[0] == "10.230.0.1", peer
                    assert b"NAT_REQUEST" in connection.recv(128)
                    connection.sendall(b"NAT_OK\n")
            wait(lambda: "NATRESULT:0" in cli("vm", "console", "--log", nat_vm).stdout
                and "NAT_OK" in cli("vm", "console", "--log", nat_vm).stdout,
                "shared NAT did not relay guest TCP", 20)
            no_gateway = cli("network", "forward", "create", "invalid-app",
                "--external-port", str(port()), "--lan", "app", "--target", f"{lease}:80",
                check=False)
            assert no_gateway.returncode != 0 and "gateway" in no_gateway.stderr
            boot = {
                "disk": "", "disk_controller": "ide", "create_disk_gib": 0,
                "cdrom": str(args.iso), "seed": "", "order": "cdrom", "firmware": "bios",
                "bios": "", "kernel": "", "initrd": "", "append": "",
                "fast_boot": False, "memory_mib": 512, "cpus": 1, "nic": "virtio-net",
                "no_network": False, "free_page_reporting": False,
                "debug_firmware": False,
            }
            template = Path(directory) / "boot.json"
            template.write_text(json.dumps(boot))
            group = json_cli("service-group", "create", "web", "--lan", "egress",
                "--source-node", "node-a", "--guest-port", "80",
                "--boot-json", str(template), "--min", "1", "--max", "1")
            assert group["members"] == []
            wait(lambda: len(json_cli("service-group", "show", "web")["members"]) == 1,
                "service group did not launch a VM", 40)
            member = json_cli("service-group", "show", "web")["members"][0]
            assert member["address"] != lease
            wait(lambda: json_cli("vm", "status", member["vm_id"])["state"] == "running",
                "service group VM did not run", 60)
            assert not json_cli("service-group", "show", "web")["members"][0]["ready"]
            wait(lambda: "login:" in cli("vm", "console", "--log", member["vm_id"]).stdout,
                "service group guest login did not appear", 90)
            cli("vm", "send", member["vm_id"], "root")
            wait(lambda: ":~#" in cli("vm", "console", "--log", member["vm_id"]).stdout,
                "service group guest login failed", 20)
            cli("vm", "send", member["vm_id"],
                "ip link set eth0 up && udhcpc -i eth0 -q -n >/dev/null 2>&1 && "
                "busybox nc -lk -p 80 -e /bin/cat >/tmp/nc.log 2>&1 & echo SERVICE_STARTED")
            wait(lambda: "SERVICE_STARTED" in cli("vm", "console", "--log", member["vm_id"]).stdout,
                "guest TCP service did not start", 20)
            wait(lambda: json_cli("service-group", "show", "web")["members"][0]["ready"],
                "TCP readiness did not observe the guest service", 20)
            group_port = port()
            json_cli("network", "forward", "create", "group-web", "--external-port",
                str(group_port), "--service-group", "web")
            wait(lambda: json_cli("network", "forward", "show", "group-web")["nodes"][0]["ready"],
                "service group forward was not applied", 20)
            with socket.create_connection(("10.230.0.1", group_port), timeout=5) as client:
                client.sendall(b"GROUP_ECHO\n")
                assert b"GROUP_ECHO" in client.recv(128)
            assert cli("service-group", "delete", "web", check=False).returncode != 0
            cli("network", "forward", "delete", "group-web")
            wait(lambda: cli("network", "forward", "show", "group-web", check=False).returncode != 0,
                "service group forward was not deleted", 20)
            cli("service-group", "delete", "web")
            wait(lambda: cli("service-group", "show", "web", check=False).returncode != 0,
                "service group did not stop and delete its member", 40)
            assert json_cli("vm", "status", member["vm_id"])["state"] == "stopped"
            scale = json_cli("service-group", "create", "scale-web", "--lan", "egress",
                "--source-node", "node-a", "--guest-port", "80", "--boot-json",
                str(template), "--min", "0", "--max", "2",
                "--connections-per-second", "1", "--request-timeout-secs", "120",
                "--scale-in-delay-secs", "15")
            assert scale["members"] == []
            scale_port = port()
            json_cli("network", "forward", "create", "scale-forward", "--external-port",
                str(scale_port), "--service-group", "scale-web")
            wait(lambda: json_cli("network", "forward", "show", "scale-forward")["nodes"][0]["ready"],
                "zero-member group forward did not bind", 20)
            with socket.create_connection(("10.230.0.1", scale_port), timeout=5) as client:
                client.settimeout(120)
                client.sendall(b"COLD_ECHO\n")
                wait(lambda: len(json_cli("service-group", "show", "scale-web")["members"]) == 1,
                    "pending TCP connection did not start a group member", 40)
                scale_member = json_cli("service-group", "show", "scale-web")["members"][0]
                wait(lambda: "login:" in cli("vm", "console", "--log", scale_member["vm_id"]).stdout,
                    "scale-from-zero VM did not boot", 90)
                cli("vm", "send", scale_member["vm_id"], "root")
                wait(lambda: ":~#" in cli("vm", "console", "--log", scale_member["vm_id"]).stdout,
                    "scale-from-zero root login failed", 20)
                cli("vm", "send", scale_member["vm_id"],
                    "ip link set eth0 up && udhcpc -i eth0 -q -n >/dev/null 2>&1 && "
                    "busybox nc -lk -p 80 -e /bin/cat >/tmp/nc.log 2>&1 & echo SCALE_READY")
                wait(lambda: json_cli("service-group", "show", "scale-web")["members"][0]["ready"],
                    "scale-from-zero service did not become ready", 25)
                assert b"COLD_ECHO" in client.recv(128)
            for _ in range(15):
                with socket.create_connection(("10.230.0.1", scale_port), timeout=5) as client:
                    client.settimeout(5)
                    client.sendall(b"BURST\n")
                    assert b"BURST" in client.recv(128)
            wait(lambda: len(json_cli("service-group", "show", "scale-web")["members"]) == 2,
                "connection demand did not scale group out", 40)
            members = json_cli("service-group", "show", "scale-web")["members"]
            second = next(item for item in members if item["vm_id"] != scale_member["vm_id"])
            wait(lambda: "login:" in cli("vm", "console", "--log", second["vm_id"]).stdout,
                "scale-out VM did not boot", 90)
            cli("vm", "send", second["vm_id"], "root")
            wait(lambda: ":~#" in cli("vm", "console", "--log", second["vm_id"]).stdout,
                "scale-out root login failed", 20)
            cli("vm", "send", second["vm_id"],
                "ip link set eth0 up && udhcpc -i eth0 -q -n >/dev/null 2>&1 && "
                "busybox nc -lk -p 80 -e /bin/cat >/tmp/nc.log 2>&1 & echo SECOND_READY")
            wait(lambda: all(item["ready"] for item in
                json_cli("service-group", "show", "scale-web")["members"]),
                "scale-out member did not become ready", 25)
            wait(lambda: any(item["draining"] for item in
                json_cli("service-group", "show", "scale-web")["members"]),
                "idle member did not enter draining state", 45)
            wait(lambda: len(json_cli("service-group", "show", "scale-web")["members"]) < 2,
                "drained member did not stop", 35)
            cli("network", "forward", "delete", "scale-forward")
            wait(lambda: cli("network", "forward", "show", "scale-forward", check=False).returncode != 0,
                "scale forward did not delete", 20)
            cli("service-group", "delete", "scale-web")
            wait(lambda: cli("service-group", "show", "scale-web", check=False).returncode != 0,
                "scale group did not delete", 50)
            print(f"PASS {cluster}: global IPAM, DHCP, shared NAT, fixed/group forwarding, scale from zero, out and in")
        except Exception:
            print(log.read_text()[-3000:])
            print(cli("network", "show", "app", check=False).stdout[-3000:])
            if "member" in locals():
                print(cli("vm", "console", "--log", member["vm_id"], check=False).stdout[-3000:])
            if "nat_vm" in locals():
                print(cli("vm", "console", "--log", nat_vm, check=False).stdout[-3000:])
            if "scale_member" in locals():
                print(cli("vm", "console", "--log", scale_member["vm_id"], check=False).stdout[-3000:])
            raise
        finally:
            daemon.terminate()
            daemon.wait(timeout=15)


if __name__ == "__main__":
    main()
