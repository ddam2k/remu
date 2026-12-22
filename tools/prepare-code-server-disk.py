#!/usr/bin/env python3
"""Build a sparse ext4 RAW development disk from a verified code-server release."""
import argparse
import hashlib
from pathlib import Path
import re
import subprocess
import tarfile
import tempfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--archive", required=True, type=Path)
    parser.add_argument("--sha256", required=True, help="SHA-256 from the release publisher")
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--size-gib", default=2, type=int)
    args = parser.parse_args()
    if args.size_gib < 1 or not re.fullmatch(r"[a-fA-F0-9]{64}", args.sha256):
        parser.error("invalid size or SHA-256")
    with args.archive.open("rb") as archive:
        if hashlib.file_digest(archive, "sha256").hexdigest() != args.sha256.lower():
            parser.error("archive checksum mismatch")
        archive.seek(0)
        with tempfile.TemporaryDirectory(prefix="remu-development-") as directory:
            temp = Path(directory)
            unpack = temp / "unpack"
            unpack.mkdir()
            with tarfile.open(fileobj=archive, mode="r:gz") as bundle:
                bundle.extractall(unpack, filter="data")
            entries = list(unpack.iterdir())
            if len(entries) != 1 or not (entries[0] / "bin/code-server").is_file():
                parser.error("expected a standalone code-server distribution")
            layout = temp / "disk"
            (layout / "tools").mkdir(parents=True)
            entries[0].rename(layout / "tools/code-server")
            for name in ("workspace", "profile"):
                (layout / name).mkdir(mode=0o700)
            with args.output.open("xb") as image:
                try:
                    image.truncate(args.size_gib * 1024**3)
                    subprocess.run(["mkfs.ext4", "-F", "-L", "remu-development", "-d", str(layout), str(args.output)], check=True)
                    # Let the agent assign the empty directories to the first guest account.
                    for name in ("workspace", "profile"):
                        for field in ("uid", "gid"):
                            subprocess.run(["debugfs", "-w", "-R", f"set_inode_field /{name} {field} 0", str(args.output)], check=True)
                except BaseException:
                    args.output.unlink()
                    raise
    print(args.output)


if __name__ == "__main__":
    main()
