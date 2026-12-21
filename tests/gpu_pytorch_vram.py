"""Verify ordinary CUDA tensor allocations and computation beyond VRAM."""

import argparse
import math
import time

import torch


MIB = 1024 * 1024


def report(stage, tensors):
    requested = sum(t.numel() * t.element_size() for t in tensors) / MIB
    print(f"{stage} at={time.time():.3f} tensor_mib={requested:.0f} "
          f"allocated_mib={torch.cuda.memory_allocated() / MIB:.1f} "
          f"reserved_mib={torch.cuda.memory_reserved() / MIB:.1f}", flush=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--target-mib", type=int, default=8704)
    parser.add_argument("--chunk-mib", type=int, default=64)
    parser.add_argument("--hold", type=float, default=6)
    parser.add_argument("--mode", choices=("matmul", "fill"), default="matmul")
    args = parser.parse_args()
    if args.chunk_mib <= 0 or args.target_mib < args.chunk_mib or args.hold < 0:
        parser.error("invalid allocation size or hold duration")
    side = math.isqrt(args.chunk_mib * MIB // 4)
    if side * side * 4 != args.chunk_mib * MIB:
        parser.error("chunk-mib must represent a square float32 matrix")
    if not torch.cuda.is_available():
        raise RuntimeError("CUDA is unavailable")

    properties = torch.cuda.get_device_properties(0)
    device = torch.device("cuda:0")
    capacity = properties.total_memory / MIB
    print(f"torch={torch.__version__} cuda={torch.version.cuda} "
          f"gpu={properties.name} physical_mib={capacity:.0f}", flush=True)
    tensors = []
    report("BASELINE", tensors)
    time.sleep(args.hold)
    inner = 16
    if args.mode == "fill":
        warm = torch.empty(16, device=device)
        warm.fill_(2.0)
        if warm[0].item() != 2.0:
            raise RuntimeError("CUDA fill and scalar read warm-up failed")
        del warm
    else:
        # Use CUDA matrix multiplication to populate every output byte.
        right = torch.ones(inner, side, dtype=torch.float32).to(device)
        vector = torch.ones(side, dtype=torch.float32).to(device)
        warm = torch.ones(1024, 1024, dtype=torch.float32).to(device)
        warm_output = warm @ warm
        torch.cuda.synchronize(device)
        if warm_output.cpu()[0, 0].item() != 1024:
            raise RuntimeError("CUDA warm-up matrix multiplication failed")
        del warm, warm_output
    torch.cuda.empty_cache()
    failed = False
    for i in range(args.target_mib // args.chunk_mib):
        try:
            tensor = torch.empty((side, side), dtype=torch.float32, device=device)
            if args.mode == "fill":
                tensor.fill_(float(i + 1))
            else:
                left = torch.full((side, inner), float(i + 1), dtype=torch.float32).to(device)
                torch.mm(left, right, out=tensor)
                del left
            torch.cuda.synchronize(device)
            tensors.append(tensor)
        except RuntimeError as error:
            if "out of memory" not in str(error).lower():
                raise
            print(f"OOM while allocating chunk {i+1}: {error}", flush=True)
            failed = True
            tensor = None
            torch.cuda.empty_cache()
            break
        if (i + 1) * args.chunk_mib % 256 == 0:
            report(f"ALLOC_{i+1}", tensors)
        if (i + 1) * args.chunk_mib >= 7168 and (i + 1) * args.chunk_mib % 256 == 0:
            time.sleep(1)

    report("HOLD", tensors)
    time.sleep(args.hold)
    print(f"COMPUTE: {args.mode} verification on all live CUDA tensors", flush=True)
    start = time.monotonic()
    for i, tensor in enumerate(tensors):
        if args.mode == "fill":
            tensor.add_(1.0)
            actual = tensor.sum().item()
            expected = float((i + 2) * tensor.numel())
            if actual != expected:
                raise RuntimeError(f"wrong result for tensor {i}: {actual} != {expected}")
        else:
            actual = torch.mm(tensor, vector.view(side, 1)).cpu().view(side)
            expected = torch.full((side,), float((i + 1) * inner * side))
            torch.testing.assert_close(actual, expected, rtol=0, atol=0)
        if (i + 1) * args.chunk_mib % 512 == 0 or i == len(tensors) - 1:
            report(f"VERIFIED_{i+1}", tensors)
    torch.cuda.synchronize(device)
    requested = sum(t.numel() * t.element_size() for t in tensors) / MIB
    print(f"VERIFIED: {requested:.0f} MiB of live CUDA tensors, "
          f"total_compute_seconds={time.monotonic() - start:.3f}", flush=True)
    achieved = (args.target_mib // args.chunk_mib) * args.chunk_mib
    if requested >= achieved and requested > capacity:
        print(f"RESULT: PASS, {requested:.0f} MiB verified, exceeded physical VRAM", flush=True)
    elif requested > capacity:
        print(f"RESULT: PARTIAL, {requested:.0f} MiB verified above physical VRAM but target not reached", flush=True)
    elif failed:
        print(f"RESULT: OOM before the requested target, verified {requested:.0f} MiB", flush=True)
    else:
        print("RESULT: target was below physical VRAM", flush=True)
    time.sleep(args.hold)


if __name__ == "__main__":
    main()
