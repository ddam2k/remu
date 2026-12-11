#!/usr/bin/env python3
"""Exercise authenticated artifact import, locked RAW rejection, and node transfer."""
import argparse
import fcntl
import hashlib
import json
from pathlib import Path
import subprocess
import tempfile
from urllib.error import HTTPError
from urllib.request import Request, urlopen

from alpine import port, wait


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=lambda path: Path(path).resolve(), required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="remu-artifacts-") as work:
        root = Path(work)
        endpoints = []
        processes = []
        for index in range(2):
            address = f"127.0.0.1:{port()}"
            state = root / f"node-{index}"
            with (root / f"node-{index}.log").open("w") as log:
                process = subprocess.Popen(
                    [args.bin / "remud", "--role", "node", "--listen", address,
                     "--snapshots", state], stdout=log, stderr=log)
            endpoints.append((address, state))
            processes.append(process)

        def call(node, method, path, data=None):
            address, state = endpoints[node]
            payload = (json.dumps(data).encode() if isinstance(data, dict) else data)
            request = Request(f"http://{address}{path}", data=payload, method=method,
                headers={"Authorization": f"Bearer {(state / 'api.token').read_text().strip()}",
                         "Content-Type": "application/json"})
            try:
                with urlopen(request, timeout=15) as response:
                    return response.status, response.read()
            except HTTPError as error:
                return error.code, error.read()

        try:
            for _, state in endpoints:
                wait(lambda: (state / "api.token").is_file(), "node token missing", 10)
            for index in range(2):
                wait(lambda index=index: call(index, "GET", "/v1/vms")[0] == 200,
                     "node API did not start", 10)
            source = root / "source.raw"
            with source.open("wb") as file:
                file.write(b"REMU")
                file.seek((2 << 20) + 511)
                file.write(b"Z")
            digest = hashlib.sha256(source.read_bytes()).hexdigest()
            with source.open("rb") as locked:
                fcntl.flock(locked, fcntl.LOCK_EX | fcntl.LOCK_NB)
                status, _ = call(0, "POST", "/v1/node/artifacts/import", {"path": str(source)})
                assert status == 409, status
            status, result = call(0, "POST", "/v1/node/artifacts/import", {"path": str(source)})
            assert status == 200, (status, result)
            imported = json.loads(result)
            assert imported["sha256"] == digest and imported["size"] == source.stat().st_size
            assert call(1, "GET", f"/v1/node/artifacts/{digest}/status")[0] == 404
            status, result = call(0, "GET", f"/v1/node/artifacts/{digest}/ranges")
            assert status == 200
            ranges = json.loads(result)
            assert ranges == [[0, 1 << 20], [2 << 20, imported["size"]]], ranges
            next_offset = 0
            for start, end in ranges:
                if start > next_offset:
                    status, _ = call(1, "POST", f"/v1/node/artifacts/{digest}/skip",
                        {"offset": next_offset, "size": start})
                    assert status == 200, (status, next_offset, start)
                for offset in range(start, end, 1 << 20):
                    path = f"/v1/node/artifacts/{digest}/chunks/{offset}"
                    status, chunk = call(0, "GET", path)
                    assert status == 200, (status, offset)
                    status, _ = call(1, "POST", path, chunk)
                    assert status == 200, (status, offset)
                next_offset = end
            status, result = call(1, "POST", f"/v1/node/artifacts/{digest}/finalize",
                                  {"size": imported["size"]})
            assert status == 200, (status, result)
            copied = json.loads(result)
            assert Path(copied["path"]).read_bytes() == source.read_bytes()
            assert Path(copied["path"]).stat().st_mode & 0o222 == 0
            assert call(1, "GET", f"/v1/node/artifacts/{digest}/status")[0] == 200
            empty = root / "empty.seed"
            empty.write_bytes(b"")
            status, result = call(0, "POST", "/v1/node/artifacts/import", {"path": str(empty)})
            assert status == 200, (status, result)
            empty_hash = json.loads(result)["sha256"]
            status, result = call(1, "POST", f"/v1/node/artifacts/{empty_hash}/finalize",
                                  {"size": 0})
            assert status == 200 and json.loads(result)["size"] == 0
            print("PASS artifact copy: active RAW lock, sparse chunks, SHA-256 verification")
        except Exception:
            for log in root.glob("*.log"):
                print(f"{log.name}:\n{log.read_text()[-3000:]}")
            raise
        finally:
            for process in processes:
                if process.poll() is None:
                    process.terminate()
                process.wait(timeout=10)


if __name__ == "__main__":
    main()
