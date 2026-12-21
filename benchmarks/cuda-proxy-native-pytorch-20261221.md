# node-b CUDA Proxy 표준 PyTorch CUDA 검증

WSL2의 node-b에서 독립적인 REMu 테스트 노드와 VM을 실행했다. GPU는 NVIDIA GeForce RTX 4060 Laptop GPU, 게스트 커널은 6.8.0-155-generic, PyTorch는 2.14.0+cu132 (CUDA 13.2)이다.

| 시험 | 결과 |
| --- | --- |
| `torch.cuda.is_available()` 및 장치 수 조회 | PASS (1개) |
| CPU→GPU 텐서 복사, `left @ right`, 동기화, GPU→CPU 복사 (1024×1024) | PASS |
| `torch.ones` 및 `torch.full` GPU 직접 생성, 덧셈, 행렬 곱 (256×256) | PASS |
| 기본 Driver API 2개 VM 동시 CUDA 컨텍스트, PTX 실행, 40 MiB 데이터 전송 | PASS |
| VM 종료 뒤 GPU 워커 회수 | PASS |

행렬 곱은 실제 호스트 cuBLAS를 호출하며, GPU 직접 생성 및 덧셈은 PyTorch CUDA fatbin으로부터 로딩한 GPU 커널을 실행한다. 모든 PyTorch 결과를 CPU 기준값과 `torch.testing.assert_close`로 비교했다. 표준 PyTorch 패키지를 사용했으며 별도 사용자 정의 연산이 필요하지 않았다.

```text
torch=2.14.0+cu132 cuda_build=13.2
cuda_devices=1
PASS: NVIDIA GeForce RTX 4060 Laptop GPU CUDA matrix multiplication 1024x1024
PASS: CUDA tensor initialization, addition and matrix multiplication
PYTORCH_NATIVE_EXIT=0
```

시험 러너는 종료 코드 0을 반환했고 GPU 세션 프로세스가 회수됐음을 확인했다. 운영 remud와 분리된 테스트 노드를 사용했다.

- [JSON 시험 결과](cuda-proxy-native-pytorch-20261221.json)
- [PyTorch 시험 코드](../tests/gpu_pytorch.py)
- [빌드 및 재현 방법](../docs/cuda-proxy.md)

이 결과의 범위는 CUDA 13 Runtime 호환 계층, Tensor 메모리 연산, FP32 행렬 곱과 일반 커널 실행이다. CUDA Graph, IPC 메모리 공유, NCCL, cuDNN 및 Jetson Nano 실기 호환성은 검증 범위에 포함되지 않았다.
