#!/usr/bin/env python3
"""Execute a real cuDNN backend convolution graph using PyTorch device memory.

The public cuDNN 8.2/9 backend enum values below are shared by both SDKs.
Resolve symbols through the preloaded proxy rather than the guest CUDA library.
"""
import ctypes as C

import torch


HANDLE, DATA_TYPE, BOOLEAN, INT64, FLOAT, VOID_PTR, CONV_MODE, HEUR_MODE, DESC = 0, 1, 2, 3, 4, 6, 7, 8, 15
CONVOLUTION, ENGINECFG, ENGINEHEUR, PLAN, CONV_FORWARD, OPGRAPH, VARIANT, TENSOR = 1, 3, 4, 5, 10, 15, 16, 17


class Backend:
    def __init__(self):
        self.lib = C.CDLL(None)
        ptr = C.c_void_p
        for name, args in (
            ("cudnnCreate", [C.POINTER(ptr)]), ("cudnnDestroy", [ptr]),
            ("cudnnBackendCreateDescriptor", [C.c_int, C.POINTER(ptr)]),
            ("cudnnBackendDestroyDescriptor", [ptr]), ("cudnnBackendFinalize", [ptr]),
            ("cudnnBackendSetAttribute", [ptr, C.c_int, C.c_int, C.c_int64, ptr]),
            ("cudnnBackendGetAttribute", [ptr, C.c_int, C.c_int, C.c_int64, C.POINTER(C.c_int64), ptr]),
            ("cudnnBackendExecute", [ptr, ptr, ptr]),
        ):
            function = getattr(self.lib, name)
            function.argtypes = args
            function.restype = C.c_int
        self.handle = ptr()
        self.checked("cudnnCreate", C.byref(self.handle))
        self.descriptors = []

    def checked(self, name, *args):
        status = getattr(self.lib, name)(*args)
        if status:
            raise RuntimeError(f"{name} returned cuDNN status {status}")

    def create(self, kind):
        value = C.c_void_p()
        self.checked("cudnnBackendCreateDescriptor", kind, C.byref(value))
        self.descriptors.append(value)
        return value

    def set(self, desc, attribute, kind, ctype, *values):
        array = (ctype * len(values))(*values)
        self.checked("cudnnBackendSetAttribute", desc, attribute, kind, len(values), array)

    def finish(self, desc):
        self.checked("cudnnBackendFinalize", desc)
        return desc

    def tensor(self, tensor, uid):
        desc = self.create(TENSOR)
        self.set(desc, 901, DATA_TYPE, C.c_int, 0)  # CUDNN_DATA_FLOAT
        self.set(desc, 902, INT64, C.c_int64, *tensor.shape)
        self.set(desc, 903, INT64, C.c_int64, *tensor.stride())
        self.set(desc, 900, INT64, C.c_int64, 16)
        self.set(desc, 906, INT64, C.c_int64, uid)
        self.set(desc, 907, BOOLEAN, C.c_bool, False)
        return self.finish(desc)

    def scalar(self, desc, attribute):
        value, count = C.c_int64(), C.c_int64()
        self.checked("cudnnBackendGetAttribute", desc, attribute, INT64, 1, C.byref(count), C.byref(value))
        assert count.value == 1
        return value.value

    def configs(self, graph, mode):
        heur = self.create(ENGINEHEUR)
        self.set(heur, 200, HEUR_MODE, C.c_int, mode)
        self.set(heur, 201, DESC, C.c_void_p, graph)
        self.finish(heur)
        count = C.c_int64()
        self.checked("cudnnBackendGetAttribute", heur, 202, DESC, 0, C.byref(count), None)
        if not count.value:
            return []
        configs = [self.create(ENGINECFG) for _ in range(min(count.value, 128))]
        values = (C.c_void_p * len(configs))(*configs)
        self.checked("cudnnBackendGetAttribute", heur, 202, DESC, len(configs), C.byref(count), values)
        return configs[:count.value]

    def close(self):
        for descriptor in reversed(self.descriptors):
            self.lib.cudnnBackendDestroyDescriptor(descriptor)
        self.lib.cudnnDestroy(self.handle)


def test_graph():
    x = torch.randn(2, 3, 8, 8)
    weight = torch.randn(4, 3, 3, 3)
    expected = torch.nn.functional.conv2d(x, weight, padding=1)
    gx, gw = x.cuda(), weight.cuda()
    gy = torch.empty_like(expected, device="cuda")
    backend = Backend()
    try:
        xd, wd, yd = (backend.tensor(tensor, uid) for uid, tensor in enumerate((gx, gw, gy), 1))
        conv = backend.create(CONVOLUTION)
        backend.set(conv, 100, DATA_TYPE, C.c_int, 0)
        backend.set(conv, 101, CONV_MODE, C.c_int, 1)  # cross-correlation
        backend.set(conv, 106, INT64, C.c_int64, 2)
        for attribute in (102, 103, 104, 105):
            backend.set(conv, attribute, INT64, C.c_int64, 1, 1)
        backend.finish(conv)
        operation = backend.create(CONV_FORWARD)
        backend.set(operation, 700, FLOAT, C.c_float, 1.0)
        backend.set(operation, 701, FLOAT, C.c_float, 0.0)
        for attribute, descriptor in ((702, conv), (703, wd), (704, xd), (705, yd)):
            backend.set(operation, attribute, DESC, C.c_void_p, descriptor)
        backend.finish(operation)
        graph = backend.create(OPGRAPH)
        backend.set(graph, 800, HANDLE, C.c_void_p, backend.handle)
        backend.set(graph, 801, DESC, C.c_void_p, operation)
        backend.finish(graph)
        errors = []
        for mode in (0, 2):  # instant and fallback heuristics
            try:
                configs = backend.configs(graph, mode)
            except RuntimeError as error:
                errors.append(str(error))
                continue
            for config in configs:
                try:
                    plan = backend.create(PLAN)
                    backend.set(plan, 400, HANDLE, C.c_void_p, backend.handle)
                    backend.set(plan, 401, DESC, C.c_void_p, config)
                    backend.finish(plan)
                    workspace = torch.empty(backend.scalar(plan, 402), dtype=torch.uint8, device="cuda")
                    pack = backend.create(VARIANT)
                    backend.set(pack, 1000, INT64, C.c_int64, 1, 2, 3)
                    backend.set(pack, 1001, VOID_PTR, C.c_void_p, gx.data_ptr(), gw.data_ptr(), gy.data_ptr())
                    backend.set(pack, 1003, VOID_PTR, C.c_void_p, workspace.data_ptr())
                    backend.finish(pack)
                    backend.checked("cudnnBackendExecute", backend.handle, plan, pack)
                    torch.cuda.synchronize()
                    torch.testing.assert_close(gy.cpu(), expected, rtol=0.005, atol=0.001)
                    print("PASS: cuDNN backend convolution graph and GPU result", flush=True)
                    return
                except RuntimeError as error:
                    errors.append(str(error))
        raise RuntimeError("cuDNN graph has no usable engine: " + "; ".join(errors[-5:]))
    finally:
        backend.close()


if __name__ == "__main__":
    test_graph()
