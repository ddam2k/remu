# CUDA API 프록시 (실험적)

CUDA Driver API의 일부를 REMu VM에서 실행할 수 있다. 기존 DXG VirtIO 장치와 게스트 커널 모듈을 사용하며, VM을 실행하는 Linux 호스트의 네이티브 CUDA 드라이버가 GPU 작업을 수행한다.

신규 API, 모델 호환성, 성능 및 GPU 스냅샷 관련 개선 과제는 [CUDA 개발 TODO](cuda-todo.md)를 참고한다.

```mermaid
flowchart LR
    A[Linux VM CUDA 애플리케이션] --> B[게스트 libcuda.so.1]
    B --> C[remu_dxg.ko /dev/dxg]
    C --> D[REMu VirtIO 요청·응답 큐]
    D --> E[VM별 로컬 CUDA 워커]
    F[32 MiB 데이터 및 제어 공유 메모리] --- B
    F --- E
    E --> G[네이티브 CUDA Driver API]
    G --> H[NVIDIA GPU]
```

## 로컬 GPU 사용

GPU 노드에서 워커와 게스트 라이브러리를 빌드한다. CUDA SDK 헤더 또는 CUDA 컴파일러는 필요하지 않으며 GNU C 컴파일러, make 및 Linux의 동적 로더를 사용한다.

```sh
make -C tools/cuda-proxy

# WSL2 GPU 노드의 remud 환경
export REMU_EXPERIMENTAL_DXG_PROXY=1
export REMU_CUDA_DRIVER=/usr/lib/wsl/lib/libcuda.so.1
export REMU_CUDA_PROXY_WORKER="$PWD/tools/cuda-proxy/remu-cuda-worker"
```

REMu는 CUDA VM의 첫 요청에서 별도의 로컬 프로세스로 `remu-cuda-worker`를 실행하며, 게스트가 장치를 닫으면 해당 워커를 회수한다. CUDA API 모드는 기존 `--dxg-proxy` VM 설정과 노드의 `dxg_proxy_available` 상태를 재사용한다. `REMU_CUDA_PROXY_WORKER`를 지정하면 CUDA API 백엔드가 선택되고, 해당 환경 변수를 설정하지 않으면 D3DKMT 백엔드를 사용한다. 모드별 전용 remud를 구성한다. WDDM VRAM 예약 및 제한 값은 CUDA API 모드에서 0이어야 한다.

기존 버전 2의 `REMU_CUDA_PROXY_SOCKET` 설정은 제거하고 위 워커 경로로 교체한다. 버전 4의 호스트 및 게스트 구성 요소는 함께 빌드해야 한다.

```sh
remu vm start --name cuda-vm --node node-b --dxg-proxy --mem 4096 --cpus 2 guest.raw
```

게스트에서 실행 커널 헤더를 이용해 DXG 모듈을 다시 빌드하고 CUDA API 프록시 라이브러리를 설치한다.

```sh
make -C tools/dxg-proxy
sudo insmod tools/dxg-proxy/remu_dxg.ko
make -C tools/cuda-proxy

# VM 안에서 로컬 프록시 라이브러리를 지정한다.
export LD_LIBRARY_PATH="$PWD/tools/cuda-proxy${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
cc -O2 tools/dxg-proxy/cuda_probe.c -ldl -o /tmp/cuda-probe
sudo env REMU_CUDA_LIBRARY="$PWD/tools/cuda-proxy/libcuda.so.1" /tmp/cuda-probe
```

게스트에서는 `/dev/dxg`를 열 수 있어야 한다.

## 로컬 공유 메모리 전송

게스트 라이브러리는 일반 RAM에 32 MiB 데이터 버퍼 및 64 KiB 제어 버퍼를 할당하고, 커널 모듈은 기존 DXG와 같은 방식으로 해당 RAM 페이지를 고정하여 GPA 목록을 전달한다. REMu는 GPA가 유효한 RAM 페이지인지 검증한 뒤 게스트 RAM memfd와 파일 내 페이지 오프셋을 비공개 Unix socketpair로 로컬 CUDA 워커에 전달한다. 워커는 페이지를 연속 가상 주소 공간에 매핑하므로 양측에서 동일한 캐시 가능한 RAM을 사용할 수 있다.

- CPU↔GPU 복사에서 게스트 라이브러리는 공유 버퍼에 데이터를 복사하고 작은 제어 메시지로 전송을 요청한다. CUDA 워커는 동일한 물리 페이지를 매핑한 버퍼에서 네이티브 CUDA 복사를 실행한다. 최대 32 MiB까지 요청 하나로 전송하고, 더 큰 요청은 해당 크기로 나눈다.
- 워커는 CUDA 컨텍스트 생성 시 공유 버퍼의 호스트 메모리 등록을 시도하며, 네이티브 드라이버가 등록을 지원하지 않는 환경에서는 pageable 버퍼로 동작한다.
- 함수별 커널 인자 오프셋과 크기는 첫 사용 시 조회하고 이후 런치에서 캐싱한다. 모듈 또는 컨텍스트를 해제하면 관련 캐시를 비운다.
- GPU 워커는 해당 VM의 호스트에서 직접 실행되며, 로컬 프로세스 사이의 파일 디스크립터 및 공유 메모리를 사용한다.
- `cuLaunchKernel` 및 `cuCtxSynchronize` 요청이 이어질 때는 최대 500 µs의 짧은 준비 기간동안 워커가 공유 제어 영역에서 다음 요청을 받는다. 게스트는 원자적 상태 변경으로 요청을 제출하고 완료 번호에서 결과를 확인한다. 준비 기간이 만료되면 일반 VirtIO 요청으로 전환하며, 제출된 GPU 작업이 오래 걸릴 때는 대기 전용 VirtIO 요청으로 완료를 확인한다. GPU 작업을 중복 제출하지 않는다.

## ARM64 및 Jetson Nano 고려 사항

ARM64 KVM은 `--dxg-proxy` 설정으로 VirtIO-MMIO GPU 장치를 추가하고 공유 memfd RAM과 VM별 로컬 CUDA 워커를 사용한다. Jetson Nano의 Tegra GPU에 접근할 수 있는 호스트에서 다음 환경을 설정한다. 게스트는 ARM64 Linux와 실행 커널에 맞는 `remu_dxg.ko` 모듈이 필요하다.

```sh
make -C tools/cuda-proxy
export REMU_EXPERIMENTAL_DXG_PROXY=1
export REMU_CUDA_DRIVER=/usr/lib/aarch64-linux-gnu/tegra/libcuda.so.1
export REMU_CUDA_PROXY_WORKER="$PWD/tools/cuda-proxy/remu-cuda-worker"
```

JetPack 4.6 계열의 CUDA 10.2 환경은 packed 커널 인자 API를 제공하므로 `cuFuncGetParamInfo`가 없는 경우에도 packed 버퍼를 이용한 커널 실행 경로를 사용할 수 있다. [JetPack 4.6.6](https://developer.nvidia.com/jetpack-sdk-466), [CUDA 10.2 Execution Control](https://docs.nvidia.com/cuda/archive/10.2/cuda-driver-api/group__CUDA__EXEC.html).

CUDA 10.2처럼 `cuFuncGetParamInfo`를 제공하지 않는 환경에선 `cuLaunchKernel`의 `extra` 인자로 CUDA packed parameter buffer를 제출한다.

```sh
sudo env REMU_CUDA_LIBRARY="$PWD/tools/cuda-proxy/libcuda.so.1" \
  REMU_CUDA_PACKED_ARGS=1 /tmp/cuda-probe
```

ARM64 워커와 라이브러리는 네이티브 컴파일을 사용하거나 대상 Linux sysroot를 갖춘 `aarch64-linux-gnu-gcc`로 `make CC=aarch64-linux-gnu-gcc`를 실행한다. ARM64 CUDA VM에서는 메모리 스냅샷 및 WDDM VRAM 예약·제한을 사용할 수 없다. Jetson Nano에서는 CUDA 10.2 Runtime/cuBLAS 호환 빌드로 표준 CUDA PyTorch를 실행하거나 기본 Driver API로 `torch.ops.remu_cuda.mm` 연산을 사용할 수 있다.

### Jetson Nano 검증

게스트 커널 및 헤더의 버전이 일치해야 하며 `virtio_mmio`, `virtio_blk`, `crc32c_generic`, `ext4` 모듈을 포함하는 initramfs를 사용할 수 있다. Jetson Nano에서 다음 명령으로 두 512 MiB VM의 PTX 커널, 768 KiB 및 40 MiB 전송, 컨텍스트 동시 사용과 워커 회수를 검증한다.

```sh
sudo python3 tools/cuda-proxy/test-vm.py \
  --kernel /fixtures/vmlinuz --module-file /fixtures/remu_dxg.ko \
  --guest-initrd /fixtures/initramfs.cpio.gz --busybox /bin/busybox \
  --remud "$PWD/target/release/remud" \
  --driver /usr/lib/aarch64-linux-gnu/tegra/libcuda.so.1 \
  --packed-only --memory-mib 512
```

PyTorch 시험에는 ARM64 Python과 PyTorch가 설치된 ext4 RAW 이미지가 필요하다. 이미지에는 `/usr/lib/wsl`, `/dev`, `/proc`, `/sys`, `/tmp` 디렉터리를 준비한다. 위 명령에서 메모리 설정을 1536 MiB로 변경하고 PyTorch 시험 옵션을 추가한다.

```sh
--pytorch-disk /fixtures/torch.raw --pytorch-python /usr/bin/python3 \
--custom-only --memory-mib 1536
```

Jetson Nano 실기기에서 JetPack 4.6 (L4T R32.7.1), CUDA 10.2, NVIDIA Tegra X1, 게스트 Alpine Linux 6.12.123-0-virt로 검증했다. 2 vCPU/512 MiB VM 두 대의 packed PTX 실행, 768 KiB 및 40 MiB GPU 전송, 동시 컨텍스트 유지와 워커 회수가 통과했다. Jetson에서는 공유 스테이징 메모리가 pageable 모드로 동작했다.

2 vCPU/1536 MiB ARM64 VM에서 Python 3.12 및 PyTorch 2.5.1 CPU 빌드의 `torch.ops.remu_cuda.mm` 사용자 정의 연산을 실행했다. 256×256과 1024×1024 FP32 행렬 곱의 직접 PTX 실행 및 동기화 시간은 각각 28.882 ms와 292.101 ms였으며 두 결과 모두 CPU `torch.mm`과 비교 검증을 통과했다. VM 종료 후 CUDA 워커도 회수되었다.

### Jetson CUDA 10.2 표준 PyTorch

Jetson의 CUDA 10.2 헤더로 호스트 워커와 게스트 라이브러리를 빌드한다. SDK 계열을 바꿀 때에는 이전 빌드 결과를 정리한다.

```sh
make -C tools/cuda-proxy clean
make -C tools/cuda-proxy compat CUDA_INCLUDE=/usr/local/cuda-10.2/include
export REMU_EXPERIMENTAL_DXG_PROXY=1
export REMU_CUDA_PROXY_WORKER="$PWD/tools/cuda-proxy/remu-cuda-worker-compat"
export REMU_CUDA_DRIVER=/usr/lib/aarch64-linux-gnu/tegra/libcuda.so.1
export REMU_CUDART_LIBRARY=/usr/local/cuda-10.2/lib64/libcudart.so.10.2
export REMU_CUBLAS_LIBRARY=/usr/local/cuda-10.2/lib64/libcublas.so.10
```

게스트 ext4 RAW 이미지에는 Ubuntu 18.04 ARM64, Python 3.6, CUDA 10.2 의존 라이브러리 및 [NVIDIA JetPack 4용 CUDA PyTorch 1.10.0 휠](https://forums.developer.nvidia.com/t/pytorch-for-jetson/72048)을 준비한다. `cuobjdump`는 CUDA 10.2 SDK에서 게스트의 `/usr/local/cuda/bin/cuobjdump`로 복사한다. 다른 위치를 사용하는 경우 게스트의 `REMU_CUOBJDUMP` 환경 변수에 절대 경로를 지정한다.

호환 계층은 `libcudart.so.10.2`와 `libcublas.so.10` 심볼 버전을 제공하며, `cuFuncGetParamInfo`가 없는 경우 게스트의 `cuobjdump`로 fatbin에 포함된 GPU 아키텍처별 커널 인자의 ordinal, offset, size를 조회한다. 함수별 인자 배치를 캐시하고 packed CUDA Driver API 호출로 전달한다. CUDA 10.2의 일반 디바이스 메모리 할당, 스트림 및 이벤트, FP32 cuBLAS GEMM에 기존 VM별 워커와 공유 RAM 전송을 사용한다.

```sh
sudo python3 tools/cuda-proxy/test-vm.py \
  --kernel /fixtures/vmlinuz --module-file /fixtures/remu_dxg.ko \
  --guest-initrd /fixtures/initramfs.cpio.gz --busybox /bin/busybox \
  --remud "$PWD/target/release/remud" \
  --driver /usr/lib/aarch64-linux-gnu/tegra/libcuda.so.1 \
  --cuda-sdk /usr/local/cuda-10.2 --pytorch-disk /fixtures/torch10.raw \
  --pytorch-python /usr/bin/python3.6 --memory-mib 2048 \
  --require-native-pytorch --native-only --native-ops
```

Jetson Nano Tegra X1 실기기에서 2 vCPU/2048 MiB ARM64 Linux 6.12.123 VM, CUDA 10.2, PyTorch 1.10.0 (CUDA 빌드)로 `torch.cuda.is_available()`, GPU 장치 1개 조회, 1024×1024 FP32 행렬 곱, GPU 텐서 초기화와 덧셈, 동기화, CPU 결과 비교 및 VM 종료 후 워커 회수를 검증했다. 기본 스트림과 별도 `torch.cuda.Stream`에서 256×256 행렬 연산을 수행했고 `torch.cuda.Event` 기록, 동기화 및 경과 시간 조회도 통과했다. 최종 시험에서 `PYTORCH_NATIVE_EXIT=0`, 이벤트 구간 5.559 ms를 확인했으며 CUDA 13 호환 라이브러리도 빌드 검증을 통과했다.

## 프로토콜

기존 DXG VirtIO 큐는 16바이트 헤더와 최대 256 KiB의 요청·응답 버퍼를 전달한다. CUDA API 프록시의 헤더는 D3DKMT와 같은 형태이며 버전은 4이다.

| 오프셋 | 필드 |
| --- | --- |
| 0 | CUDA 작업 번호 (u32) |
| 4 | 본문 바이트 수 (u32) |
| 8 | CUDA 결과 코드 또는 음수 전송 오류 (i32) |
| 12 | 프로토콜 버전 (u32) |

메모리 전송용 요청 본문에는 디바이스 포인터와 크기(각 u64)를 넣는다. 호스트 데이터는 공유 버퍼에 위치한다. 모듈과 커널 핸들은 세션별 정수 식별자를 사용하며, CUDA 디바이스 포인터는 64비트 GPU 주소로 전달한다. GPU 워커 호출이 실패하면 해당 세션을 실패 상태로 유지하고 워커를 회수한다. 장치 닫기 또는 VM 종료 시 CUDA 자원을 회수하고, 게스트 커널 모듈은 워커 회수 응답을 받은 후 공유 페이지 고정을 해제한다.

## 지원 범위

- 장치 수, 장치 이름, 드라이버 버전, 장치 속성 및 메모리 용량 조회
- 단일 GPU primary context 관리 및 동기화
- 디바이스 메모리 할당과 해제, HtoD/DtoH/DtoD 전송, D32 memset
- 텍스트 PTX 모듈 로딩과 해제, 함수 조회, 기본 스트림 CUDA 커널 실행
- CUDA 드라이버에서 `cuFuncGetParamInfo`가 제공될 때 `kernelParams` 인자 자동 패킹 및 함수별 캐싱, 구형 드라이버에서는 `extra` 인자 버퍼 지원
- VM별 로컬 GPU 워커, 32 MiB 데이터 스테이징 및 커널 호출·동기화용 공유 제어 메모리
- 지원 Driver API 부분집합의 `cuGetProcAddress` 함수 조회 및 초기화 전 드라이버 버전 조회

선택적으로 CUDA 13 또는 CUDA 10.2 SDK 기반 Runtime/Driver 호환 라이브러리를 빌드할 수 있다. 이 경로에서는 PyTorch의 장치 조회, primary context, 스트림·이벤트, CUDA fatbin 로딩 및 커널 실행, FP32 cuBLAS 및 cuBLASLt 행렬 곱을 지원한다. CUDA 13 빌드는 GPU 가상 메모리 API도 제공한다. 별도 cuDNN 8/9 호환 빌드는 legacy 컨볼루션, cuDNN backend Graph API, BatchNorm 학습·추론 및 ResNet 학습을 지원한다. CUDA Graph, IPC 메모리 공유, NCCL, fused BatchNorm activation 등 다른 cuDNN 연산 및 컨테이너 VM CUDA 런타임 자동 구성은 추가 구현 대상이다. 기존 DXG 방식의 GPU-P 기능은 [WSL GPU-P 문서](gpu-p-wsl.md)를 참고한다.

## cuDNN CNN 학습

CUDA SDK와 같은 호스트 환경에서 동작하는 cuDNN SDK 헤더 및 공유 라이브러리를 준비한다. 게스트에 설치한 PyTorch의 CUDA 및 cuDNN ABI 계열과 일치시킨다. 아래 빌드는 기존 CUDA Runtime/cuBLAS 호환 기능과 cuDNN 컨볼루션 RPC를 함께 제공한다. cuDNN 8과 9에 각각 올바른 심볼 버전을 사용한다.

```sh
make -C tools/cuda-proxy cudnn \
  CUDA_INCLUDE=/path/to/cuda/include CUDNN_INCLUDE=/path/to/cudnn/include
export REMU_CUDA_PROXY_WORKER="$PWD/tools/cuda-proxy/remu-cuda-worker-cudnn"
export REMU_CUDNN_LIBRARY=/path/to/cudnn/lib/libcudnn.so.9
export LD_LIBRARY_PATH=/path/to/cudnn/lib:/path/to/cuda/lib64${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}
```

Jetson에서는 `libcudnn.so.8`과 CUDA 10.2를 사용한다. 기존 `REMU_CUDA_DRIVER`, `REMU_CUDART_LIBRARY`, `REMU_CUBLAS_LIBRARY` 설정도 필요하다. 게스트의 `libcuda.so.1`에는 `libcuda-compat.so.1`을 사용하고, `libremu-cuda-cudnn-compat.so`를 `LD_PRELOAD`로 지정한다. Legacy API 경로를 별도로 시험할 때는 `TORCH_CUDNN_V8_API_DISABLED=1`을 지정한다. ResNet 시험은 PyTorch의 기본 cuDNN 선택 경로를 사용한다.

cuDNN 핸들, 텐서·필터·컨볼루션 디스크립터는 VM별 워커에서 관리한다. 게스트에는 세션별 식별자만 전달하며, 알고리즘과 작업 메모리 크기 조회, 스트림 연결, 컨볼루션 순전파, 입력 및 필터 역전파, bias 연산에 호스트 cuDNN을 사용한다. CPU 스칼라 조회에 필요한 page-locked 게스트 메모리는 `cudaHostAlloc`과 `cudaFreeHost`로 관리하고 CPU↔GPU 복사는 공유 스테이징으로 동기 전송한다. CUDA VM 스냅샷은 cuDNN 객체 상태가 생성된 세션에서 지원하지 않는다.

앞의 PyTorch VM 시험 명령에 cuDNN의 `include/` 및 `lib/`를 포함한 경로를 지정하고 다음 옵션을 추가하면 `tests/gpu_pytorch_cnn.py`를 실행한다. 2개의 Conv2d 레이어와 ReLU로 구성한 CNN에 두 번의 SGD 학습을 적용한다. GPU 순전파 출력, 손실, 입력과 파라미터의 gradient, 업데이트된 가중치를 CPU 결과와 비교하고, 호스트 워커 로그에서 cuDNN 순전파와 두 종류의 역전파 성공 여부를 검사한다.

```sh
--cudnn-sdk /path/to/cudnn-sdk --cnn-training --require-native-pytorch --native-only
```

실기 검증은 다음 두 환경에서 완료했다. 두 장비 모두 SGD 단계의 손실이 1.053520 및 1.046429였으며 CPU/GPU 출력, 입력 gradient, 파라미터 gradient 및 갱신된 가중치가 일치했다. 세 종류의 호스트 cuDNN 컨볼루션 호출과 VM 종료 후 워커 회수를 확인했고 `PYTORCH_CNN_EXIT=0`으로 종료했다.

| 호스트 GPU | 게스트 VM | CUDA/cuDNN | CUDA PyTorch |
| --- | --- | --- | --- |
| RTX 4060 Laptop GPU (WSL2) | x86-64, 2 vCPU, 4096 MiB | 13.2 / 9.24.0 | 2.14.0+cu132 |
| Tegra X1 (Jetson Nano) | ARM64, 2 vCPU, 2048 MiB | 10.2 / 8.2.1 | 1.10.0 |

### cuDNN Graph API 및 ResNet 학습

Backend 디스크립터 생성·초기화·속성 설정 및 조회·finalize·execute·해제를 워커에서 실행한다. 핸들 및 중첩 디스크립터 배열은 VM별 식별자로 변환하고 variant pack에는 GPU 데이터 및 작업 메모리 주소를 사용한다. 4096바이트 이하의 속성 배열을 전달하며, 호스트 포인터와 임의의 콜백을 전달하는 속성은 지원하지 않는다.

BatchNorm은 legacy 및 Ex 순전파 학습, 역전파, 추론, 디스크립터 파생, workspace 및 reserve space 크기 조회를 지원한다. Ex API는 `CUDNN_BATCHNORM_OPS_BN`을 사용하며, 별도 activation이나 add-activation 융합 연산은 추가 구현 대상이다.

CNN 시험의 `--cnn-training` 대신 `--resnet-training`을 지정한다. `tests/gpu_pytorch_resnet.py`는 작은 이미지용 ResNet-18의 8개 residual block(초기 채널 8, 단계별 8/16/32/64), Conv2d, BatchNorm2d, ReLU, 평균 풀링 및 선형 분류기를 사용한다. 분류기는 기존 cuBLAS GEMM과 bias 덧셈으로 실행한다. 2×3×16×16 입력과 10개 클래스에 대해 SGD 두 단계의 출력, CrossEntropy 손실, gradient, 가중치 및 BatchNorm running statistics를 CPU와 비교하고 eval 추론까지 검증한다. 이후 `tests/gpu_pytorch_cudnn_graph.py`에서 PyTorch CUDA 텐서로 별도 backend convolution graph를 구성하고 GPU 출력과 CPU 결과를 비교한다.

```sh
--cudnn-sdk /path/to/cudnn-sdk --resnet-training --require-native-pytorch --native-only
```

| 호스트 GPU | CUDA / cuDNN / PyTorch | ResNet 학습 및 BatchNorm | Backend graph | SGD 손실 (1단계 → 2단계) |
| --- | --- | --- | --- | --- |
| RTX 4060 Laptop GPU (x86-64 WSL2 KVM) | 13.2 / 9.24.0 / 2.14.0+cu132 | PASS | PASS | 2.277527 → 1.633544 |
| Jetson Nano Tegra X1 (ARM64 KVM) | 10.2 / 8.2.1 / 1.10.0 | PASS | PASS | 2.277527 → 1.633544 |

두 환경 모두 `PYTORCH_RESNET_EXIT=0`, `PYTORCH_GRAPH_EXIT=0` 및 VM 종료 후 워커 회수를 확인했다. PC의 ResNet 컨볼루션은 PyTorch가 생성한 cuDNN backend graph로 실행되었으며, Jetson의 PyTorch 1.10.0은 legacy 컨볼루션을 사용했다. 두 장비에서 별도 backend graph 실행 및 BatchNorm 학습·역전파·추론의 호스트 워커 로그도 확인했다.

### cuBLASLt 및 표준 ResNet-18 학습

`compat` 및 `cudnn` 빌드는 CUDA 10.2의 `libcublasLt.so.10` 또는 CUDA 13의 `libcublasLt.so.13` ABI를 제공한다. 워커는 `REMU_CUBLASLT_LIBRARY` 값으로 지정한 네이티브 라이브러리를 로드하며, 지정하지 않으면 빌드에 사용한 CUDA SDK 계열의 라이브러리 이름을 사용한다. 호스트와 게스트에는 동일한 CUDA ABI 계열을 사용하고 라이브러리 의존성은 `LD_LIBRARY_PATH`에서 조회할 수 있도록 구성한다.

cuBLASLt 핸들, 행렬 layout, matmul 디스크립터와 preference의 생성·해제 및 속성 조회·설정은 VM별 워커에서 실행한다. Heuristic 검색, 알고리즘 ID 조회·초기화·검증·구성, capability 조회를 지원한다. 알고리즘 값은 동일 cuBLAS 버전의 직렬화 가능한 구조체로 전달한다. Matmul은 기존 컨텍스트의 GPU 주소와 스트림을 사용하고 CPU 및 GPU 스칼라 포인터 모드를 지원한다. PyTorch가 cuBLAS 핸들을 cuBLASLt 핸들로 사용하는 경로도 전달한다. cuBLASLt 객체를 사용한 세션의 전체 CUDA 스냅샷은 지원하지 않는다.

호스트 cuBLASLt와 GPU가 지원하는 알고리즘 및 epilogue를 사용한다. Tegra X1의 CUDA 10.2 네이티브 라이브러리는 FP32 in-place GEMM을 지원하며, 분리된 C·D 버퍼와 fused bias epilogue는 자체적으로 `CUBLAS_STATUS_NOT_SUPPORTED`를 반환한다. 아래 fused bias 호환 경로는 CUDA 10.2에서 이 연산을 제공한다.

PyTorch VM 시험에서 다음 옵션을 지정하면 표준 ImageNet ResNet-18 구조를 사용한다. 7×7 stride-2 convolution, max pooling, 단계별 64/128/256/512 채널, 8개 residual block, 1,000개 출력의 `nn.Linear`를 포함하며 학습 파라미터 수는 11,689,512개다.

```sh
--cudnn-sdk /path/to/cudnn-sdk --standard-resnet-training --require-native-pytorch --native-only
```

2×3×64×64 합성 입력으로 SGD 두 단계를 수행한다. 각 단계의 CPU 참조 모델은 GPU 모델과 같은 시작 가중치 및 BatchNorm 통계에서 출력, 손실, 모든 gradient와 갱신 가중치를 비교한다. GPU 모델은 학습 상태를 연속 유지하며 마지막에 eval 추론을 검증한다. 별도로 cuDNN backend convolution graph와 `tests/gpu_pytorch_blaslt.py`의 네이티브 Lt heuristic, 알고리즘 구성·조회 및 GEMM 출력 검증을 실행한다. PC에서는 ResNet 분류기 실행 중 호스트 cuBLASLt matmul 호출도 검사하며, Jetson의 PyTorch 1.10.0 분류기는 일반 cuBLAS를 사용한다.

| 호스트 GPU / VM 메모리 | CUDA / cuDNN / cuBLASLt / PyTorch | 표준 ResNet-18 | cuBLASLt GEMM | SGD 손실 (1단계 → 2단계) |
| --- | --- | --- | --- | --- |
| RTX 4060 Laptop GPU (x86-64 WSL2 KVM) / 4096 MiB | 13.2 / 9.24.0 / 13.4.0 / 2.14.0+cu132 | PASS | PASS (fused bias) | 7.225386 → 4.226668 |
| Jetson Nano Tegra X1 (ARM64 KVM) / 2048 MiB | 10.2 / 8.2.1 / 10.2.3 / 1.10.0 | PASS | PASS (in-place) | 7.225385 → 4.226668 |

두 환경에서 `PYTORCH_NATIVE_EXIT=0`, `PYTORCH_RESNET_EXIT=0`, `PYTORCH_GRAPH_EXIT=0`, `PYTORCH_BLASLT_EXIT=0` 및 네이티브 GPU 워커의 cuBLASLt matmul 완료와 VM 종료 후 워커 회수를 확인했다.

### cuBLASLt fused bias epilogue 및 Transformer 학습

CUDA 13에서는 `CUBLASLT_EPILOGUE_BIAS`를 네이티브 cuBLASLt matmul로 실행한다. CUDA 10.2에서는 BIAS 디스크립터로 요청된 FP32 연산의 heuristic 검색과 알고리즘 검증에 임시 plain-GEMM 디스크립터를 사용한다. 실제 GPU 연산은 `D = alpha * op(A) * op(B) + beta * C + bias`를 계산한다. C·D가 분리되어 있고 beta가 0이 아니면 GPU에서 C를 D에 복사하고, in-place cuBLASLt GEMM과 행별 bias broadcast 커널을 같은 스트림에서 실행한다. GPU 스칼라 포인터 모드에서도 같은 스트림 순서를 사용한다. 원본 디스크립터와 preference 속성은 유지한다.

CUDA 10.2의 이 호환 경로는 FP32 compute/scale 및 column-major FP32 C·D, 단일 행렬, transpose가 없는 C, full fill mode를 지원한다. 그 밖의 데이터 타입, batched Lt bias와 다른 epilogue는 호스트 cuBLASLt의 지원 범위를 따르며 추가 호환 구현이 필요할 수 있다. Attention에 필요한 `cublasSgemmStridedBatched`와 `cublasGemmStridedBatchedEx`도 기존 세션별 cuBLAS 핸들 및 GPU 스트림으로 전달한다.

```sh
--cuda-sdk /path/to/cuda-sdk --transformer-training --require-native-pytorch --native-only
```

`tests/gpu_pytorch_transformer.py`는 표준 `nn.TransformerEncoder` 2개 레이어, hidden dimension 32, attention head 4개, feed-forward dimension 64, 16개 출력의 분류기를 구성한다. Batch 2, sequence length 8의 합성 입력으로 기본 PyTorch 모델과 feed-forward 및 분류기에 cuBLASLt bias projection을 직접 연결한 모델을 각각 SGD 두 단계 학습한다. 현대 PyTorch는 math SDPA backend를 사용하며 CUDA 10.2의 PyTorch 1.10은 기존 multi-head attention 경로를 사용한다. 각 모델의 출력, 손실, 입력 및 파라미터 gradient와 갱신 가중치를 CPU 참조 모델과 비교한다. 추가로 `tests/gpu_pytorch_blaslt.py`에서 별도 CUDA 스트림, non-zero alpha·beta, 분리된 C·D 버퍼의 bias GEMM 및 C 보존을 확인한다.

| 호스트 GPU / VM 메모리 | CUDA / cuBLASLt / PyTorch | 기본 Transformer SGD 손실 | Lt bias projection SGD 손실 | 별도 bias GEMM |
| --- | --- | --- | --- | --- |
| RTX 4060 Laptop GPU / 4096 MiB | 13.2 / 13.4.0 / 2.14.0+cu132 | 2.881996 → 2.851316 (PASS) | 2.863585 → 2.829422 (PASS) | PASS |
| Jetson Nano Tegra X1 / 2048 MiB | 10.2 / 10.2.3 / 1.10.0 | 2.881996 → 2.851316 (PASS) | 2.863585 → 2.829422 (PASS) | PASS |

두 VM에서 `PYTORCH_NATIVE_EXIT=0`, `PYTORCH_TRANSFORMER_EXIT=0`, `PYTORCH_BLASLT_EXIT=0` 및 GPU 워커 회수를 확인했다. 호스트 워커는 Transformer 학습과 별도 GEMM 시험에서 PC의 네이티브 bias epilogue 또는 Jetson의 bias 호환 커널 실행 완료를 기록했다. 같은 최종 빌드에서 표준 ResNet-18 및 cuDNN Graph 회귀 시험도 통과했다.

## node-b 실기 검증

WSL2의 node-b에서 별도의 테스트용 remud 노드와 RTX 4060 Laptop GPU (8,188 MiB)를 사용한다. 게스트 커널은 Ubuntu 6.8.0-155-generic이다. 재현 테스트는 실행 중인 운영 remud와 별개의 노드 및 임시 디렉터리를 사용하며, 두 VM의 CUDA 컨텍스트 동시 유지, 데이터 전송, PTX 커널 실행, 공유 버퍼 크기를 초과하는 전송, 모듈·컨텍스트와 워커 회수를 검증한다.

```sh
python3 tools/cuda-proxy/test-vm.py \
  --kernel /path/to/vmlinuz-6.8.0-155-generic \
  --headers /usr/src/linux-headers-6.8.0-155-generic \
  --busybox /path/to/static-busybox \
  --remud "$PWD/target/debug/remud" \
  --driver /usr/lib/wsl/lib/libcuda.so.1
```

`--busybox`에는 정적 링크된 BusyBox를 지정한다. 테스트 출력에서 VM 콘솔 로그와 워커 로그가 기록된 임시 디렉터리를 확인할 수 있다.

최적화 후 DXG 및 CUDA Proxy의 실제 성능은 [node-b 실측 결과](../benchmarks/cuda-proxy-local-optimized-20261221.md)에 정리했다.

반복적인 커널 호출 및 동기화의 최적화 결과와 PyTorch 시험은 [버전 4 실측 결과](../benchmarks/cuda-proxy-sync-optimized-20261221.md)에 기록했다.

### PyTorch 시험

CUDA PyTorch와 Python 3.14가 준비된 ext4 RAW 테스트 이미지를 사용한다. CUDA 13 SDK 헤더와 호스트에서 실행 가능한 `libcudart.so.13`, `libcublas.so.13` 및 해당 라이브러리의 의존성이 필요하다. SDK와 라이브러리는 같은 CUDA 계열을 사용한다.

```sh
make -C tools/cuda-proxy compat CUDA_INCLUDE=/path/to/cuda-sdk/include
export REMU_CUDA_PROXY_WORKER="$PWD/tools/cuda-proxy/remu-cuda-worker-compat"
export REMU_CUDART_LIBRARY=/path/to/cuda-sdk/lib/libcudart.so.13
export REMU_CUBLAS_LIBRARY=/path/to/cuda-sdk/lib/libcublas.so.13
export REMU_CUDA_DRIVER=/usr/lib/wsl/lib/libcuda.so.1
```

게스트에는 `libcuda-compat.so.1`을 `libcuda.so.1` 이름으로 설치하고 같은 디렉터리에 `libremu-cuda-compat.so`를 설치한다. 기존 CUDA PyTorch 설치에서 그 디렉터리를 `LD_LIBRARY_PATH`에 추가하고 `LD_PRELOAD`로 `libremu-cuda-compat.so`를 지정한다. GPU 연산과 cuBLAS 호출은 VM별 호스트 워커에서 실제 GPU를 사용한다.

위 VM 시험 명령에 `--pytorch-disk /path/to/torch.raw --cuda-sdk /path/to/cuda-sdk --require-native-pytorch --native-only --native-ops`를 추가하면 표준 `torch.cuda`의 1024×1024 행렬 곱과 GPU 텐서 초기화, 덧셈, 행렬 곱을 검증한다. 원본 RAW 이미지는 임시 복제본으로 실행한다. `--native-only`를 생략하면 기존 `torch.ops.remu_cuda.mm` 사용자 정의 연산도 시험한다.

node-b의 WSL2 VM에서 PyTorch 2.14.0+cu132로 표준 CUDA 텐서 연산이 통과했다. [실측 결과](../benchmarks/cuda-proxy-native-pytorch-20261221.md)를 참고한다. 기본 Driver API 빌드는 CUDA 13 SDK와 독립적으로 유지되며 Jetson Nano에서도 위 packed 인자 CUDA Driver API 경로를 사용한다.

### 실행 중 CUDA 세션의 VRAM 스냅샷

`libcuda.so.1`의 REMu 확장 API `remu_cuda_snapshot_save(path)`와 `remu_cuda_snapshot_restore(path)`를 사용한다. 두 함수의 선언은 [snapshot.h](../tools/cuda-proxy/snapshot.h)에 있고 CUDA Driver API 결과 코드(성공은 0)를 반환한다. 호출하는 스레드의 CUDA primary context가 활성화되어 있어야 한다.

```python
import ctypes
import torch

driver = ctypes.CDLL("libcuda.so.1")
for name in ("remu_cuda_snapshot_save", "remu_cuda_snapshot_restore"):
    function = getattr(driver, name)
    function.argtypes = [ctypes.c_char_p]
    function.restype = ctypes.c_int

x = torch.ones((1024, 1024), device="cuda")
torch.cuda.synchronize()
assert driver.remu_cuda_snapshot_save(b"/tmp/vram.snapshot") == 0
x.zero_()
assert driver.remu_cuda_snapshot_restore(b"/tmp/vram.snapshot") == 0
torch.testing.assert_close(x.cpu(), torch.ones((1024, 1024)))
```

스냅샷은 게스트에서 지정한 파일에 저장된다. 프록시는 호출을 직렬화하고 제출된 GPU 작업을 모두 동기화한 후, 워커가 추적하는 `cuMemAlloc` 할당의 ID·GPU 주소·크기·전체 데이터를 32 MiB 공유 스테이징 단위로 저장한다. 임시 파일의 기록 및 동기화가 성공하면 최종 파일명으로 원자적으로 교체한다. 복원은 세션 토큰, 메모리 할당 내역, 파일 길이 및 데이터 체크섬을 검증한 뒤 기존 GPU 주소로 데이터를 복사한다. 전송 중 복원에 실패하면 성공적인 재복원이나 컨텍스트 해제까지 CUDA 호출을 차단한다.

이 API는 **동일한 CUDA 워커와 프로세스가 실행 중인 상태에서 VRAM 내용을 되돌리는 기능**이다. 모듈, 스트림 및 cuBLAS 객체와 GPU 주소를 그대로 유지한다. 저장 이후 GPU 할당·해제 이력이 바뀌면 복원을 거부하므로, PyTorch는 필요한 연산과 작업 공간을 사전에 준비하고 동일한 텐서로 연산해야 한다. 워커를 종료하는 복원에는 아래의 전체 VM 스냅샷 경로를 사용한다.

스냅샷 기본 메커니즘은 CUDA VMM과 NVIDIA Checkpoint API에 의존하지 않는다. Jetson Nano에서도 사용할 수 있는 기존 Driver API 메모리 전송을 기반으로 설계했으며, 실기 검증은 WSL2에서만 수행했다.

PyTorch VM 시험 명령에 `--vram-snapshot`을 추가한다. 스냅샷 생성, GPU 텐서 변경, 파일 무결성 및 할당 내역 오류 검증, 동일 GPU 주소 복원과 행렬 곱 재개를 시험한다. `--pytorch-disk` 및 `--cuda-sdk` 없이 `--vram-snapshot`을 지정하면 기본 Driver API 경로에서 두 VM의 40 MiB 단일 할당을 저장 및 복원하는 시험을 실행한다. [VRAM 스냅샷 실측 결과](../benchmarks/cuda-proxy-vram-snapshot-20261221.md)를 참고한다.

### 종료 후 전체 VM CUDA 스냅샷 복원

CUDA VMM을 지원하는 호스트에서 Runtime 호환 워커를 지정하고 다음 환경 변수를 설정해 REMu 노드를 실행한다.

```sh
export REMU_CUDA_PROXY_WORKER="$PWD/tools/cuda-proxy/remu-cuda-worker-compat"
export REMU_CUDA_COLD_SNAPSHOT=1
```

이 모드에서 프록시의 `cuMemAlloc`은 `cuMemAddressReserve`, `cuMemCreate`, `cuMemMap`으로 주소와 VRAM을 분리하여 관리한다. 기존 GPU 주소를 확보할 수 없는 복원은 실패한다. 노드는 VM vCPU들을 정지하고 CUDA 컨텍스트를 동기화한 후 장치 PCI/VirtIO 큐 상태, 공유 스테이징 페이지 정보, 성공한 CUDA 객체 생성 및 설정 호출 기록, GPU 할당 정보와 데이터를 `cuda.raw`에 저장한다. 기존 RAM, 디스크 및 KVM CPU 상태는 일반 전체 VM 스냅샷과 함께 저장된다.

복원 시 새 공유 RAM을 구성하고, 새 CUDA 워커에서 객체 생성 기록을 재실행하여 컨텍스트, 모듈 및 함수, 스트림, 이벤트, cuBLAS 핸들과 설정을 동일 프록시 식별자로 재생성한다. VRAM을 기존 GPU 가상 주소에 매핑·복사하고 장치 상태를 복원한 다음 vCPU를 실행한다. GPU 명령이 완료된 상태를 저장하며 CUDA 이벤트의 과거 타임스탬프, 임의 GPU 내부 상태 및 지원 범위 밖의 CUDA 객체는 재현하지 않는다. 직접 CUDA VMM 할당을 사용하는 애플리케이션은 이 스냅샷에서 제외한다. 전체 스냅샷만 지원하며 GPU 메모리 증분 스냅샷은 지원하지 않는다.

위 PyTorch VM 시험 명령에 `--cold-snapshot`을 추가하면 PyTorch가 GPU 텐서와 cuBLAS, 별도 스트림/이벤트를 보유한 시점에 전체 스냅샷을 만들고, 원본 VM 및 GPU 워커를 종료한다. 새 워커로 VM을 복원한 후 동일 PyTorch 프로세스에서 GPU 주소와 기존 데이터, 행렬 곱과 원소별 연산을 재검증한다. 기존 CUDA 10.x 기반 워커의 실행 중 VRAM 스냅샷 방식도 유지한다.

node-b WSL2에서 VM 종료 이후 새 CUDA 워커로 PyTorch CUDA 연산을 재개하는 시험을 통과했다. [전체 VM 스냅샷 검증 기록](../benchmarks/cuda-proxy-cold-snapshot-20261221.md)을 참고한다. Python과 CUDA PyTorch가 준비된 ext4 이미지가 없으면 `tools/cuda-proxy/prepare-pytorch-test.py --directory /var/tmp/remu-pytorch-fixture`를 Linux 호스트에서 실행해 격리된 시험 이미지를 구성하고, 출력된 Python 경로를 `--pytorch-python`에 지정한다.

동일한 스냅샷 상태에서 두 VM을 동시에 복원하고 GPU 가상 주소 공간의 격리를 검증하려면 시험 명령에 `--cold-snapshot --cold-clones 2`를 지정한다. 동일한 RAM·디스크·CUDA 이미지를 사용하는 두 시험 VM은 독립 RAW 디스크와 CUDA 워커를 가진다. 두 VM 모두 같은 GPU 가상 주소에 서로 다른 값을 쓰고, 동기화 배리어 이후 각자 값을 확인한 뒤 PyTorch 행렬 곱을 실행한다. 이 시험도 node-b에서 통과했다.

#### CUDA 스냅샷 복제

전체 CUDA 스냅샷이 저장되어 있고 `cuda_memory_clone_available`이 참인 항목은 관리 UI의 스냅샷 화면에서 **CUDA 상태로 VM 복제**를 선택할 수 있다. VM 생성 화면에서 복제 방식과 생성 대수를 지정한다. 여러 대를 생성하면 이름 뒤에 `-01`, `-02` 등을 붙이고 각각 독립적인 생성 요청을 보낸다. 동일한 요청의 재시도에는 기존 VM의 ID가 반환된다.

기존 `POST /v1/vms` 스냅샷 템플릿 API에 `snapshot_memory_clone` 옵션을 추가했다. 예를 들어 원본 CUDA 스냅샷의 노드가 `node-b`인 경우 다음 요청으로 새 VM 한 대를 생성한다. 같은 스냅샷 ID에서 다른 이름과 요청 ID로 여러 VM을 생성할 수 있다.

```json
{
  "name": "cuda-clone-01",
  "snapshot_template_id": "snap-0123456789abcdef0123456789abcdef",
  "source_node": "node-b",
  "snapshot_memory_clone": true
}
```

복제 요청은 기존 템플릿 사용 권한과 그룹 쿼터, 노드 자원 예약 검사를 통과해야 한다. CUDA 전체 스냅샷 복제는 동일 소스 노드에서 네트워크가 비활성화된 스냅샷에 지원한다. 복원된 RAM 및 CUDA 가상 주소와 GPU 객체 식별자는 유지하며, 기존 스냅샷 디스크 아티팩트를 바탕으로 VM별 영구 RAW 오버레이 또는 독립 RAW 복사본을 생성한다. 이후 VM은 자체 루트 볼륨과 자체 스냅샷을 관리한다. VRAM은 VM별 독립 할당으로 복원한다.

CLI에서도 같은 기능을 사용할 수 있다.

```sh
remu vm start --name cuda-clone-01 --source-node node-b \
  --snapshot-template snap-0123456789abcdef0123456789abcdef --snapshot-memory-clone
```
