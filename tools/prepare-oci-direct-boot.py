#!/usr/bin/env python3
"""Publish REmu direct-boot profiles from the shared OCI base's UKI."""

import argparse
import gzip
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile


ESP_TYPE = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b"
LEGACY_EFI_CHECK = b"[ -d /sys/firmware/efi ]\n"


def read_uki(base, work, mcopy):
    table = json.loads(subprocess.check_output(["sfdisk", "--json", base]))["partitiontable"]
    esp, = (partition for partition in table["partitions"] if partition["type"].lower() == ESP_TYPE)
    offset = esp["start"] * table["sectorsize"]
    uki = work / "BOOTX64.EFI"
    subprocess.run([mcopy, "-i", f"{base}@@{offset}", "::/EFI/BOOT/BOOTX64.EFI", uki], check=True)
    sections = {section: work / section for section in (".linux", ".initrd", ".cmdline", ".osrel")}
    command = ["objcopy"]
    for section, path in sections.items():
        command.extend(["--dump-section", f"{section}={path}"])
    subprocess.run([*command, uki, work / "unused.efi"], check=True)
    if b'PRETTY_NAME="REmu Ubuntu OCI"' not in sections[".osrel"].read_bytes().splitlines():
        raise ValueError("The EFI image is not a REmu OCI UKI")
    kernel = sections[".linux"].read_bytes()
    initrd = sections[".initrd"].read_bytes()
    args = sections[".cmdline"].read_bytes().rstrip(b"\0").decode().strip()
    return kernel, initrd, args


def support_legacy_initrd(initrd, args, work):
    # The original OCI base asserted UEFI in /init. Supply an alternate init
    # for the direct profile while keeping the original UKI bytes on disk.
    init = subprocess.check_output(["cpio", "--quiet", "-i", "--to-stdout", "init"],
                                   input=gzip.decompress(initrd))
    if LEGACY_EFI_CHECK not in init:
        return initrd, args
    if init.count(LEGACY_EFI_CHECK) != 1 or args.split().count("rdinit=/init") != 1:
        raise ValueError("Unexpected legacy REmu OCI initramfs")
    replacement = work / "remu-direct-init"
    replacement.write_bytes(init.replace(LEGACY_EFI_CHECK, b"", 1))
    replacement.chmod(0o755)
    os.utime(replacement, (0, 0))
    archive = subprocess.check_output(["cpio", "--quiet", "-o", "-H", "newc", "--owner=0:0", "--reproducible"],
                                      cwd=work, input=b"remu-direct-init\n")
    return initrd + gzip.compress(archive, mtime=0), args.replace("rdinit=/init", "rdinit=/remu-direct-init")


def publish(disk, kernel, initrd, args):
    digest = hashlib.sha256(hashlib.sha256(kernel).digest() + hashlib.sha256(initrd).digest()).hexdigest()
    assets = disk.with_name(f"{disk.name}.direct-boot-{digest}")
    profile = disk.with_name(f"{disk.name}.boot.json")
    with tempfile.TemporaryDirectory(prefix=".oci-direct-", dir=disk.parent) as temp:
        stage = Path(temp) / "assets"
        stage.mkdir()
        for name, data in (("vmlinuz", kernel), ("initrd", initrd)):
            with (stage / name).open("wb") as output:
                output.write(data)
                output.flush()
                os.fsync(output.fileno())
        try:
            stage.rename(assets)
        except OSError:
            if not assets.is_dir() or any((stage / name).read_bytes() != (assets / name).read_bytes()
                                         for name in ("vmlinuz", "initrd")):
                raise
        manifest = {"kernel": f"{assets.name}/vmlinuz", "initrd": f"{assets.name}/initrd", "args": args}
        with (Path(temp) / "boot.json").open("w") as output:
            json.dump(manifest, output)
            output.write("\n")
            output.flush()
            os.fsync(output.fileno())
        (Path(temp) / "boot.json").replace(profile)
    return profile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", type=Path, help="managed RAW base")
    parser.add_argument("disks", type=Path, nargs="+", help="managed RAW overlays of that base")
    parser.add_argument("--mcopy", default="mcopy", help="path to mtools' mcopy")
    options = parser.parse_args()
    base = options.base.resolve(strict=True)
    disks = [disk.resolve(strict=True) for disk in options.disks]
    for disk in disks:
        if disk.parent != base.parent or not (disk / "base.raw").samefile(base):
            parser.error(f"{disk} is not a managed overlay of {base}")
    with tempfile.TemporaryDirectory(prefix="remu-oci-uki-") as temp:
        work = Path(temp)
        kernel, initrd, args = read_uki(base, work, options.mcopy)
        initrd, args = support_legacy_initrd(initrd, args, work)
        for disk in disks:
            print(publish(disk, kernel, initrd, args))


if __name__ == "__main__":
    main()
