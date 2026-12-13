#!/usr/bin/env python3
"""Break down equivalent kernel CephFS and libcephfs file operations on node-b."""
import json
import os
import statistics
import time
import uuid

import cephfs

MOUNT = "/tmp/remu-cephfs-profile/mount/vm-shared"
COUNT = 50
ROUNDS = 5
OUT = "/tmp/remu-cephfs-profile/results.json"

fs = cephfs.LibCephFS(auth_id="remu_virtiofs_b", conffile="/etc/ceph/ceph.conf")
fs.conf_set("keyring", "/etc/ceph/ceph.client.remu_virtiofs_b.keyring")
fs.conf_set("client_fs", "remu-share")
fs.mount(b"/vm-shared")

def timed(bucket, name, call):
    start = time.perf_counter_ns()
    result = call()
    bucket[name] = bucket.get(name, 0) + (time.perf_counter_ns() - start)
    return result

def run(backend, number):
    prefix = f"remu-profile-{backend}-{uuid.uuid4().hex[:10]}"
    names = [f"{prefix}-{i}" for i in range(COUNT)]
    total = {}
    if backend == "kernel":
        path = lambda n: f"{MOUNT}/{n}"
        create = lambda n: os.open(path(n), os.O_CREAT | os.O_TRUNC | os.O_WRONLY, 0o600)
        write = lambda fd: os.write(fd, b"x")
        sync = os.fsync
        close = os.close
        open_read = lambda n: os.open(path(n), os.O_RDONLY)
        read = lambda fd: os.read(fd, 1)
        unlink = lambda n: os.unlink(path(n))
    else:
        path = lambda n: f"/{n}".encode()
        create = lambda n: fs.open(path(n), os.O_CREAT | os.O_TRUNC | os.O_WRONLY, 0o600)
        write = lambda fd: fs.write(fd, b"x", 0)
        sync = lambda fd: fs.fsync(fd, 0)
        close = fs.close
        open_read = lambda n: fs.open(path(n), os.O_RDONLY, 0)
        read = lambda fd: fs.read(fd, 0, 1)
        unlink = lambda n: fs.unlink(path(n))
    try:
        start = time.perf_counter_ns()
        for name in names:
            fd = timed(total, "create_open", lambda: create(name))
            assert timed(total, "write", lambda: write(fd)) == 1
            timed(total, "fsync", lambda: sync(fd))
            timed(total, "write_close", lambda: close(fd))
        total["create_total"] = time.perf_counter_ns() - start
        start = time.perf_counter_ns()
        for name in names:
            fd = timed(total, "read_open", lambda: open_read(name))
            assert timed(total, "read", lambda: read(fd)) == b"x"
            timed(total, "read_close", lambda: close(fd))
            timed(total, "unlink", lambda: unlink(name))
        total["read_delete_total"] = time.perf_counter_ns() - start
    finally:
        for name in names:
            try:
                unlink(name)
            except Exception:
                pass
    row = {"backend": backend, "round": number, "count": COUNT,
           "ms": {k: round(v / 1_000_000, 3) for k, v in total.items()}}
    print(json.dumps(row), flush=True)
    return row

results = []
try:
    for number in range(1, ROUNDS + 1):
        for backend in (("kernel", "libcephfs") if number % 2 else ("libcephfs", "kernel")):
            results.append(run(backend, number))
            with open(OUT, "w") as output:
                json.dump(results, output, indent=2)
finally:
    fs.unmount()

for backend in ("kernel", "libcephfs"):
    rows = [r for r in results if r["backend"] == backend]
    print(backend, {key: statistics.median(r["ms"][key] for r in rows)
                    for key in rows[0]["ms"]}, flush=True)
