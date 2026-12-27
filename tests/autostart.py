#!/usr/bin/env python3
"""Verify Linux and OCI autostart across cold boots and workload failures."""

import argparse
import fcntl
import json
from pathlib import Path
import re
import subprocess
import tempfile
import time

from alpine import Rig, copy, expect, wait


def restart_probe(phase):
    if phase != "changed":
        return ""
    # Only the third launch can reach the success marker on this boot.
    return (
        'file=/run/remu-autostart-test-attempt; '
        'attempt=$(cat "$file" 2>/dev/null || echo 0); '
        'attempt=$((attempt + 1)); echo "$attempt" > "$file"; '
        'case "$attempt" in 1) exit 7;; 2) kill -KILL "$$";; esac; '
    )


def check_single_launch(read_log, marker):
    time.sleep(6)  # Allow a full restart interval after the program exits.
    expect(read_log().count(marker) == 1, f"unexpected repeat of {marker}")


def check_system_log(rig, vm, events, codes, reason):
    rows = rig.call(f"/{vm}/system-logs")
    latest = list(reversed(rows[:len(events)]))
    expect([row["event"] for row in latest] == events, f"unexpected system log: {latest}")
    expect([row["exit_code"] for row in latest if row["event"] == "program_exit"] == codes,
           f"unexpected program exit codes: {latest}")
    expected_reasons = {0: "normal_exit", 7: "nonzero_exit", 137: "signal"}
    for row in latest:
        if row["event"] == "program_exit":
            expect(row["reason"] == expected_reasons[row["exit_code"]], f"unexpected exit reason: {row}")
    times = [row["timestamp_ms"] for row in latest]
    expect(times == sorted(times) and times[0] > 0, f"invalid system log timestamps: {times}")
    expect(latest[-1]["reason"] == reason, f"unexpected VM stop reason: {latest[-1]}")


def check_auto_shutdown(rig, vm, code, start="vm_start"):
    rig.state_is(vm, "stopped", 90)
    check_system_log(rig, vm, [start, "vm_running", "boot_complete", "program_start",
                               "program_exit", "vm_stop_requested", "vm_stopped"],
                     [code], "autostart_exit")


def check_recovery(rig, vm):
    rig.state_is(vm, "running")
    rig.stop(vm)
    check_system_log(rig, vm, ["vm_restart", "vm_running", "boot_complete", "program_start",
                               "program_exit", "program_restart", "program_exit", "program_restart",
                               "program_exit", "vm_stop_requested", "vm_stopped"],
                     [7, 137, 0], "user_stop")
    rows = rig.call(f"/{vm}/system-logs")
    expect(any(row["event"] == "vm_start" for row in rows), "first boot log was lost")


def startup(phase):
    script = restart_probe(phase) + (
        '. /etc/os-release; '
        'previous=$(cat /var/tmp/remu-autostart-test-phase 2>/dev/null || true); '
        'printf "%s\\n" "$1" > /var/tmp/remu-autostart-test-phase; '
        'printf "REMU_AUTOSTART %s %s previous=%s\\n" "$ID" "$1" "$previous" > /dev/ttyS0; '
        'sync'
    )
    if phase == "first":
        script += '; exit 7'
    return {"enabled": True, "restart_on_failure": phase == "changed",
            "container": False, "entrypoint": [],
            "command": ["/bin/sh", "-ec", script, "remu-autostart", phase]}


def save_log(rig, vm, path):
    try:
        path.write_text(rig.console(vm))
    except Exception as error:
        path.write_text(str(error))


def test_images(args, directory):
    rig = Rig(args, directory)
    directory = Path(directory)
    images = {name: getattr(args, name) for name in ("alpine", "rocky", "ubuntu")
              if getattr(args, name) is not None}
    disks = {}
    for name, image in images.items():
        disk = directory / f"{name}.raw"
        with image.open("rb") as source:
            fcntl.flock(source, fcntl.LOCK_EX | fcntl.LOCK_NB)
            copy(image, disk)
        disks[name] = disk

    vms, failures = {}, []
    try:
        rig.start_server()
        if args.underlay_ip:
            wait(lambda: any(node.get("network_ready") for node in rig.call(resource="/v1/nodes")),
                 "test LAN did not become ready", 30)
            rig.cli("network", "create", "autostart", "--cidr", "10.42.61.0/24",
                    "--nat-gateway-node", "alpine", stdout=subprocess.DEVNULL)
            wait(lambda: rig.call(resource="/v1/networks/autostart")["gateway_ready"],
                 "test NAT gateway did not become ready", 30)
        for name, disk in disks.items():
            try:
                boot = dict(disk=str(disk), firmware="uefi", disk_controller="virtio-blk",
                            nic="virtio-net", no_network=not bool(args.underlay_ip), cpus=2,
                            memory_mib=512 if name == "alpine" else 1536,
                            autostart=startup("first"))
                vm = rig.make_vm(name, boot, **({"lan": "autostart"} if args.underlay_ip else {}))
                vms[name] = vm
                print(f"{name}: VM {vm} started", flush=True)
            except Exception as error:
                failures.append(f"{name}: {error}")

        for name, vm in vms.items():
            try:
                rig.text(vm, rf"REMU_AUTOSTART {name} first previous=\r*\n", args.timeout)
                check_auto_shutdown(rig, vm, 7)
                save_log(rig, vm, directory / f"{name}-first.log")
                print(f"{name}: exit 7 powered off VM", flush=True)
                settings_path = directory / f"{name}-startup.json"
                settings_path.write_text(json.dumps(startup("changed")))
                rig.cli("vm", "autostart", vm, "--config", settings_path,
                        stdout=subprocess.DEVNULL)
                config = rig.call(f"/{vm}/autostart")
                expect(config == startup("changed"), "saved autostart differs from request")
                rig.call(f"/{vm}/start", {}, status=202)
                rig.state_is(vm, "running")
                rig.text(vm, rf"REMU_AUTOSTART {name} changed previous=first\r*\n", args.timeout)
                check_single_launch(lambda: rig.console(vm), f"REMU_AUTOSTART {name} changed")
                save_log(rig, vm, directory / f"{name}-changed.log")
                check_recovery(rig, vm)
                print(f"{name}: recovered from exit 7 and SIGKILL, then stopped", flush=True)
            except Exception as error:
                save_log(rig, vm, directory / f"{name}-failure.log")
                failures.append(f"{name}: {error}")
                print(f"{name}: FAILED; log saved", flush=True)
        for failure in failures:
            print(failure, flush=True)
    finally:
        for vm in vms.values():
            try:
                if rig.call(f"/{vm}")["state"] not in ("stopped", "failed"):
                    rig.stop(vm)
            except Exception:
                pass
        rig.stop_server()
    expect(not failures, "one or more native image autostart tests failed")


def oci_startup(phase):
    script = restart_probe(phase) + f'. /etc/os-release; printf "REMU_OCI_AUTOSTART %s %s\\n" "$ID" {phase}'
    config = {"enabled": True, "container": True,
              "entrypoint": ["/bin/sh", "-ec" if phase == "first" else "-c"],
              "command": [script]}
    if phase == "changed":
        config["restart_on_failure"] = True
    elif phase == "once":
        config["restart_on_failure"] = False
        config["command"][0] += '; exit 7'
    return config


def test_oci_images(args, directory):
    rig = Rig(args, directory)
    directory = Path(directory)
    volumes = rig.state / "volumes"
    volumes.mkdir(parents=True)
    with args.container_base.open("rb") as source:
        fcntl.flock(source, fcntl.LOCK_SH | fcntl.LOCK_NB)
        copy(args.container_base, volumes / "container-base.raw")
    vms, failures = {}, []

    def log(vm):
        return rig.call(f"/{vm}/console?port=1", raw=True)[0]

    def marker(vm, name, phase):
        expected = rf"REMU_OCI_AUTOSTART {name} {phase}\r*\n"

        def printed():
            try:
                return re.search(expected, log(vm))
            except RuntimeError as error:
                # A cold start replaces the node entry before ttyS1 is ready.
                if "HTTP 404" not in str(error):
                    raise
                return False

        try:
            wait(printed, f"{name} did not print {phase}", args.timeout)
        except AssertionError as error:
            raise AssertionError(f"{error}; serial: {log(vm)[-2000:]}") from error

    try:
        rig.start_server()
        for reference in args.oci:
            name, image = reference.split("=", 1)
            try:
                storage = rig.call(resource=f"/v1/storage/raw/alpine/oci-{name}/docker",
                                   data={"image": image, "size_bytes": 4 << 30}, status=201, timeout=600)
                disk = storage["path"]
                default = rig.call(resource="/v1/storage/autostart/alpine", data={"disk": disk})
                expect(default == oci_startup("first"), f"image defaults differ: {default}")
                boot = dict(disk=disk, firmware="uefi", disk_controller="virtio-blk",
                            nic="virtio-net", no_network=True, cpus=1, memory_mib=512)
                vm = rig.call(data={"name": f"oci-{name}", "boot": boot}, status=202)["id"]
                vms[name] = vm
                marker(vm, name, "first")
                (directory / f"{name}-first.log").write_text(log(vm))
                check_auto_shutdown(rig, vm, 0)
                expect(rig.call(f"/{vm}/autostart") == default, "VM default differs from OCI configuration")
                print(f"OCI {name}: imported ENTRYPOINT/CMD and default autostart passed", flush=True)
                config_path = directory / f"{name}-startup.json"
                config_path.write_text(json.dumps(oci_startup("changed")))
                rig.cli("vm", "autostart", vm, "--config", config_path, stdout=subprocess.DEVNULL)
                expect(rig.call(f"/{vm}/autostart") == oci_startup("changed"), "saved OCI command differs")
                rig.call(f"/{vm}/start", {}, status=202)
                rig.state_is(vm, "running")
                marker(vm, name, "changed")
                check_single_launch(lambda: log(vm), f"REMU_OCI_AUTOSTART {name} changed")
                (directory / f"{name}-changed.log").write_text(log(vm))
                check_recovery(rig, vm)
                print(f"OCI {name}: recovered from exit 7 and SIGKILL, then stopped", flush=True)
                rig.call(f"/{vm}/autostart", oci_startup("once"), method="PUT")
                rig.call(f"/{vm}/start", {}, status=202)
                marker(vm, name, "once")
                check_auto_shutdown(rig, vm, 7, "vm_restart")
                print(f"OCI {name}: exit 7 powered off VM", flush=True)
                disabled = {**oci_startup("once"), "enabled": False}
                rig.call(f"/{vm}/autostart", disabled, method="PUT")
                rig.call(f"/{vm}/start", {}, status=202)
                rig.state_is(vm, "running")
                rig.text(vm, r"REMU_CONTAINER_READY", args.timeout)
                time.sleep(2)
                rig.state_is(vm, "running")
                rig.stop(vm)
                check_system_log(rig, vm, ["vm_restart", "vm_running", "boot_complete",
                                         "vm_stop_requested", "vm_stopped"], [], "user_stop")
                print(f"OCI {name}: disabled autostart left VM running", flush=True)
            except Exception as error:
                failures.append(f"OCI {name}: {error}")
                if name in vms:
                    save_log(rig, vms[name], directory / f"{name}-failure.log")
                print(f"OCI {name}: FAILED {error}", flush=True)
    finally:
        for vm in vms.values():
            try:
                if rig.call(f"/{vm}")["state"] not in ("stopped", "failed"):
                    rig.stop(vm)
            except Exception:
                pass
        rig.stop_server()
    expect(not failures, "one or more OCI image autostart tests failed: " + "; ".join(failures))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, required=True)
    parser.add_argument("--alpine", type=Path)
    parser.add_argument("--rocky", type=Path)
    parser.add_argument("--ubuntu", type=Path)
    parser.add_argument("--oci", action="append", default=[], metavar="DISTRO=IMAGE", help="OCI test image using oci_startup('first') as its ENTRYPOINT/CMD")
    parser.add_argument("--container-base", type=Path, help="existing REmu container-base.raw for OCI validation")
    parser.add_argument("--workdir", type=Path, required=True, help="existing parent for isolated test data and logs")
    parser.add_argument("--timeout", type=int, default=180)
    parser.add_argument("--underlay-ip", help="local IPv4 underlay for DHCP-enabled test VMs")
    args = parser.parse_args()
    if not any((args.alpine, args.rocky, args.ubuntu, args.oci)):
        parser.error("at least one image is required")
    if args.oci and not args.container_base:
        parser.error("--oci requires --container-base")
    args.bin = args.bin.resolve()
    args.workdir.mkdir(parents=True, exist_ok=True)
    if any((args.alpine, args.rocky, args.ubuntu)):
        directory = tempfile.mkdtemp(prefix="native-autostart-", dir=args.workdir.resolve())
        print(f"Test data: {directory}", flush=True)
        test_images(args, directory)
    if args.oci:
        directory = tempfile.mkdtemp(prefix="oci-autostart-", dir=args.workdir.resolve())
        print(f"Test data: {directory}", flush=True)
        test_oci_images(args, directory)
