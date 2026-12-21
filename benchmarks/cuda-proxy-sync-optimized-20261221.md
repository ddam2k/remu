# node-b CUDA Proxy 버전 4 동기화 지연 및 PyTorch 시험

## 반복 커널 호출 성능

버전 3에서 사용하던 32 MiB 공유 RAM 데이터 버퍼에 64 KiB 제어 영역을 추가했다. 로컬 CUDA 워커가 커널 실행 또는 동기화 응답 뒤 최대 500 µs 동안 준비 상태를 유지하며 다음 `cuLaunchKernel`/`cuCtxSynchronize` 호출을 공유 제어 영역을 통해 수신한다. 게스트의 원자적 상태 변경으로 워커가 요청을 인수하며, 완료 번호를 이용해 응답을 읽는다. 워커가 유휴 상태로 돌아가면 기존 VirtIO 경로를 사용한다. 이미 인수한 요청의 실행 시간이 길어지면 대기 전용 VirtIO 요청으로 완료를 확인하며 GPU 작업을 재제출하지 않는다.

RTX 4060 Laptop GPU, 드라이버 610.91, WSL2, 동일 게스트 커널 및 2 vCPU·2 GiB RAM VM에서 각 방식 3회를 측정했다. 아래 값은 400회 호출의 중앙값이며 각 호출에서 실제 정수 증가 커널을 실행하고 결과를 확인했다. 배치 시험은 400회 제출 뒤 한 번 동기화한다.

| 시험 | 이전 CUDA Proxy v3 (µs) | CUDA Proxy v4 (µs) | DXG 재측정 (µs) |
|---|---:|---:|---:|
| 일반 인자 / 매회 동기화 | 362.63 | 34.92 | 339.16 |
| 일반 인자 / 배치 제출 | 199.24 | 14.43 | 217.86 |
| Packed 인자 / 매회 동기화 | 360.88 | 39.97 | 270.89 |
| Packed 인자 / 배치 제출 | 195.79 | 12.52 | 230.68 |

일반 인자의 매회 동기화 지연은 이전 버전보다 90.4% 감소했다. CUDA Proxy v4의 일반 인자 동기화 시험 범위는 34.73–38.34 µs, DXG는 194.25–479.41 µs였다. 연속 호출의 준비 경로로 측정한 값이며, 유휴 상태에서 시작하는 단독 호출에는 일반 VirtIO 요청 비용이 포함된다.

모든 6회 성능 시험에서 전송과 연산 결과를 검증했다. 40 MiB 공유 메모리 경계 복사, 두 VM 동시 컨텍스트·커널 실행, 모듈 및 워커 회수, 초기화 전 드라이버 버전과 지원 심볼 조회를 추가로 검증했다. AArch64 C 소스 교차 컴파일과 Rust 라이브러리 테스트 100개가 통과했으며 Rust 테스트 2개는 ignore 상태이다.

원시 데이터는 [동기화 최적화 JSON](cuda-proxy-sync-optimized-20261221.json)에 있다.

## PyTorch 연산 시험

이 절은 Runtime 호환 구현 이전의 시험 기록이다. 이후 표준 `torch.cuda` 행렬 곱과 GPU 텐서 연산이 통과한 결과는 [CUDA Runtime 호환 시험](cuda-proxy-native-pytorch-20261221.md)에 기록했다.

Python 3.14 및 PyTorch 2.14.0+cu132(CUDA 13.2)를 설치한 ext4 VM 이미지를 임시 복제하여 동일한 node-b 로컬 CUDA Proxy로 테스트했다.

| 시험 | 결과 |
|---|---|
| 표준 `torch.cuda.is_available()` 및 CUDA 텐서 행렬 곱 | 초기화 실패 (CUDA Runtime 오류 36) |
| PyTorch 사용자 정의 `torch.ops.remu_cuda.mm`, 256×256 | 통과 |
| PyTorch 사용자 정의 `torch.ops.remu_cuda.mm`, 1024×1024 | 통과 |

사용자 정의 연산은 PyTorch 텐서에서 실제 CUDA 메모리를 할당하고 HtoD 전송, PTX FP32 행렬 곱 커널 제출, 컨텍스트 동기화, DtoH 전송을 수행했다. 출력 텐서는 PyTorch CPU 기준값과 `torch.testing.assert_close`로 검증했다. 두 VM 실행의 커널 제출 및 동기화 시간은 256×256에서 2.763–5.552 ms, 1024×1024에서 3.236–4.714 ms였다. 이 수치는 사용자 정의 비-tiled PTX 커널에 대한 측정이다.

표준 PyTorch CUDA 초기화는 CUDA Runtime이 요청한 `cuGetExportTable`, 스트림, 이벤트, 바이너리/라이브러리 로딩 등 지원되지 않는 Driver API가 있어 `cudaGetDeviceCount()` 단계에서 Runtime 오류 36을 반환했다. 두 번의 시도에서 동일한 초기화 오류를 확인했다. CUDA Runtime의 전체 호환성과 `torch.cuda` 텐서 경로는 추가 구현 대상이다. `cuGetProcAddress`의 지원 심볼 조회는 구현된 Driver API 부분집합의 진입점을 반환하며, 나머지는 지원 여부를 확인할 수 있도록 응답한다. [CUDA Driver Entry Point Access](https://docs.nvidia.com/cuda/cuda-driver-api/cuda_driver_api/group__CUDA__DRIVER__ENTRY__POINT.html).

- [PyTorch 실측 기록](cuda-proxy-pytorch-20261221.json)
- [PyTorch 사용자 정의 연산 시험](../tests/gpu_pytorch_cuda_proxy.py)
- [표준 PyTorch CUDA 시험](../tests/gpu_pytorch.py)
- [VM 시험 러너](../tools/cuda-proxy/test-vm.py)

VM은 운영 remud와 분리된 테스트 프로세스에서 실행했으며 GPU 워커가 종료된 것을 확인했다.
