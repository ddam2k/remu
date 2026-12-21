# CUDA Proxy VRAM 스냅샷 검증

node-b WSL2에서 NVIDIA GeForce RTX 4060 Laptop GPU와 PyTorch 2.14.0+cu132를 사용했다. 일반 CUDA 연산 시험과 별도로, 동일한 REMu VM에서 살아 있는 PyTorch CUDA 컨텍스트의 VRAM을 파일에 저장하고 복원했다.

| 시험 | 결과 |
| --- | --- |
| 표준 PyTorch CUDA 행렬 곱, 1024×1024 | PASS |
| VRAM 스냅샷 파일 저장 | PASS (41,943,136 bytes) |
| 저장 후 GPU 텐서 값 변경 | PASS |
| 손상된 파일의 복원 거부 및 기존 GPU 데이터 유지 | PASS |
| 동일 GPU 가상 주소에 텐서 및 행렬 곱 결과 복원 | PASS |
| 복원 이후 동일 텐서의 행렬 곱 재실행 | PASS |
| 변경된 메모리 할당 내역의 복원 거부 | PASS |
| 기본 Driver API, 40 MiB + 17 bytes 단일 할당 복원 (두 VM, 각 2회) | PASS |
| VM 종료 후 GPU 워커 회수 | PASS |

```text
VRAM_SNAPSHOT_BYTES=41943136
PASS: live GPU tensors changed after snapshot
PASS: corrupted snapshot rejected before VRAM mutation
PASS: saved VRAM restored at original tensor addresses
PASS: PyTorch CUDA matrix multiplication resumed after VRAM restore
PASS: changed allocation inventory rejected
PYTORCH_SNAPSHOT_EXIT=0
```

실행 중인 CUDA 컨텍스트의 레거시 디바이스 할당을 복원했다. 40 MiB의 GPU 데이터가 저장되었으며, 텐서 포인터와 CPU 기준값 일치 여부를 검사했다. VM 스냅샷을 통한 종료 후 재기동 복원 및 Jetson Nano 실기 검증은 이 시험의 범위에 포함되지 않는다.

기본 Driver API 워커(별도 CUDA SDK 없이 빌드)에서도 32 MiB 공유 스테이징 경계를 넘는 단일 할당을 수정 후 복원했다. CUDA 컨텍스트가 동시에 유지되는 두 VM의 일반 인자 및 packed 인자 시험이 모두 통과했고, GPU 워커가 회수됐다.

실행 로그는 node-b WSL2의 `/tmp/remu-cuda-test-kj1rm7cp` (PyTorch) 및 `/tmp/remu-cuda-test-kct9vo77` (기본 Driver API)에 저장되어 있다. 두 시험 러너 모두 종료 코드 0을 반환했다.

- [실행 코드](../tests/gpu_pytorch_cuda_snapshot.py)
- [재현 방법 및 API 설명](../docs/cuda-proxy.md)
