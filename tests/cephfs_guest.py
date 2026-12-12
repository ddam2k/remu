#!/usr/bin/env python3
"""Live Alpine guest smoke test for the embedded CephFS VirtIO-fs backend."""
import argparse
import json
from pathlib import Path
import tempfile
from types import SimpleNamespace
import urllib.request

from alpine import Rig


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin", type=Path, required=True)
    parser.add_argument("--iso", type=Path, required=True)
    parser.add_argument("--node", required=True)
    parser.add_argument("--expect")
    parser.add_argument("--cleanup", action="store_true")
    parser.add_argument("--api-url")
    parser.add_argument("--token-file", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="remu-cephfs-guest-") as temp:
        rig = Rig(SimpleNamespace(bin=args.bin.resolve()), temp)
        vm = None
        standalone = not args.api_url
        try:
            if standalone:
                rig.start_server()
            else:
                rig.address = args.api_url
                rig.token = args.token_file
            boot = rig.config(cdrom=str(args.iso.resolve()), order="cdrom", shared_folder="remu-share", firmware="uefi")
            boot.update(memory_mib=1024, cpus=1)
            if standalone:
                vm = rig.make_vm("cephfs-live", boot)
            else:
                request = urllib.request.Request(
                    rig.address + "/v1/vms",
                    data=json.dumps({"name": "cephfs-live", "boot": boot}).encode(),
                    headers={"Authorization": "Bearer " + rig.token.read_text().strip(),
                             "Content-Type": "application/json",
                             "x-remu-target-node": args.node},
                )
                with urllib.request.urlopen(request, timeout=30) as response:
                    vm = json.load(response)["id"]
                rig.state_is(vm, "running")
            rig.text(vm, r"login: ", 90)
            rig.login(vm, live=True)
            rig.cmd(vm, "modprobe virtiofs && mkdir -p /mnt/share && mount -t virtiofs remu-share /mnt/share && echo MOUNTED", "MOUNTED", 60)
            if args.expect:
                rig.cmd(vm, "cat /mnt/share/remu-embedded-test", args.expect, 60)
            rig.cmd(vm, f"printf '{args.node}-write\\n' > /mnt/share/remu-embedded-test && sync && cat /mnt/share/remu-embedded-test", f"{args.node}-write", 60)
            rig.cmd(vm, "printf '+append' >> /mnt/share/remu-embedded-test && sync && tail -c 7 /mnt/share/remu-embedded-test", r"\+append", 60)
            rig.cmd(vm, "ln -s remu-embedded-test /mnt/share/remu-embedded-link && cat /mnt/share/remu-embedded-link && rm /mnt/share/remu-embedded-link", f"{args.node}-write", 60)
            rig.cmd(vm, "mkdir /mnt/share/remu-embedded-dir && echo nested > /mnt/share/remu-embedded-dir/file && cat /mnt/share/remu-embedded-dir/file", "nested", 60)
            rig.cmd(vm, "mv /mnt/share/remu-embedded-dir/file /mnt/share/remu-embedded-dir/renamed && test -f /mnt/share/remu-embedded-dir/renamed && echo RENAMED", "RENAMED", 60)
            rig.cmd(vm, "rm /mnt/share/remu-embedded-dir/renamed && rmdir /mnt/share/remu-embedded-dir && echo REMOVED", "REMOVED", 60)
            if args.cleanup:
                rig.cmd(vm, "rm /mnt/share/remu-embedded-test && echo CLEANED", "CLEANED", 60)
            print(f"PASS {args.node}: VirtIO-fs guest mount, read, write, mkdir, rename, unlink", flush=True)
        except Exception:
            if vm:
                print(rig.console(vm)[-3000:], flush=True)
            raise
        finally:
            if vm:
                rig.stop(vm)
            if standalone:
                rig.stop_server()


if __name__ == "__main__":
    main()
