"""Verify CUDA scalar write/read operations and pinned host transfers."""

import argparse
import torch


def fill():
    tensor = torch.empty((8192, 8192), dtype=torch.float32, device="cuda")
    tensor.fill_(3.25)
    torch.cuda.synchronize()
    expected = torch.full((8192, 8192), 3.25)
    torch.testing.assert_close(tensor.cpu(), expected, rtol=0, atol=0)
    print("PASS: CUDA fill_ wrote all 256 MiB correctly", flush=True)


def item():
    tensor = torch.tensor([17.25], dtype=torch.float32).to("cuda")
    assert tensor[0].item() == 17.25
    print("PASS: CUDA .item() returned the expected scalar", flush=True)


def pinned():
    host = torch.empty(1024 * 1024, dtype=torch.float32, pin_memory=True)
    host.fill_(4.5)
    device = host.to("cuda", non_blocking=True)
    torch.cuda.synchronize()
    host.fill_(-1)
    host.copy_(device, non_blocking=True)
    torch.cuda.synchronize()
    torch.testing.assert_close(host, torch.full_like(host, 4.5), rtol=0, atol=0)
    print("PASS: pinned host allocation and bidirectional CUDA copies", flush=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("operation", choices=("all", "fill", "item", "pinned"), default="all", nargs="?")
    args = parser.parse_args()
    print(f"torch={torch.__version__} GPU={torch.cuda.get_device_name(0)}", flush=True)
    for name, operation in (("fill", fill), ("item", item), ("pinned", pinned)):
        if args.operation in ("all", name):
            operation()


if __name__ == "__main__":
    main()
