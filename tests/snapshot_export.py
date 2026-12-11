#!/usr/bin/env python3
"""Export an existing snapshot as a cold-boot disk template.

Provide a snapshot directory that contains manifest.json and disk.raw.
The test uses a temporary store and leaves the source snapshot untouched.
"""
import argparse
import json
from pathlib import Path
import subprocess
import tempfile
from urllib.request import Request, urlopen

from alpine import port, wait


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=lambda path: Path(path).resolve(), required=True)
    parser.add_argument("--snapshot", type=lambda path: Path(path).resolve(), required=True)
    args = parser.parse_args()
    assert (args.snapshot / "manifest.json").is_file()
    assert (args.snapshot / "disk.raw").is_file()
    with tempfile.TemporaryDirectory(prefix="remu-snapshot-export-") as work:
        root = Path(work)
        (root / args.snapshot.name).symlink_to(args.snapshot, target_is_directory=True)
        address = f"127.0.0.1:{port()}"
        with (root / "daemon.log").open("w") as log:
            daemon = subprocess.Popen(
                [args.bin / "remud", "--role", "node", "--listen", address,
                 "--snapshots", root], stdout=log, stderr=log)
        try:
            token_file = root / "api.token"
            wait(token_file.is_file, "node token missing", 10)
            request = Request(f"http://{address}/v1/node/artifacts/snapshot-template",
                method="POST", data=json.dumps({"snapshot_id": args.snapshot.name}).encode(),
                headers={"Authorization": f"Bearer {token_file.read_text().strip()}",
                         "Content-Type": "application/json"})
            with urlopen(request, timeout=300) as response:
                template = json.load(response)
            artifact = template["disk"]
            assert artifact["size"] == (args.snapshot / "disk.raw").stat().st_size
            assert template["boot"]["disk"] == artifact["path"]
            assert Path(artifact["path"]).stat().st_mode & 0o222 == 0
            print(f"PASS cold-boot snapshot template: {artifact['size']} bytes")
        except Exception:
            print((root / "daemon.log").read_text()[-3000:])
            raise
        finally:
            daemon.terminate()
            try:
                daemon.wait(timeout=10)
            except subprocess.TimeoutExpired:
                daemon.kill()
                daemon.wait(timeout=10)


if __name__ == "__main__":
    main()
