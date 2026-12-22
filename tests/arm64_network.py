#!/usr/bin/env python3
"""Verify DHCP, virtio-net and TCP forwarding with an ARM64 KVM guest."""
import argparse
import json
import socket
import time
import uuid
from urllib.error import HTTPError
from urllib.request import Request, urlopen


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", default="http://127.0.0.1:8081")
    parser.add_argument("--token-file", required=True)
    parser.add_argument("--kernel", required=True)
    parser.add_argument("--initrd", required=True)
    parser.add_argument("--cpus", type=int, default=1)
    parser.add_argument("--snapshot-disk", help="existing disposable RAW disk for LAN snapshot restore")
    parser.add_argument("--underlay-ip", required=True)
    parser.add_argument("--mtu", type=int, default=1370)
    args = parser.parse_args()
    with open(args.token_file) as handle:
        headers = {"Authorization": "Bearer " + handle.read().strip()}

    def api(path, body=None, expected=200, method=None, raw=False):
        if body is not None and not isinstance(body, bytes):
            body = json.dumps(body).encode()
        req = Request(args.url + path, data=body, headers=headers, method=method)
        if body is not None:
            req.add_header("Content-Type", "application/octet-stream" if raw else "application/json")
        try:
            response = urlopen(req, timeout=15)
        except HTTPError as error:
            response = error
        with response:
            data = response.read()
            assert response.code == expected, (path, response.code, data)
            return data if raw else json.loads(data) if data else None

    resources = api("/v1/node/resources")
    assert not resources["network_only"], resources
    vm_id = "vm-" + uuid.uuid4().hex
    vm = "/v1/vms/" + vm_id
    headers["x-remu-node-instance"] = resources["instance"]
    headers["x-remu-vm-id"] = vm_id
    suffix = uuid.uuid4().hex[:8]
    lan = "arm-" + suffix
    vni = int(suffix[:6], 16) or 1
    cidr = "10.253.232.0/24"
    address = "10.253.232.2"
    network = {"cluster": lan, "name": lan, "vni": vni, "mtu": args.mtu,
               "generation": 1, "local": args.underlay_ip, "peers": [],
               "cidr": cidr, "nat_enabled": True, "gateway_owner": True}

    def wait_console(marker):
        deadline = time.monotonic() + 90
        while time.monotonic() < deadline:
            guest = api(vm)
            data = api(vm + "/console", raw=True)
            assert guest["state"] != "failed", (guest, data[-4096:])
            if marker in data:
                return
            time.sleep(0.25)
        raise AssertionError((marker, api(vm + "/console", raw=True)[-4096:]))

    api("/v1/node/networks/apply", network)
    started = forwarded = False
    snapshot = None
    try:
        boot = {"architecture": "aarch64", "kernel": args.kernel, "initrd": args.initrd,
                "append": "rdinit=/init panic=-1", "cpus": args.cpus, "memory_mib": 256,
                "nic": "virtio-net", "no_network": False}
        if args.snapshot_disk:
            boot.update({"disk": args.snapshot_disk, "disk_controller": "virtio-blk"})
        attachment = {"name": lan, "cidr": cidr, "nat": True}
        lease = dict(attachment, address=address, mtu=args.mtu)
        request = {"name": vm_id, "boot": boot, "lans": [attachment], "cluster_leases": [lease]}
        api("/v1/vms", request, expected=202)
        started = True
        wait_console(b"REMU_ARM64_GUEST_READY aarch64")
        api(vm + "/console", b"network\n", expected=204, raw=True)
        wait_console(b"REMU_ARM64_NET_READY")
        print("PASS ARM64 virtio-net and DHCP", flush=True)
        with socket.socket() as probe:
            probe.bind((args.underlay_ip, 0))
            port = probe.getsockname()[1]
        rule = {"cluster": lan, "name": "http", "lan": lan, "generation": 1,
                "bind_ip": args.underlay_ip, "external_port": port, "protocol": "tcp",
                "targets": [address + ":9876"]}
        assert api("/v1/node/network-forwards/apply", rule)["ready"]
        forwarded = True
        with socket.create_connection((args.underlay_ip, port), timeout=10) as client:
            client.sendall(b"GET / HTTP/1.0\r\nHost: remu\r\n\r\n")
            response = client.makefile("rb").read()
        assert b"REMU_ARM64_NET_OK" in response, response
        print("PASS TCP forwarding to ARM64 guest", flush=True)
        if args.snapshot_disk:
            def wait_state(expected):
                deadline = time.monotonic() + 30
                while time.monotonic() < deadline:
                    guest = api(vm)
                    assert guest["state"] != "failed", guest
                    if guest["state"] == expected:
                        return
                    time.sleep(.25)
                raise AssertionError((expected, api(vm)))

            api(vm + "/pause", {}, expected=202)
            wait_state("paused")
            job = api(vm + "/snapshots", {"type": "full"}, expected=202)
            for _ in range(240):
                time.sleep(.25)
                job = api(vm + "/snapshots/" + job["id"])
                if job["state"] != "saving":
                    break
            assert job["state"] == "complete", job
            snapshot = job["id"]
            api(vm + "/stop", {}, expected=202)
            wait_state("stopped")
            api(vm, method="DELETE", expected=204)
            started = False
            api("/v1/vms", dict(request, snapshot_id=snapshot), expected=202)
            started = True
            wait_state("running")
            deadline = time.monotonic() + 30
            while time.monotonic() < deadline:
                try:
                    with socket.create_connection((args.underlay_ip, port), timeout=2) as client:
                        client.sendall(b"GET / HTTP/1.0\r\nHost: remu\r\n\r\n")
                        response = client.makefile("rb").read()
                    if b"REMU_ARM64_NET_OK" in response:
                        break
                except OSError:
                    pass
                time.sleep(.5)
            else:
                raise AssertionError("restored TCP forwarding failed")
            print("PASS restored LAN and TCP forwarding", flush=True)
    finally:
        if forwarded:
            api("/v1/node/network-forwards/delete", {"cluster": lan, "name": "http",
                "lan": lan, "generation": 2})
        if started:
            if api(vm)["state"] not in ("stopped", "failed"):
                api(vm + "/stop", {}, expected=202)
                deadline = time.monotonic() + 15
                while api(vm)["state"] not in ("stopped", "failed") and time.monotonic() < deadline:
                    time.sleep(0.25)
            api(vm, method="DELETE", expected=204)
        if snapshot:
            api("/v1/node/snapshots/" + snapshot, method="DELETE", expected=204)
        api("/v1/node/networks/remove", {"cluster": lan, "name": lan, "vni": vni,
            "generation": 3}, expected=204)
    print("PASS ARM64 network cleanup", flush=True)


if __name__ == "__main__":
    main()
