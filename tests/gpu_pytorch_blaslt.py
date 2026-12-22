#!/usr/bin/env python3
"""Run the public cuBLASLt ABI through the guest proxy on PyTorch CUDA memory."""
import ctypes as C

import torch


class Algorithm(C.Structure):
    _fields_ = [("data", C.c_uint64 * 8)]


class Heuristic(C.Structure):
    _fields_ = [("algo", Algorithm), ("workspace", C.c_size_t), ("state", C.c_int),
                ("waves", C.c_float), ("reserved", C.c_int * 4)]


class BlasLt:
    def __init__(self, legacy):
        self.lib = C.CDLL(None)
        ptr, integer, size = C.c_void_p, C.c_int, C.c_size_t
        self.compute = 0 if legacy else 68  # CUDA_R_32F / CUBLAS_COMPUTE_32F
        for name, args in (
            ("cublasLtCreate", [C.POINTER(ptr)]), ("cublasLtDestroy", [ptr]),
            ("cublasLtMatmulDescCreate", [C.POINTER(ptr), integer] + ([] if legacy else [integer])),
            ("cublasLtMatmulDescDestroy", [ptr]), ("cublasLtMatmulDescSetAttribute", [ptr, integer, ptr, size]),
            ("cublasLtMatrixLayoutCreate", [C.POINTER(ptr), integer, C.c_uint64, C.c_uint64, C.c_int64]),
            ("cublasLtMatrixLayoutDestroy", [ptr]),
            ("cublasLtMatmulPreferenceCreate", [C.POINTER(ptr)]), ("cublasLtMatmulPreferenceDestroy", [ptr]),
            ("cublasLtMatmulPreferenceSetAttribute", [ptr, integer, ptr, size]),
            ("cublasLtMatmulAlgoGetHeuristic", [ptr] * 7 + [integer, C.POINTER(Heuristic), C.POINTER(integer)]),
            ("cublasLtMatmulAlgoGetIds", [ptr] + [integer] * 7 + [C.POINTER(integer), C.POINTER(integer)]),
            ("cublasLtMatmulAlgoInit", [ptr] + [integer] * 7 + [C.POINTER(Algorithm)]),
            ("cublasLtMatmulAlgoCheck", [ptr] * 6 + [C.POINTER(Algorithm), C.POINTER(Heuristic)]),
            ("cublasLtMatmulAlgoConfigGetAttribute", [C.POINTER(Algorithm), integer, ptr, size, C.POINTER(size)]),
            ("cublasLtMatmulAlgoConfigSetAttribute", [C.POINTER(Algorithm), integer, ptr, size]),
            ("cublasLtMatmulAlgoCapGetAttribute", [C.POINTER(Algorithm), integer, ptr, size, C.POINTER(size)]),
            ("cublasLtMatmul", [ptr] * 12 + [C.POINTER(Algorithm), ptr, size, ptr]),
        ):
            function = getattr(self.lib, name)
            function.argtypes = args
            function.restype = integer
        self.lib.cublasLtGetVersion.argtypes = []
        self.lib.cublasLtGetVersion.restype = size
        self.handle = ptr()
        self.objects = []
        self.call("cublasLtCreate", C.byref(self.handle))
        self.legacy = legacy

    def call(self, name, *args):
        result = getattr(self.lib, name)(*args)
        if result:
            raise RuntimeError(f"{name} returned cuBLAS status {result}")

    def create(self, kind, *args):
        handle = C.c_void_p()
        self.call("cublasLt" + kind + "Create", C.byref(handle), *args)
        self.objects.append((kind, handle))
        return handle

    def set(self, kind, handle, attr, value):
        self.call("cublasLt" + kind + "SetAttribute", handle, attr, C.byref(value), C.sizeof(value))

    def close(self):
        for kind, handle in reversed(self.objects):
            self.call("cublasLt" + kind + "Destroy", handle)
        self.call("cublasLtDestroy", self.handle)


def test_matmul(fused=False):
    legacy = int(torch.version.cuda.split(".")[0]) < 11
    torch.manual_seed(123)
    m, n, k = 16, 16, 16
    a, b = torch.randn(m, k), torch.randn(k, n)
    bias = torch.randn(m)
    ga, gb = a.t().contiguous().cuda(), b.t().contiguous().cuda()
    initial = torch.randn(m, n)
    gc = initial.t().contiguous().cuda()
    gd = gc if legacy and not fused else torch.empty_like(gc)
    gbias = bias.cuda()
    lt = BlasLt(legacy)
    try:
        version = lt.lib.cublasLtGetVersion()
        assert version
        print(f"cuBLASLt version={version}", flush=True)
        op = lt.create("MatmulDesc", lt.compute, *([] if legacy else [0]))
        ad = lt.create("MatrixLayout", 0, m, k, m)
        bd = lt.create("MatrixLayout", 0, k, n, k)
        cd = lt.create("MatrixLayout", 0, m, n, m)
        pref = lt.create("MatmulPreference")
        if fused:
            lt.set("MatmulDesc", op, 7, C.c_int(4))  # CUBLASLT_EPILOGUE_BIAS
            lt.set("MatmulDesc", op, 8, C.c_void_p(gbias.data_ptr()))
            if legacy:
                lt.set("MatmulPreference", pref, 11, C.c_uint32(4))  # EPILOGUE_MASK
        lt.set("MatmulPreference", pref, 1, C.c_size_t(0 if legacy else 1 << 20))
        results = (Heuristic * 8)()
        count = C.c_int()
        lt.call("cublasLtMatmulAlgoGetHeuristic", lt.handle, op, ad, bd, cd, cd, pref, len(results), results, C.byref(count))
        assert count.value > 0, "no cuBLASLt algorithm"
        result = next(result for result in results[:count.value] if result.state == 0)
        algo_id, written = C.c_int(), C.c_size_t()
        lt.call("cublasLtMatmulAlgoConfigGetAttribute", C.byref(result.algo), 0, C.byref(algo_id), C.sizeof(algo_id), C.byref(written))
        assert written.value == C.sizeof(algo_id)
        ids = (C.c_int * 32)()
        lt.call("cublasLtMatmulAlgoGetIds", lt.handle, lt.compute, 0, 0, 0, 0, 0, len(ids), ids, C.byref(count))
        assert count.value > 0
        initialized_algo = Algorithm()
        lt.call("cublasLtMatmulAlgoInit", lt.handle, lt.compute, 0, 0, 0, 0, 0, algo_id, C.byref(initialized_algo))
        tile = C.c_uint32()
        lt.call("cublasLtMatmulAlgoConfigGetAttribute", C.byref(result.algo), 1, C.byref(tile), C.sizeof(tile), C.byref(written))
        lt.call("cublasLtMatmulAlgoConfigSetAttribute", C.byref(result.algo), 1, C.byref(tile), C.sizeof(tile))
        check = Heuristic()
        lt.call("cublasLtMatmulAlgoCheck", lt.handle, op, ad, bd, cd, cd, C.byref(result.algo), C.byref(check))
        assert check.state == 0
        workspace = torch.empty(max(result.workspace, check.workspace), dtype=torch.uint8, device="cuda")
        alpha, beta = C.c_float(0.75), C.c_float(0.5)
        stream = torch.cuda.Stream()
        torch.cuda.synchronize()
        lt.call("cublasLtMatmul", lt.handle, op, C.byref(alpha), ga.data_ptr(), ad, gb.data_ptr(), bd,
                C.byref(beta), gc.data_ptr(), cd, gd.data_ptr(), cd, C.byref(result.algo), workspace.data_ptr(),
                workspace.numel(), stream.cuda_stream)
        stream.synchronize()
        expected = 0.75 * (a @ b) + 0.5 * initial
        if fused:
            expected += bias[:, None]
        torch.testing.assert_close(gd.t().cpu(), expected, rtol=0.005, atol=0.001)
        if gd is not gc:
            torch.testing.assert_close(gc.t().cpu(), initial)
        print(f"PASS: cuBLASLt heuristic, algorithm configuration and {'bias GEMM' if fused else 'GEMM'}", flush=True)
    finally:
        lt.close()


if __name__ == "__main__":
    test_matmul()
    test_matmul(fused=True)
