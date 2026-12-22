#!/usr/bin/env python3
"""Run inside a VM with a CUDA-capable PyTorch installation and GPU driver."""
import argparse

import torch


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--size", type=int, default=1024)
    parser.add_argument("--native-ops", action="store_true")
    args = parser.parse_args()
    print(f"torch={torch.__version__} cuda_build={torch.version.cuda}", flush=True)
    if not torch.cuda.is_available():
        raise SystemExit("FAIL: PyTorch cannot access a CUDA GPU")
    print(f"cuda_devices={torch.cuda.device_count()}", flush=True)
    torch.manual_seed(42)
    left = torch.randn(args.size, args.size)
    right = torch.randn(args.size, args.size)
    expected = left @ right
    for index in range(torch.cuda.device_count()):
        device = torch.device(f"cuda:{index}")
        actual = left.to(device) @ right.to(device)
        torch.cuda.synchronize(device)
        torch.testing.assert_close(actual.cpu(), expected, rtol=0.005, atol=0.02)
        print(f"PASS: {torch.cuda.get_device_name(index)} CUDA matrix multiplication {args.size}x{args.size}", flush=True)
        if args.native_ops:
            a = torch.ones((256, 256), device=device)
            b = torch.full((256, 256), 2.0, device=device)
            c = (a + b) @ b
            torch.cuda.synchronize(device)
            torch.testing.assert_close(c.cpu(), torch.full((256, 256), 1536.0))
            print("PASS: CUDA tensor initialization, addition and matrix multiplication", flush=True)
            stream = torch.cuda.Stream(device=device)
            start = torch.cuda.Event(enable_timing=True)
            end = torch.cuda.Event(enable_timing=True)
            with torch.cuda.stream(stream):
                start.record()
                result = (a + b) @ b
                end.record()
            end.synchronize()
            torch.testing.assert_close(result.cpu(), torch.full((256, 256), 1536.0))
            print(f"PASS: CUDA stream and events ({start.elapsed_time(end):.3f} ms)", flush=True)


if __name__ == "__main__":
    main()
