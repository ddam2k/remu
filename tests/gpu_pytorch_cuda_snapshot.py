#!/usr/bin/env python3
"""Verify in-place restoration of a live PyTorch CUDA proxy session."""
import ctypes
import os
from pathlib import Path
import tempfile

import torch


def main():
    library = ctypes.CDLL("libcuda.so.1")
    save = library.remu_cuda_snapshot_save
    restore = library.remu_cuda_snapshot_restore
    for function in (save, restore):
        function.argtypes = [ctypes.c_char_p]
        function.restype = ctypes.c_int

    torch.manual_seed(42)
    left_cpu = torch.randn(1024, 1024)
    right_cpu = torch.randn(1024, 1024)
    expected = left_cpu @ right_cpu
    left = left_cpu.cuda()
    right = right_cpu.cuda()
    output = torch.empty_like(left)
    # Warm up the CUDA kernel and cuBLAS workspace before freezing the
    # allocation inventory. Subsequent operations use these same tensors.
    output.fill_(0)
    torch.mm(left, right, out=output)
    torch.cuda.synchronize()
    torch.testing.assert_close(output.cpu(), expected, rtol=0.005, atol=0.02)
    pointers = tuple(tensor.data_ptr() for tensor in (left, right, output))

    with tempfile.TemporaryDirectory(prefix="remu-vram-") as directory:
        path = Path(directory) / "vram.snapshot"
        encoded = os.fsencode(path)
        assert save(encoded) == 0, "save CUDA proxy VRAM snapshot failed"
        size = path.stat().st_size
        assert size > 3 * left.numel() * left.element_size()
        print(f"VRAM_SNAPSHOT_BYTES={size}", flush=True)

        left.fill_(0)
        right.fill_(1)
        output.fill_(-1)
        torch.cuda.synchronize()
        torch.testing.assert_close(left.cpu(), torch.zeros_like(left_cpu))
        torch.testing.assert_close(output.cpu(), torch.full_like(expected, -1))
        print("PASS: live GPU tensors changed after snapshot", flush=True)

        # The file is validated before any device memory is overwritten.
        with path.open("r+b") as file:
            file.seek(-1, os.SEEK_END)
            last_byte = file.read(1)
            file.seek(-1, os.SEEK_END)
            file.write(bytes([last_byte[0] ^ 0xff]))
        assert restore(encoded) != 0, "corrupted snapshot accepted"
        torch.testing.assert_close(output.cpu(), torch.full_like(expected, -1))
        with path.open("r+b") as file:
            file.seek(-1, os.SEEK_END)
            file.write(last_byte)
        print("PASS: corrupted snapshot rejected before VRAM mutation", flush=True)

        result = restore(encoded)
        assert result == 0, f"restore CUDA proxy VRAM snapshot failed: {result}"
        assert pointers == tuple(tensor.data_ptr() for tensor in (left, right, output))
        torch.testing.assert_close(left.cpu(), left_cpu)
        torch.testing.assert_close(right.cpu(), right_cpu)
        torch.testing.assert_close(output.cpu(), expected, rtol=0.005, atol=0.02)
        print("PASS: saved VRAM restored at original tensor addresses", flush=True)

        output.fill_(0)
        torch.mm(left, right, out=output)
        torch.cuda.synchronize()
        torch.testing.assert_close(output.cpu(), expected, rtol=0.005, atol=0.02)
        print("PASS: PyTorch CUDA matrix multiplication resumed after VRAM restore", flush=True)

        # A different allocation inventory cannot safely be rolled back in
        # the live process. Verify that it is rejected without changing VRAM.
        extra = ctypes.c_uint64()
        allocate = library.cuMemAlloc_v2
        allocate.argtypes = [ctypes.POINTER(ctypes.c_uint64), ctypes.c_size_t]
        release = library.cuMemFree_v2
        release.argtypes = [ctypes.c_uint64]
        assert allocate(ctypes.byref(extra), 4096) == 0
        try:
            assert restore(encoded) != 0, "changed allocation inventory accepted"
            torch.testing.assert_close(output.cpu(), expected, rtol=0.005, atol=0.02)
        finally:
            assert release(extra) == 0
        print("PASS: changed allocation inventory rejected", flush=True)


if __name__ == "__main__":
    main()
