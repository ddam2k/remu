#!/usr/bin/env python3
"""Compare CUDA cuDNN convolution training against a CPU reference in a VM."""
import copy

import torch
from torch import nn


def main():
    torch.set_num_threads(2)
    torch.manual_seed(42)
    assert torch.cuda.is_available(), "CUDA device unavailable"
    assert torch.backends.cudnn.is_available(), "PyTorch cuDNN unavailable"
    torch.backends.cudnn.enabled = True
    torch.backends.cudnn.benchmark = False
    torch.backends.cudnn.deterministic = True
    torch.backends.cudnn.allow_tf32 = False
    print(f"torch={torch.__version__} cuda={torch.version.cuda} cudnn={torch.backends.cudnn.version()} "
          f"device={torch.cuda.get_device_name(0)}", flush=True)

    cpu = nn.Sequential(nn.Conv2d(3, 4, 3, padding=1), nn.ReLU(), nn.Conv2d(4, 2, 3, padding=1))
    gpu = copy.deepcopy(cpu).cuda()
    cpu_optimizer = torch.optim.SGD(cpu.parameters(), lr=0.05)
    gpu_optimizer = torch.optim.SGD(gpu.parameters(), lr=0.05)
    sample = torch.randn(2, 3, 16, 16)
    target = torch.randn(2, 2, 16, 16)
    target_gpu = target.cuda()
    original = next(gpu.parameters()).detach().cpu().clone()

    for step in range(2):
        cpu_optimizer.zero_grad()
        gpu_optimizer.zero_grad()
        x = sample.clone().requires_grad_(True)
        x_gpu = sample.cuda().requires_grad_(True)
        reference = cpu(x)
        actual = gpu(x_gpu)
        reference_loss = (reference - target).square().mean()
        actual_loss = (actual - target_gpu).square().mean()
        reference_loss.backward()
        actual_loss.backward()
        torch.cuda.synchronize()
        torch.testing.assert_close(actual.cpu(), reference, rtol=0.005, atol=0.001)
        torch.testing.assert_close(actual_loss.cpu(), reference_loss, rtol=0.005, atol=0.001)
        torch.testing.assert_close(x_gpu.grad.cpu(), x.grad, rtol=0.01, atol=0.001)
        for cpu_param, gpu_param in zip(cpu.parameters(), gpu.parameters()):
            torch.testing.assert_close(gpu_param.grad.cpu(), cpu_param.grad, rtol=0.01, atol=0.001)
        cpu_optimizer.step()
        gpu_optimizer.step()
        torch.cuda.synchronize()
        for cpu_param, gpu_param in zip(cpu.parameters(), gpu.parameters()):
            torch.testing.assert_close(gpu_param.cpu(), cpu_param, rtol=0.005, atol=0.001)
        print(f"PASS: cuDNN CNN training step {step + 1}: loss={actual_loss.item():.6f}", flush=True)

    assert not torch.equal(original, next(gpu.parameters()).detach().cpu()), "weights did not update"
    print("PASS: cuDNN CNN forward, backward gradients and SGD weights", flush=True)


if __name__ == "__main__":
    main()
