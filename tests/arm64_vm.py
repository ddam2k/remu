#!/usr/bin/env python3
"""Smoke test for the ARM64 direct-boot VM node using a serial test initramfs."""
import argparse
import json
import time
import uuid
from urllib.error import HTTPError
from urllib.request import Request, urlopen


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", default="http://127.0.0.1:8081")
    parser.add_argument("--token-file", required=True)
    parser.add_argument("--kernel")
    parser.add_argument("--initrd")
    parser.add_argument("--uefi", action="store_true", help="boot an existing ARM64 EFI system disk")
    parser.add_argument("--guest-agent", action="store_true")
    parser.add_argument("--cpus", type=int, default=1)
    parser.add_argument("--disk", help="new RAW disk path on the node (1 GiB sparse)")
    args = parser.parse_args()
    if args.uefi:
        assert args.disk and not args.kernel and not args.initrd
    else:
        assert args.kernel and args.initrd
    with open(args.token_file) as handle:
        token = handle.read().strip()
    headers = {"Authorization": "Bearer " + token}

    def api(path, body=None, expected=200, method=None, raw=False):
        if body is not None and not isinstance(body, bytes):
            body = json.dumps(body).encode()
        request = Request(args.url + path, data=body, headers=headers, method=method)
        if body is not None:
            request.add_header("Content-Type", "application/octet-stream" if raw else "application/json")
        try:
            response = urlopen(request, timeout=15)
        except HTTPError as error:
            response = error
        with response:
            content = response.read()
            assert response.code == expected, (path, response.code, content)
            return content if raw else json.loads(content) if content else None

    def wait_for(check, description):
        deadline = time.monotonic() + 90
        while time.monotonic() < deadline:
            guest = api(vm)
            if guest["state"] == "failed":
                raise AssertionError((description, guest, console()[-8192:]))
            if check(guest):
                print("PASS " + description, flush=True)
                return
            time.sleep(0.25)
        raise AssertionError(("timed out: " + description, api(vm), console()[-8192:]))

    resources = api("/v1/node/resources")
    assert not resources["network_only"] and not resources["vm_disabled"], resources
    assert resources["container_vms"], resources
    assert resources["total"]["cpus"] > 0
    headers["x-remu-node-instance"] = resources["instance"]
    headers["x-remu-vm-id"] = "vm-" + uuid.uuid4().hex
    vm = "/v1/vms/" + headers["x-remu-vm-id"]
    boot = {"architecture": "aarch64", "cpus": args.cpus, "memory_mib": 512 if args.uefi else 256,
            "no_network": True, "guest_agent": args.guest_agent}
    if args.uefi:
        boot["firmware"] = "uefi"
    else:
        boot.update({"kernel": args.kernel, "initrd": args.initrd, "append": "rdinit=/init panic=-1"})
    if args.disk:
        boot.update({"disk": args.disk, "disk_controller": "virtio-blk"})
        if not args.uefi:
            boot["create_disk_gib"] = 1
    api("/v1/node/inspect", boot)
    wrong_architecture = dict(boot, architecture="x86_64")
    api("/v1/node/inspect", wrong_architecture, expected=409)
    api("/v1/node/inspect", dict(boot, graphics=True), expected=400)
    api("/v1/node/inspect", dict(boot, cpus=9), expected=400)
    print("PASS architecture and unsupported-feature validation", flush=True)

    def console():
        return api(vm + "/console", raw=True)

    api("/v1/vms", {"name": headers["x-remu-vm-id"], "boot": boot}, expected=202)
    try:
        marker = b"REMU_ARM64_GUEST_READY aarch64"
        wait_for(lambda guest: marker in console(), "ARM64 Linux boot and serial output")
        def agent_hello():
            try:
                result = api(vm + "/agent")
                assert result["protocol"] == 1 and result["architecture"] == "aarch64", result
                return result["boot_id"]
            except AssertionError:
                return None

        if args.guest_agent:
            wait_for(lambda guest: agent_hello(), "ARM64 guest-agent vsock hello")
            boot_id = agent_hello()
            assert boot_id
        if args.uefi:
            wait_for(lambda guest: b"REMU_ARM64_UEFI_BOOTED" in console(), "UEFI Linux boot")
            api(vm + "/console", b"uefivar\n", expected=204, raw=True)
            wait_for(lambda guest: b"REMU_ARM64_UEFI_VAR_WRITTEN" in console(), "UEFI variable write")
        online = f"REMU_ARM64_CPU_ONLINE {args.cpus}".encode()
        wait_for(lambda guest: online in console() and guest["cpus"] == args.cpus, "all requested vCPUs online")
        api(vm + "/console", b"cpucheck\n", expected=204, raw=True)
        def all_cpus_worked():
            data = console()
            return all(f"REMU_ARM64_CPU_WORK {cpu}".encode() in data for cpu in range(args.cpus))
        wait_for(lambda guest: all_cpus_worked(), "task affinity on every vCPU")
        if args.disk and not args.uefi:
            wait_for(lambda guest: b"REMU_ARM64_DISK_READY" in console() and
                     guest["disk_bytes"] == 1 << 30, "RAW virtio disk attachment")
            api(vm + "/console", b"disk\n", expected=204, raw=True)
            wait_for(lambda guest: b"REMU_ARM64_DISK_RW" in console(), "RAW disk read and write")
        api(vm + "/pause", {}, expected=202)
        wait_for(lambda guest: guest["state"] == "paused", "pause")
        if args.guest_agent:
            api(vm + "/agent", expected=409)
        api(vm + "/resume", {}, expected=202)
        wait_for(lambda guest: guest["state"] == "running", "resume")
        api(vm + "/console", b"ping\n", expected=204, raw=True)
        wait_for(lambda guest: b"REMU_ARM64_PONG" in console(), "serial input")
        if args.uefi or args.guest_agent or not args.disk:
            api(vm + "/snapshots", {}, expected=409)
        api(vm + "/reboot", {}, expected=202)
        wait_for(lambda guest: console().count(marker) >= 2, "reboot")
        if args.guest_agent:
            def agent_restarted():
                new_id = agent_hello()
                return new_id and new_id != boot_id
            wait_for(lambda guest: agent_restarted(), "guest agent reconnects after reboot")
        api(vm + "/console", b"cpucheck\n", expected=204, raw=True)
        def all_cpus_worked_after_reboot():
            data = console()
            return all(data.count(f"REMU_ARM64_CPU_WORK {cpu}".encode()) >= 2 for cpu in range(args.cpus))
        wait_for(lambda guest: all_cpus_worked_after_reboot(), "all vCPUs execute tasks after reboot")
        if args.uefi:
            wait_for(lambda guest: b"REMU_ARM64_UEFI_VAR_PERSISTED" in console(), "UEFI variable persistence across reboot")
        if args.disk and not args.uefi:
            wait_for(lambda guest: b"REMU_ARM64_DISK_PERSISTED" in console(), "RAW disk persistence across reboot")
        api(vm + "/console", b"poweroff\n", expected=204, raw=True)
        wait_for(lambda guest: guest["state"] == "stopped", "guest poweroff")
    finally:
        if api(vm)["state"] not in ("stopped", "failed"):
            api(vm + "/stop", {}, expected=202)
            wait_for(lambda guest: guest["state"] == "stopped", "stop")
        api(vm, expected=204, method="DELETE")
    print("PASS VM record cleanup", flush=True)


if __name__ == "__main__":
    main()
