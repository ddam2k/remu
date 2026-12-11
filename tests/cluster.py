#!/usr/bin/env python3
"""Exercise PostgreSQL cluster management using loopback KVM processes on one host."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import signal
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
    allowed = os.sched_getaffinity(0)
    if len(allowed) < 2:
        parser.error("the test uses at least two available CPUs")
    cluster = "test-" + uuid.uuid4().hex[:12]
    with tempfile.TemporaryDirectory(prefix="remu-cluster-test-") as work:
        directory = Path(work)
        admin = directory / "combined" / "api.token"
        secondary_token = directory / "secondary" / "api.token"
        addresses = [f"127.0.0.1:{port()}" for _ in range(4)]
        combined, local, secondary, controller = addresses
        processes = []

        def launch(label, address, *flags, cpus=None):
            def affinity():
                os.sched_setaffinity(0, cpus)

            with (directory / f"{label}.log").open("w") as log:
                process = subprocess.Popen(
                    [args.bin / "remud", "--listen", address,
                     "--snapshots", directory / label, *flags],
                    stdout=log, stderr=log, preexec_fn=affinity if cpus else None,
                )
            processes.append(process)
            return process

        def cli(address, token, *command, check=True):
            result = subprocess.run(
                [args.bin / "remu", "--api-url", f"http://{address}",
                 "--token-file", token, *command],
                capture_output=True, text=True, timeout=35,
            )
            if check and result.returncode:
                raise AssertionError(f"{command}: {result.stderr.strip()}")
            return result

        def run(*command, check=True, address=combined):
            return cli(address, admin, *command, check=check)

        def status(address=combined):
            result = run("cluster", "status", address=address, check=False)
            return json.loads(result.stdout) if result.returncode == 0 else {}

        def node_ready(name):
            result = run("node", "show", name, check=False)
            return result.returncode == 0 and json.loads(result.stdout)["state"] == "ready"

        def node_has_active(name):
            return json.loads(run("node", "show", name).stdout)["active_vms"] > 0

        def wait_node(name):
            wait(lambda: node_ready(name), f"{name} did not become ready", 20)

        def guest(vm, address=combined):
            return json.loads(run("vm", "status", vm, address=address).stdout)

        def boot(name, *options, address=combined):
            return run("vm", "start", "--name", name, "--mem", "512", "--cdrom", str(args.iso),
                       "--no-network", *options, address=address).stdout.strip()

        try:
            launch("combined", combined, "--cluster", cluster, "--node-name", "primary",
                   "--node-listen", local)
            secondary_process = launch("secondary", secondary, "--role", "node", cpus={min(allowed)})
            wait_node("primary")
            wait(lambda: cli(secondary, secondary_token, "vm", "list", check=False).returncode == 0,
                 "secondary node did not start", 15)
            run("node", "add", "secondary", "--url", f"http://{secondary}",
                "--node-token-file", str(secondary_token))
            wait_node("secondary")
            launch("controller", controller, "--role", "controller", "--cluster", cluster,
                   "--token-file", admin)
            wait(lambda: status(controller).get("ready_nodes") == 2, "second controller not ready", 20)
            assert status()["available"]["cpus"] >= 3

            assert run("node", "update", "primary", "--ingress-bind-ip", "127.0.0.1",
                check=False).returncode != 0
            changed = json.loads(run("node", "update", "primary", "--ingress-bind-ip", "192.0.2.10").stdout)
            assert changed["ingress_bind_ip"] == "192.0.2.10"
            network = json.loads(run("network", "create", "app", "--cidr", "10.42.20.0/24").stdout)
            assert network["cidr"] == "10.42.20.0/24" and not network["nat"]["enabled"]
            assert network["vni"] > 1
            assert run("network", "create", "app", "--cidr", "10.42.20.0/24", check=False).returncode != 0
            assert json.loads(run("network", "show", "app").stdout)["vni"] == network["vni"]

            boot_args = ("--request-id", "retryable", "--create-disk", "1", str(directory / "guest.img"))
            first = boot("automatic", *boot_args)
            assert boot("automatic", *boot_args, address=controller) == first
            assert guest(first, controller)["node"] == "primary"
            assert guest(first, controller)["disk_bytes"] == 1 << 30
            assert node_has_active("primary")
            assert run("node", "delete", "primary", check=False).returncode != 0

            with ThreadPoolExecutor(max_workers=2) as workers:
                def start_secondary(address):
                    return run("vm", "start", "--name", f"contender-{address.split(':')[1]}",
                               "--node", "secondary", "--cpus", "1", "--mem", "512",
                               "--cdrom", str(args.iso), "--no-network", check=False, address=address)
                attempts = list(workers.map(start_secondary, [combined, controller]))
            assert sum(result.returncode == 0 for result in attempts) == 1, attempts
            second = next(result.stdout.strip() for result in attempts if result.returncode == 0)
            assert guest(second)["node"] == "secondary"
            assert second in run("vm", "list", "--node", "secondary").stdout
            assert first not in run("vm", "list", "--node", "secondary").stdout
            try:
                wait(lambda: "login:" in run("vm", "console", "--log", first).stdout,
                     "VM serial console did not reach login", 90)
            except AssertionError:
                print(run("vm", "console", "--log", first, check=False).stdout[-2500:])
                raise
            run("vm", "stop", second, address=controller)
            copied = boot("copied-boot", "--node", "secondary", "--source-node", "primary")
            assert guest(copied)["node"] == "secondary"
            assert list((directory / "secondary" / "artifacts").glob("*")), "boot ISO was not copied"
            run("vm", "stop", copied)
            run("vm", "stop", first)
            assert guest(first)["state"] == "stopped"
            secondary_process.send_signal(signal.SIGSTOP)
            try:
                wait(lambda: status().get("ready_nodes") == 1, "unreachable node still counted", 25)
                node = json.loads(run("node", "show", "secondary").stdout)
                assert node["state"] == "unreachable" and node["available"]["cpus"] == 0
                assert run("node", "delete", "secondary", check=False).returncode != 0
            finally:
                secondary_process.send_signal(signal.SIGCONT)
            wait_node("secondary")
            run("node", "delete", "secondary")
            assert status()["nodes"] == 1
            run("node", "delete", "primary")
            assert status()["nodes"] == status()["vms"] == 0
            print(f"PASS {cluster}: node settings, network create, combined, two controllers, resource aggregation, placement, contention, VM monitoring, console, and shutdown")
        except Exception:
            for log in directory.glob("*.log"):
                print(f"{log.name}:\n{log.read_text()[-3000:]}")
            raise
        finally:
            for process in reversed(processes):
                if process.poll() is None:
                    process.terminate()
                process.wait(timeout=15)


if __name__ == "__main__":
    main()
