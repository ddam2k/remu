#!/usr/bin/env python3
"""Train a small-image ResNet-18 on CUDA and compare to a CPU reference."""
import argparse
import copy

import torch
from torch import nn


class BasicBlock(nn.Module):
    def __init__(self, channels_in, channels_out, stride=1):
        super().__init__()
        self.conv1 = nn.Conv2d(channels_in, channels_out, 3, stride=stride, padding=1, bias=False)
        self.bn1 = nn.BatchNorm2d(channels_out)
        self.conv2 = nn.Conv2d(channels_out, channels_out, 3, padding=1, bias=False)
        self.bn2 = nn.BatchNorm2d(channels_out)
        self.relu = nn.ReLU()
        self.skip = nn.Identity() if stride == 1 and channels_in == channels_out else nn.Sequential(
            nn.Conv2d(channels_in, channels_out, 1, stride=stride, bias=False), nn.BatchNorm2d(channels_out))

    def forward(self, x):
        return self.relu(self.bn2(self.conv2(self.relu(self.bn1(self.conv1(x))))) + self.skip(x))


class ResNet18(nn.Module):
    def __init__(self, width, standard=False):
        super().__init__()
        self.standard = standard
        if standard:
            self.stem = nn.Sequential(nn.Conv2d(3, width, 7, stride=2, padding=3, bias=False),
                                      nn.BatchNorm2d(width), nn.ReLU(), nn.MaxPool2d(3, stride=2, padding=1))
        else:
            self.stem = nn.Sequential(nn.Conv2d(3, width, 3, padding=1, bias=False), nn.BatchNorm2d(width), nn.ReLU())
        layers = []
        channels = width
        for index, output in enumerate((width, width * 2, width * 4, width * 8)):
            layers.extend((BasicBlock(channels, output, 1 if index == 0 else 2), BasicBlock(output, output)))
            channels = output
        self.layers = nn.Sequential(*layers)
        self.pool = nn.AdaptiveAvgPool2d(1)
        self.fc = nn.Linear(channels, 1000 if standard else 10)
        if standard:
            for module in self.modules():
                if isinstance(module, nn.Conv2d):
                    nn.init.kaiming_normal_(module.weight, mode="fan_out", nonlinearity="relu")
                elif isinstance(module, nn.BatchNorm2d):
                    nn.init.constant_(module.weight, 1)
                    nn.init.constant_(module.bias, 0)

    def forward(self, x):
        features = self.pool(self.layers(self.stem(x))).flatten(1)
        if self.standard:
            return self.fc(features)
        # Express the linear classifier with GEMM and bias addition. This
        # exercises the existing cuBLAS path without a fused cuBLASLt epilogue.
        return features @ self.fc.weight.t() + self.fc.bias


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--width", type=int, default=8)
    parser.add_argument("--steps", type=int, default=2)
    parser.add_argument("--standard", action="store_true", help="use the full ImageNet ResNet-18 architecture and nn.Linear classifier")
    parser.add_argument("--image-size", type=int, help="training image size (standard default 64, compact default 16)")
    args = parser.parse_args()
    torch.set_num_threads(2)
    torch.manual_seed(42)
    assert torch.cuda.is_available() and torch.backends.cudnn.is_available()
    torch.backends.cudnn.enabled = True
    torch.backends.cudnn.benchmark = False
    torch.backends.cudnn.deterministic = True
    torch.backends.cudnn.allow_tf32 = False
    width = 64 if args.standard else args.width
    image_size = args.image_size or (64 if args.standard else 16)
    print(f"torch={torch.__version__} cuda={torch.version.cuda} cudnn={torch.backends.cudnn.version()} "
          f"device={torch.cuda.get_device_name(0)} resnet18_width={width} image_size={image_size}", flush=True)
    cpu = ResNet18(width, args.standard)
    if args.standard:
        count = sum(parameter.numel() for parameter in cpu.parameters())
        assert count == 11689512, count
        print(f"Standard ResNet-18 parameters={count}", flush=True)
    gpu = copy.deepcopy(cpu).cuda()
    co = torch.optim.SGD(cpu.parameters(), lr=0.01)
    go = torch.optim.SGD(gpu.parameters(), lr=0.01)
    sample = torch.randn(2, 3, image_size, image_size)
    labels = torch.tensor([1, 5], dtype=torch.long)
    criterion = nn.CrossEntropyLoss()
    original = next(gpu.parameters()).detach().cpu().clone()
    for step in range(args.steps):
        if args.standard and step:
            # Use the exact training checkpoint for the next CPU reference.
            # Tiny independent FP32 updates can change ReLU/max-pool branches
            # in a deep network. Validate each SGD step from the same weights
            # and running statistics while the GPU keeps training in place.
            cpu.load_state_dict({name: value.detach().cpu() for name, value in gpu.state_dict().items()})
        co.zero_grad()
        go.zero_grad()
        x = sample.clone().requires_grad_(True)
        gx = sample.cuda().requires_grad_(True)
        expected, actual = cpu(x), gpu(gx)
        loss, gpu_loss = criterion(expected, labels), criterion(actual, labels.cuda())
        loss.backward()
        gpu_loss.backward()
        torch.cuda.synchronize()
        torch.testing.assert_close(actual.cpu(), expected, rtol=0.02, atol=0.003)
        torch.testing.assert_close(gpu_loss.cpu(), loss, rtol=0.02, atol=0.003)
        torch.testing.assert_close(gx.grad.cpu(), x.grad, rtol=0.03, atol=0.003)
        for cp, gp in zip(cpu.parameters(), gpu.parameters()):
            torch.testing.assert_close(gp.grad.cpu(), cp.grad, rtol=0.03, atol=0.004)
        co.step()
        go.step()
        torch.cuda.synchronize()
        for cp, gp in zip(cpu.parameters(), gpu.parameters()):
            torch.testing.assert_close(gp.cpu(), cp, rtol=0.02, atol=0.003)
        for cb, gb in zip(cpu.buffers(), gpu.buffers()):
            torch.testing.assert_close(gb.cpu(), cb, rtol=0.02, atol=0.003)
        print(f"PASS: ResNet-18 training step {step+1}: loss={gpu_loss.item():.6f}", flush=True)
    assert not torch.equal(original, next(gpu.parameters()).detach().cpu())
    cpu.eval()
    gpu.eval()
    with torch.no_grad():
        torch.testing.assert_close(gpu(sample.cuda()).cpu(), cpu(sample), rtol=0.02, atol=0.003)
    print("PASS: ResNet-18 forward, backward, SGD, BatchNorm statistics and inference", flush=True)
    if args.standard:
        print("PASS: standard ResNet-18 training with nn.Linear", flush=True)


if __name__ == "__main__":
    main()
