"""Run in each Linux GPU VM to verify overlapping CUDA computations."""

import argparse
import time

import torch


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--id", type=int, required=True, help="Unique VM seed and log ID")
    parser.add_argument("--size", type=int, default=1024)
    parser.add_argument("--wait", type=float, default=20, help="Seconds to hold CUDA tensors before computing")
    parser.add_argument("--duration", type=float, default=12, help="Minimum GPU computation time in seconds")
    args = parser.parse_args()
    if args.size < 1 or args.wait < 0 or args.duration <= 0:
        parser.error("size and duration must be positive; wait must be nonnegative")

    torch.set_num_threads(1)
    print(f"torch={torch.__version__} cuda_build={torch.version.cuda}", flush=True)
    if not torch.cuda.is_available():
        raise RuntimeError("PyTorch cannot access a CUDA GPU")

    device = torch.device("cuda:0")
    gpu = torch.cuda.get_device_name(device)
    torch.manual_seed(args.id)
    left = torch.randn(args.size, args.size)
    right = torch.randn(args.size, args.size)
    expected = left @ right
    left_gpu, right_gpu = left.to(device), right.to(device)
    torch.cuda.synchronize(device)
    print(f"READY: PyTorch CUDA context and tensors allocated; VM={args.id}, GPU={gpu}", flush=True)
    time.sleep(args.wait)

    print(f"RUNNING: PyTorch GPU matrix multiplication VM={args.id}", flush=True)
    start = time.monotonic()
    rounds = 0
    while True:
        result = left_gpu @ right_gpu
        torch.cuda.synchronize(device)
        rounds += 1
        if time.monotonic() - start >= args.duration:
            break

    torch.testing.assert_close(result.cpu(), expected, rtol=0.005, atol=0.02)
    print(f"PASS: VM={args.id} {rounds} CUDA matrix multiplications "
          f"{args.size}x{args.size} verified", flush=True)


if __name__ == "__main__":
    main()
