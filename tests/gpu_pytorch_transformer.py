#!/usr/bin/env python3
"""Train a PyTorch Transformer encoder and compare fused Lt projections to CPU."""
import contextlib
import copy
import ctypes as C

import torch
from torch import nn

from gpu_pytorch_blaslt import BlasLt, Heuristic


class LtProjection(torch.autograd.Function):
    @staticmethod
    def forward(ctx, x, weight, bias):
        x = x.contiguous()
        weight = weight.contiguous()
        bias = bias.contiguous()
        ctx.save_for_backward(x, weight)
        legacy = int(torch.version.cuda.split(".")[0]) < 11
        m, k = weight.shape
        n = x.numel() // k
        output = torch.empty((*x.shape[:-1], m), dtype=x.dtype, device=x.device)
        lt = BlasLt(legacy)
        try:
            op = lt.create("MatmulDesc", lt.compute, *([] if legacy else [0]))
            ad = lt.create("MatrixLayout", 0, k, m, k)
            bd = lt.create("MatrixLayout", 0, k, n, k)
            cd = lt.create("MatrixLayout", 0, m, n, m)
            pref = lt.create("MatmulPreference")
            lt.set("MatmulDesc", op, 3, C.c_int(1))  # transposed weight
            lt.set("MatmulDesc", op, 7, C.c_int(4))  # BIAS epilogue
            lt.set("MatmulDesc", op, 8, C.c_void_p(bias.data_ptr()))
            lt.set("MatmulPreference", pref, 1, C.c_size_t(0 if legacy else 1 << 20))
            if legacy:
                lt.set("MatmulPreference", pref, 11, C.c_uint32(4))
            results = (Heuristic * 8)()
            count = C.c_int()
            lt.call("cublasLtMatmulAlgoGetHeuristic", lt.handle, op, ad, bd, cd, cd, pref,
                    len(results), results, C.byref(count))
            result = next((r for r in results[:count.value] if r.state == 0), None)
            assert result is not None, "no cuBLASLt bias algorithm for Transformer projection"
            workspace = torch.empty(result.workspace, dtype=torch.uint8, device=x.device)
            alpha, beta = C.c_float(1), C.c_float(0)
            lt.call("cublasLtMatmul", lt.handle, op, C.byref(alpha), weight.data_ptr(), ad,
                    x.data_ptr(), bd, C.byref(beta), output.data_ptr(), cd, output.data_ptr(), cd,
                    C.byref(result.algo), workspace.data_ptr(), workspace.numel(), torch.cuda.current_stream().cuda_stream)
        finally:
            lt.close()
        return output

    @staticmethod
    def backward(ctx, grad):
        x, weight = ctx.saved_tensors
        flat_grad = grad.reshape(-1, weight.shape[0])
        flat_x = x.reshape(-1, weight.shape[1])
        return (flat_grad @ weight).reshape_as(x), flat_grad.t() @ flat_x, flat_grad.sum(0)


class LtLinear(nn.Linear):
    def forward(self, x):
        if x.is_cuda:
            return LtProjection.apply(x, self.weight, self.bias)
        return super().forward(x)


class Transformer(nn.Module):
    def __init__(self, fused):
        super().__init__()
        layer = nn.TransformerEncoderLayer(d_model=32, nhead=4, dim_feedforward=64,
                                           dropout=0, batch_first=True)
        self.encoder = nn.TransformerEncoder(layer, num_layers=2)
        self.classifier = nn.Linear(32, 16)
        if fused:
            for block in self.encoder.layers:
                for name in ("linear1", "linear2"):
                    old = getattr(block, name)
                    projection = LtLinear(old.in_features, old.out_features)
                    projection.load_state_dict(old.state_dict())
                    setattr(block, name, projection)
            old = self.classifier
            self.classifier = LtLinear(old.in_features, old.out_features)
            self.classifier.load_state_dict(old.state_dict())

    def forward(self, x):
        return self.classifier(self.encoder(x))


def train(fused):
    torch.manual_seed(42)
    cpu = Transformer(fused)
    gpu = copy.deepcopy(cpu).cuda()
    co, go = torch.optim.SGD(cpu.parameters(), lr=0.01), torch.optim.SGD(gpu.parameters(), lr=0.01)
    sample = torch.randn(2, 8, 32)
    labels = torch.randint(0, 16, (2, 8))
    loss_fn = nn.CrossEntropyLoss()
    original = next(gpu.parameters()).detach().cpu().clone()
    mode = "explicit cuBLASLt bias projections" if fused else "standard PyTorch"
    for step in range(2):
        co.zero_grad()
        go.zero_grad()
        x = sample.clone().requires_grad_(True)
        gx = sample.cuda().requires_grad_(True)
        expected, actual = cpu(x), gpu(gx)
        cl = loss_fn(expected.reshape(-1, 16), labels.flatten())
        gl = loss_fn(actual.reshape(-1, 16), labels.cuda().flatten())
        cl.backward()
        gl.backward()
        torch.cuda.synchronize()
        torch.testing.assert_close(actual.cpu(), expected, rtol=0.01, atol=0.001)
        torch.testing.assert_close(gl.cpu(), cl, rtol=0.01, atol=0.001)
        torch.testing.assert_close(gx.grad.cpu(), x.grad, rtol=0.03, atol=0.001)
        for cp, gp in zip(cpu.parameters(), gpu.parameters()):
            torch.testing.assert_close(gp.grad.cpu(), cp.grad, rtol=0.03, atol=0.002)
        co.step()
        go.step()
        torch.cuda.synchronize()
        for cp, gp in zip(cpu.parameters(), gpu.parameters()):
            torch.testing.assert_close(gp.cpu(), cp, rtol=0.01, atol=0.001)
        print(f"PASS: Transformer {mode} step {step+1}: loss={gl.item():.6f}", flush=True)
    assert not torch.equal(original, next(gpu.parameters()).detach().cpu())
    print(f"PASS: Transformer {mode} training", flush=True)


if __name__ == "__main__":
    torch.set_num_threads(2)
    torch.backends.cuda.matmul.allow_tf32 = False
    print(f"torch={torch.__version__} cuda={torch.version.cuda} device={torch.cuda.get_device_name(0)}", flush=True)
    # The math SDPA backend exists on current PyTorch and uses portable batched
    # GEMM and softmax. PyTorch 1.10 uses the equivalent unfused MHA path.
    context = (torch.backends.cuda.sdp_kernel(enable_flash=False, enable_mem_efficient=False, enable_math=True)
               if hasattr(torch.backends.cuda, "sdp_kernel") else contextlib.ExitStack())
    with context:
        train(False)
        train(True)
