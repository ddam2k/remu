#!/usr/bin/env python3
"""Verify Alpine chrony/KVM PTP restore using only host APIs and disk logs."""

import argparse
from datetime import datetime, timezone
import json
from pathlib import Path
import re
import subprocess
import tempfile
import time

from alpine import Rig, copy, expect


def read_logs(image, root_partition):
    layout = json.loads(subprocess.check_output(["sfdisk", "--json", image]))["partitiontable"]
    expect(1 <= root_partition <= len(layout["partitions"]), "root partition is outside disk layout")
    part = layout["partitions"][root_partition - 1]
    sector = layout["sectorsize"]
    # Replay ext4's journal on a private copy. The published snapshot and any
    # VMs using its disk stay usable while this copy is inspected.
    with tempfile.TemporaryDirectory(prefix="log-disk-", dir=image.parent) as directory:
        scratch = Path(directory) / "disk.raw"
        copy(image, scratch)
        device = subprocess.check_output(
            ["losetup", "--find", "--show", "--offset", str(part["start"] * sector),
             "--sizelimit", str(part["size"] * sector), scratch],
            text=True,
        ).strip()
        try:
            recovery = subprocess.run(
                ["e2fsck", "-p", "-E", "journal_only", device], capture_output=True, text=True,
            )
            expect(recovery.returncode in (0, 1), recovery.stdout + recovery.stderr)
            return tuple(
                subprocess.check_output(
                    ["debugfs", "-R", f"cat /var/log/chrony/{name}", device],
                    text=True, stderr=subprocess.DEVNULL,
                )
                for name in ("refclocks.log", "daemon.log")
            )
        finally:
            subprocess.run(["losetup", "--detach", device], check=True)


def samples(log):
    for line in log.splitlines():
        fields = line.split()
        if len(fields) >= 9 and fields[2] == "KVM" and fields[3].isdigit():
            stamp = datetime.fromisoformat(f"{fields[0]}T{fields[1]}").replace(tzinfo=timezone.utc)
            yield stamp.timestamp(), float(fields[6])


def checkpoint(rig, vm, root_partition):
    rig.call(f"/{vm}/pause", {})
    rig.state_is(vm, "paused")
    paused = time.time()
    snapshot = rig.snapshot(vm)
    rig.snapshot_result(vm, snapshot)
    folder = rig.state / snapshot
    manifest = json.loads((folder / "manifest.json").read_text())
    expect(manifest["boot"]["no_network"], "snapshot guest has a network device")
    return snapshot, paused, read_logs(folder / "disk.raw", root_partition)


def verify(args, directory):
    rig = Rig(args, directory)
    profile = json.loads(args.profile.read_text())
    image = rig.profile_disk("ptp", profile["args"] + " clocksource=kvm-clock")
    try:
        rig.start_server()
        source = rig.make_vm("ptp-source", rig.config(disk=str(image), fast_boot=True, no_network=True))
        time.sleep(18)
        snapshot, paused, (baseline, baseline_daemon) = checkpoint(rig, source, args.root_partition)
        rig.stop(source)
        before = list(samples(baseline))
        expect(len(before) >= 4 and "Selected source KVM" in baseline_daemon,
               f"chronyd did not select KVM PTP before saving:\n{baseline_daemon}")
        expect(any(abs(offset) < 0.1 for _, offset in before[-4:]),
               f"guest was not in sync before saving: {before[-4:]}")

        for index, gap in enumerate(args.restore_after, start=1):
            time.sleep(max(0, paused + gap - time.time()))
            requested = time.time()
            guest = rig.make_vm(f"ptp-restored-{index}", snapshot=snapshot)
            time.sleep(20)
            _, _, (refclock, daemon) = checkpoint(rig, guest, args.root_partition)
            rig.stop(guest)
            expect(refclock.startswith(baseline) and daemon.startswith(baseline_daemon),
                   "restored log does not include the snapshot records")
            new_daemon = daemon[len(baseline_daemon):]
            expect("starting" not in new_daemon, "chronyd restarted instead of resuming")
            observed = list(samples(refclock[len(baseline):]))
            downtime = requested - paused
            expect(len(observed) >= 8, f"too few PHC samples after restore:\n{new_daemon}")
            initial = observed[0][1]
            expect(abs(initial - downtime) < 2, f"initial offset {initial:.3f} s vs downtime {downtime:.3f} s")
            steps = re.findall(r"System clock was stepped by ([0-9.]+) seconds", new_daemon)
            expect(any(abs(float(step) - downtime) < 2 for step in steps),
                   f"chronyd did not step the guest clock:\n{new_daemon}")
            final_error = max(abs(offset) for _, offset in observed[-4:])
            expect(final_error < 0.1, f"guest did not converge: {final_error:.6f} s")
            synced = next(stamp for stamp, offset in observed if abs(offset) < 0.1)
            expect(0 <= synced - requested <= 21, "synchronized guest UTC is outside the restore interval")
            print(f"PASS offline PTP after {downtime:.2f} s saved, initial offset {initial:.3f} s, "
                  f"first sample within 100 ms after {synced - requested:.2f} s, "
                  f"final four samples within {final_error * 1000:.2f} ms", flush=True)
    finally:
        rig.stop_server()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("bin", "disk", "profile"):
        parser.add_argument(f"--{name}", required=True, type=lambda value: Path(value).resolve())
    parser.add_argument("--root-partition", type=int, default=2, help="one-based ext4 partition number")
    parser.add_argument("--restore-after", type=int, nargs="+", default=[12], metavar="SECONDS",
                        help="target snapshot age at each restore")
    args = parser.parse_args()
    if min(args.restore_after) < 8:
        parser.error("--restore-after values must be at least 8 seconds")
    with tempfile.TemporaryDirectory(prefix="remu-ptp-test-", dir="/var/tmp") as work:
        verify(args, work)


if __name__ == "__main__":
    main()
