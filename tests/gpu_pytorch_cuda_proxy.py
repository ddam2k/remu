#!/usr/bin/env python3
"""Exercise a PyTorch custom operator using the guest CUDA Driver API proxy."""
import argparse
import ctypes as C
import os
import struct
import time

import torch

PTX = b"""
.version 6.4
.target sm_52
.address_size 64
.visible .entry matrix_mul(
    .param .u64 lhs, .param .u64 rhs, .param .u64 output,
    .param .u32 rows, .param .u32 cols, .param .u32 inner)
{
    .reg .pred %pred;
    .reg .u32 %row, %col, %m, %n, %k, %i, %aidx, %bidx, %idx, %t;
    .reg .u64 %a, %b, %out, %ap, %bp, %op, %off;
    .reg .f32 %x, %y, %sum;
    ld.param.u64 %a, [lhs]; ld.param.u64 %b, [rhs]; ld.param.u64 %out, [output];
    ld.param.u32 %m, [rows]; ld.param.u32 %n, [cols]; ld.param.u32 %k, [inner];
    mov.u32 %t, %ctaid.y; mul.lo.u32 %row, %t, 16; mov.u32 %t, %tid.y; add.u32 %row, %row, %t;
    mov.u32 %t, %ctaid.x; mul.lo.u32 %col, %t, 16; mov.u32 %t, %tid.x; add.u32 %col, %col, %t;
    setp.ge.u32 %pred, %row, %m; @%pred bra EXIT;
    setp.ge.u32 %pred, %col, %n; @%pred bra EXIT;
    mov.f32 %sum, 0f00000000; mov.u32 %i, 0;
LOOP:
    setp.ge.u32 %pred, %i, %k; @%pred bra STORE;
    mad.lo.u32 %aidx, %row, %k, %i; mul.wide.u32 %off, %aidx, 4; add.u64 %ap, %a, %off;
    mad.lo.u32 %bidx, %i, %n, %col; mul.wide.u32 %off, %bidx, 4; add.u64 %bp, %b, %off;
    ld.global.f32 %x, [%ap]; ld.global.f32 %y, [%bp]; fma.rn.f32 %sum, %x, %y, %sum;
    add.u32 %i, %i, 1; bra LOOP;
STORE:
    mad.lo.u32 %idx, %row, %n, %col; mul.wide.u32 %off, %idx, 4; add.u64 %op, %out, %off;
    st.global.f32 [%op], %sum;
EXIT:
    ret;
}
"""


class Driver:
    def __init__(self, library):
        self.lib = C.CDLL(library)
        self.bind("cuInit", C.c_uint)
        self.bind("cuDriverGetVersion", C.POINTER(C.c_int))
        self.bind("cuDeviceGetName", C.c_char_p, C.c_int, C.c_int)
        self.bind("cuDevicePrimaryCtxRetain", C.POINTER(C.c_void_p), C.c_int)
        self.bind("cuDevicePrimaryCtxRelease_v2", C.c_int)
        self.bind("cuCtxSetCurrent", C.c_void_p)
        self.bind("cuCtxSynchronize")
        self.bind("cuMemAlloc_v2", C.POINTER(C.c_uint64), C.c_size_t)
        self.bind("cuMemFree_v2", C.c_uint64)
        self.bind("cuMemcpyHtoD_v2", C.c_uint64, C.c_void_p, C.c_size_t)
        self.bind("cuMemcpyDtoH_v2", C.c_void_p, C.c_uint64, C.c_size_t)
        self.bind("cuModuleLoadData", C.POINTER(C.c_void_p), C.c_char_p)
        self.bind("cuModuleGetFunction", C.POINTER(C.c_void_p), C.c_void_p, C.c_char_p)
        self.bind("cuModuleUnload", C.c_void_p)
        self.bind("cuLaunchKernel", C.c_void_p, *([C.c_uint] * 7), C.c_void_p,
                  C.POINTER(C.c_void_p), C.POINTER(C.c_void_p))
        self.call("cuInit", 0)
        version = C.c_int()
        self.call("cuDriverGetVersion", C.byref(version))
        self.packed_args = version.value < 12040
        name = C.create_string_buffer(256)
        self.call("cuDeviceGetName", name, len(name), 0)
        print(f"GPU: {name.value.decode()}", flush=True)
        self.context = C.c_void_p()
        self.module = C.c_void_p()
        self.function = C.c_void_p()
        self.call("cuDevicePrimaryCtxRetain", C.byref(self.context), 0)
        try:
            self.call("cuCtxSetCurrent", self.context)
            self.call("cuModuleLoadData", C.byref(self.module), PTX)
            self.call("cuModuleGetFunction", C.byref(self.function), self.module, b"matrix_mul")
        except BaseException:
            self.close()
            raise

    def bind(self, name, *args):
        function = getattr(self.lib, name)
        function.argtypes = list(args)
        function.restype = C.c_int

    def call(self, name, *args):
        result = getattr(self.lib, name)(*args)
        if result:
            raise RuntimeError(f"{name} returned CUDA error {result}")

    def malloc(self, size):
        pointer = C.c_uint64()
        self.call("cuMemAlloc_v2", C.byref(pointer), size)
        return pointer

    def matmul(self, left: torch.Tensor, right: torch.Tensor) -> torch.Tensor:
        if (left.device.type != "cpu" or right.device.type != "cpu" or
                left.dtype != torch.float32 or right.dtype != torch.float32 or
                left.ndim != 2 or right.ndim != 2 or left.shape[1] != right.shape[0]):
            raise ValueError("expected compatible CPU float32 matrices")
        left, right = left.contiguous(), right.contiguous()
        rows, inner = left.shape
        cols = right.shape[1]
        if not (rows and cols and inner):
            return torch.zeros((rows, cols), dtype=left.dtype)
        output = torch.empty((rows, cols), dtype=left.dtype)
        pointers = []
        try:
            self.call("cuCtxSetCurrent", self.context)
            for tensor in (left, right, output):
                pointers.append(self.malloc(tensor.numel() * tensor.element_size()))
            a, b, out = pointers
            for pointer, tensor in zip((a, b), (left, right)):
                self.call("cuMemcpyHtoD_v2", pointer, tensor.data_ptr(), tensor.numel() * tensor.element_size())
            args = extra = None
            if self.packed_args:
                parameters = struct.pack("<QQQIII", a.value, b.value, out.value, rows, cols, inner)
                packed = C.create_string_buffer(parameters)
                length = C.c_size_t(len(parameters))
                extra = (C.c_void_p * 5)(1, C.addressof(packed), 2, C.addressof(length), None)
            else:
                dimensions = [C.c_uint32(rows), C.c_uint32(cols), C.c_uint32(inner)]
                args = (C.c_void_p * 6)(*[C.addressof(arg) for arg in [a, b, out, *dimensions]])
            start = time.monotonic()
            self.call("cuLaunchKernel", self.function, (cols + 15) // 16, (rows + 15) // 16, 1,
                      16, 16, 1, 0, None, args, extra)
            self.call("cuCtxSynchronize")
            print(f"CUDA matmul kernel {rows}x{inner}x{cols}: {(time.monotonic() - start)*1000:.3f} ms", flush=True)
            self.call("cuMemcpyDtoH_v2", output.data_ptr(), out, output.numel() * output.element_size())
            return output
        finally:
            for pointer in reversed(pointers):
                self.call("cuMemFree_v2", pointer)

    def close(self):
        if self.module.value:
            self.call("cuModuleUnload", self.module)
            self.module = C.c_void_p()
        if self.context.value:
            self.call("cuDevicePrimaryCtxRelease_v2", 0)
            self.context = C.c_void_p()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--library", default=os.environ.get("REMU_CUDA_LIBRARY", "libcuda.so.1"))
    parser.add_argument("--sizes", type=int, nargs="+", default=[256, 1024])
    args = parser.parse_args()
    torch.set_num_threads(2)
    torch.manual_seed(42)
    print(f"PyTorch {torch.__version__}, CUDA build {torch.version.cuda}", flush=True)
    driver = Driver(args.library)
    # Explicit PyTorch operator: CPU tensors are the inputs/outputs, and the
    # registered implementation computes the result on CUDA through REMu.
    lib = torch.library.Library("remu_cuda", "DEF")
    lib.define("mm(Tensor left, Tensor right) -> Tensor")
    lib.impl("mm", driver.matmul, "CPU")
    try:
        for n in args.sizes:
            left, right = torch.randn(n, n), torch.randn(n, n)
            actual = torch.ops.remu_cuda.mm(left, right)
            expected = torch.mm(left, right)
            torch.testing.assert_close(actual, expected, rtol=0.005, atol=0.02)
            print(f"PASS: PyTorch remu_cuda::mm CUDA computation {n}x{n}", flush=True)
    finally:
        driver.close()


if __name__ == "__main__":
    main()
