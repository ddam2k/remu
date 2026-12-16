#!/usr/bin/env python3
"""Install Ubuntu's OCI rootfs into a REmu overlay and boot the UKI from disk."""

import argparse
import hashlib
import json
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time
from urllib.error import HTTPError
from urllib.request import Request, urlopen


def request(args, path, method="GET", data=None, headers=None, destination=None):
    request_headers = {"Authorization": "Bearer " + args.token, **(headers or {})}
    if isinstance(data, dict):
        data = json.dumps(data).encode()
        request_headers["Content-Type"] = "application/json"
    try:
        with urlopen(Request(args.api_url + path, data, request_headers, method=method),
                     timeout=120) as response:
            if destination is not None:
                shutil.copyfileobj(response, destination)
                return None
            if response.headers.get_content_type() == "application/json":
                return json.load(response)
            return response.read().decode(errors="replace")
    except HTTPError as error:
        detail = error.read().decode(errors="replace")
        raise RuntimeError(f"{method} {path}: HTTP {error.code}: {detail}") from error


def wait_vm(args, vm_id, desired, marker=None):
    path = f"/v1/vms/{vm_id}"
    log = ""
    deadline = time.monotonic() + 150
    while time.monotonic() < deadline:
        vm = request(args, path)
        if (marker and vm["state"] == desired) or vm["state"] == "failed":
            try:
                log = request(args, path + "/console?offset=0")
            except RuntimeError as error:
                # The controller can report a VM before its node has opened the console.
                if not isinstance(error.__cause__, HTTPError) or error.__cause__.code != 404:
                    raise
        if vm["state"] == desired and (not marker or marker in log):
            return vm
        if vm["state"] == "failed" or any(failure in log for failure in (
                "REMU_OCI_INSTALL_FAILED", "REMU_OCI_BOOT_FAILED")):
            break
        time.sleep(1)
    raise RuntimeError(f"{vm_id} did not reach {desired} ({marker or 'no serial marker'})"
                       f"\n{log[-5000:]}")


def manifest(raw, output):
    subprocess.run(["e2fsck", "-fn", raw], check=True)
    paths = ["/"]
    directories = {2: "/"}
    while directories:
        commands = "".join(f"ls -p <{inode}>\n" for inode in directories)
        batch = subprocess.run(["debugfs", "-f", "/dev/stdin", raw], input=commands,
                               stdout=subprocess.PIPE, text=True, check=True)
        roots = set()
        children = {}
        for line in batch.stdout.splitlines():
            if line.startswith("debugfs: ls -p <"):
                current = int(line.removeprefix("debugfs: ls -p <").removesuffix(">"))
            elif line.startswith("/"):
                _, inode, mode, _, _, name, *_ = line.split("/")
                if name == ".":
                    roots.add(current)
                if not name or name in {".", ".."} or inode == "0":
                    continue
                path = directories[current] + name
                if stat.S_ISDIR(int(mode, 8)):
                    path += "/"
                    children[int(inode)] = path
                paths.append(path)
        if roots != directories.keys():
            raise RuntimeError(f"Could not read every ext4 directory in {raw}")
        directories = children
    output.write_text("\n".join(sorted(paths)) + "\n")


def partitions(raw):
    table = json.loads(subprocess.check_output(["sfdisk", "--json", raw]))["partitiontable"]
    return [(part["start"] * table["sectorsize"], part["size"] * table["sectorsize"],
             part["type"], part["uuid"]) for part in table["partitions"]]


def extract_partition(raw, output, partition):
    offset, size, _, _ = partition
    subprocess.run(["dd", f"if={raw}", f"of={output}", "bs=4M", "iflag=skip_bytes,count_bytes",
                    f"skip={offset}", f"count={size}", "conv=sparse", "status=none"], check=True)


def file_hash(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def save_manifests(args, volume_url, overlay_name):
    with tempfile.TemporaryDirectory(prefix="remu-oci-") as temp:
        work = Path(temp)
        base = args.directory / "base.raw"
        layout = partitions(base)
        if len(layout) != 2:
            raise RuntimeError(f"Expected an ESP and an ext4 partition in {base}")
        esp, root = layout
        extract_partition(base, work / "base.esp", esp)
        extract_partition(base, work / "base.ext4", root)
        manifest(work / "base.ext4", work / "base-root.txt")
        if (work / "base-root.txt").read_text() != "/\n/lost+found/\n":
            raise RuntimeError("The base ext4 partition contains Ubuntu payload files")
        (args.directory / "base-files.txt").write_text(
            "ESP (FAT32)\n/\n" + (args.directory / "esp-files.txt").read_text()
            + "\nInitramfs embedded in /EFI/BOOT/BOOTX64.EFI\n"
            + (args.directory / "initramfs-files.txt").read_text()
            + "\nUbuntu partition (ext4)\n" + (work / "base-root.txt").read_text())
        qcow2 = work / "ubuntu.qcow2"
        with qcow2.open("wb") as destination:
            request(args, f"{volume_url}/{overlay_name}/qcow2", destination=destination)
        raw = work / "ubuntu.raw"
        subprocess.run(["qemu-img", "convert", "-f", "qcow2", "-O", "raw", qcow2, raw],
                       check=True)
        if partitions(raw) != layout:
            raise RuntimeError("The installer changed the base partition table")
        extract_partition(raw, work / "ubuntu.esp", esp)
        if file_hash(work / "ubuntu.esp") != file_hash(work / "base.esp"):
            raise RuntimeError("The installer changed the base ESP")
        extract_partition(raw, work / "ubuntu.ext4", root)
        manifest(work / "ubuntu.ext4", args.directory / "ubuntu-files.txt")
        files = set((args.directory / "ubuntu-files.txt").read_text().splitlines())
        expected = set((args.directory / "oci-files.txt").read_text().splitlines()) | {"/lost+found/"}
        if files != expected:
            raise RuntimeError(f"Ubuntu overlay differs from the OCI layer. "
                               f"Missing: {sorted(expected - files)[:20]}. "
                               f"Extra: {sorted(files - expected)[:20]}.")
        print(f"Verified unchanged ESP and {len(files)} paths in the Ubuntu partition", flush=True)


def deploy(args):
    if args.direct_boot and any(shutil.which(program) is None for program in (args.mcopy, "objcopy", "cpio")):
        raise RuntimeError("Direct boot requires mcopy, objcopy and cpio on the selected node")
    volume_url = f"/v1/storage/raw/{args.node}"
    placement = {"X-Remu-Target-Node": args.node}
    base_name = f"{args.name}-base"
    overlay_name = f"{args.name}-root"
    installer_name = f"{args.name}-install"
    if any(vm["name"] in {args.name, installer_name} for vm in request(args, "/v1/vms")):
        raise RuntimeError("A VM already uses the requested name or its installer name")
    if any(disk["name"] in {base_name, overlay_name} for disk in request(args, volume_url)):
        raise RuntimeError("A managed RAW already uses the requested base or overlay name")

    kernel = args.directory / "installer" / "bzImage"
    installer = args.directory / "installer" / "initramfs.cpio.gz"
    if not kernel.is_file() or not installer.is_file():
        raise RuntimeError("Run prepare-ubuntu-oci.sh on the selected node first")
    qcow2 = args.directory / "base.qcow2"
    with qcow2.open("rb") as image:
        base = request(args, f"{volume_url}/{base_name}/qcow2", "POST", image, {
            "Content-Type": "application/octet-stream",
            "Content-Length": str(qcow2.stat().st_size),
        })
    print(f"Registered {base['path']}", flush=True)
    disk = str(Path(base["path"]).with_name(f"{overlay_name}.raw"))
    boot = {
        "disk": disk, "disk_controller": "virtio-blk", "nic": "virtio-net",
        "cpus": 1, "memory_mib": 768,
    }
    initial = request(args, "/v1/vms", "POST", {
        "name": installer_name,
        "boot": {**boot, "overlay_base": base_name, "kernel": str(kernel), "initrd": str(installer),
                 "append": "rdinit=/init", "no_network": True},
    }, placement)
    vm_id = initial["id"]
    print(f"Installing through {vm_id} on {args.node}", flush=True)
    try:
        wait_vm(args, vm_id, "running", "REMU_OCI_INSTALL_COMPLETE")
    finally:
        request(args, f"/v1/vms/{vm_id}/stop", "POST", {})
        wait_vm(args, vm_id, "stopped")
        request(args, f"/v1/vms/{vm_id}", "DELETE")

    overlay = request(args, f"{volume_url}/{overlay_name}")
    if overlay["overlay_base"] != base_name or not overlay["allocated_bytes"]:
        raise RuntimeError(f"Unpopulated or unexpected managed overlay: {overlay}")
    save_manifests(args, volume_url, overlay_name)
    if args.direct_boot:
        prepare = Path(__file__).with_name("prepare-oci-direct-boot.py")
        subprocess.run([sys.executable, prepare, "--mcopy", args.mcopy, base["path"], overlay["path"]], check=True)
    final = request(args, "/v1/vms", "POST", {
        "name": args.name,
        "boot": {**boot, "firmware": "uefi", "fast_boot": args.direct_boot,
                 "memory_stats": True, "free_page_reporting": True},
    }, placement)
    vm_id = final["id"]
    print(f"Booting {vm_id} from {overlay['path']}", flush=True)
    vm = wait_vm(args, vm_id, "running", "REMU_OCI_UKI_READY")
    if args.direct_boot and not vm["can_snapshot"]:
        raise RuntimeError(f"{vm_id} did not finish in direct boot mode")
    print(json.dumps(vm, indent=2))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, help="build directory on the selected node")
    parser.add_argument("--node", required=True)
    parser.add_argument("--name", default="ubuntu-oci-24-04-uki")
    parser.add_argument("--api-url", required=True)
    parser.add_argument("--token-file", required=True, type=Path)
    parser.add_argument("--direct-boot", action="store_true", help="use the UKI as the source for direct boot")
    parser.add_argument("--mcopy", default="mcopy", help="path to mtools' mcopy for direct boot")
    args = parser.parse_args()
    if not re.fullmatch(r"[A-Za-z0-9_-]{1,43}", args.name):
        parser.error("--name must be 1–43 letters, digits, underscores, or hyphens")
    if not re.fullmatch(r"[A-Za-z0-9_-]+", args.node):
        parser.error("--node must use letters, digits, underscores, or hyphens")
    args.directory = args.directory.resolve()
    args.api_url = args.api_url.rstrip("/")
    args.token = args.token_file.read_text().strip()
    deploy(args)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, RuntimeError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))
