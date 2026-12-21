#!/usr/bin/env python3
"""Remain in the same Python process across a complete REMu VM restore."""
import os
import torch


def main():
    torch.manual_seed(17)
    a_cpu = torch.randn(1024, 1024)
    b_cpu = torch.randn(1024, 1024)
    expected = a_cpu @ b_cpu
    a, b = a_cpu.cuda(), b_cpu.cuda()
    output = torch.empty_like(a)
    output.fill_(0)
    torch.mm(a, b, out=output)
    torch.cuda.synchronize()
    torch.testing.assert_close(output.cpu(), expected, rtol=0.005, atol=0.02)
    saved_ptrs = [tensor.data_ptr() for tensor in (a, b, output)]
    stream = torch.cuda.Stream()
    event = torch.cuda.Event()
    with torch.cuda.stream(stream):
        output.fill_(0)
        torch.mm(a, b, out=output)
        event.record()
    event.synchronize()
    torch.testing.assert_close(output.cpu(), expected, rtol=0.005, atol=0.02)
    print(f"CUDA_COLD_READY pid={os.getpid()} pointers={saved_ptrs}", flush=True)
    with open('/dev/ttyS0', 'r') as console:
        command = console.readline().strip().split()
        assert command and command[0] == 'resume' and len(command) <= 2, 'expected restore barrier'
        assert saved_ptrs == [tensor.data_ptr() for tensor in (a, b, output)]
        torch.testing.assert_close(a.cpu(), a_cpu)
        torch.testing.assert_close(b.cpu(), b_cpu)
        torch.testing.assert_close(output.cpu(), expected, rtol=0.005, atol=0.02)
        print("PASS: original PyTorch tensors and VRAM survived VM restore", flush=True)
        if len(command) == 2:
            marker = int(command[1])
            output.fill_(marker)
            torch.cuda.synchronize()
            assert output.data_ptr() == saved_ptrs[2]
            print(f"CUDA_CLONE_ISOLATION_READY marker={marker} pointer={output.data_ptr():#x}", flush=True)
            # The host waits for both restored VMs to overwrite the same
            # virtual address with different values before allowing either
            # VM to read it back. This catches accidental physical sharing.
            assert console.readline().strip() == 'verify', 'expected isolation barrier'
            torch.testing.assert_close(output.cpu(), torch.full_like(expected, float(marker)))
            print(f"PASS: independent GPU memory at {output.data_ptr():#x} marker={marker}", flush=True)
    with torch.cuda.stream(stream):
        output.fill_(0)
        torch.mm(a, b, out=output)
        event.record()
    event.synchronize()
    torch.testing.assert_close(output.cpu(), expected, rtol=0.005, atol=0.02)
    actual = a + b
    torch.cuda.synchronize()
    torch.testing.assert_close(actual.cpu(), a_cpu + b_cpu)
    print(f"PASS: PyTorch CUDA computation resumed after stopped VM restore pid={os.getpid()} pointers={saved_ptrs}", flush=True)


if __name__ == '__main__':
    main()
