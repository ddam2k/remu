# WSL2 GPU-P (실험적 DXG 프록시)

REMu의 DXG 프록시는 Linux 게스트에 사설 VirtIO 장치를 제공하고, 게스트의 D3DKMT ioctl을 WSL2 호스트의 `/dev/dxg`로 전달한다. NVIDIA의 WSL용 CUDA 사용자 공간 드라이버를 게스트에서 사용할 수 있다. Windows WDDM이 실제 GPU 명령을 실행한다.

## 설정

1. Windows에서 WSL2 GPU 가속을 활성화한다. WSL2에서 `/usr/lib/wsl/lib/nvidia-smi`로 GPU를 확인한다.
2. 지원 코드로 remud 및 컨트롤러/CLI를 빌드한다. WSL2 노드의 새 remud 프로세스에 `REMU_EXPERIMENTAL_DXG_PROXY=1` 환경 변수를 설정한다. `/dev/dxg`에 접근 가능해야 한다. 실험적 기능이므로 신뢰할 수 있는 VM에 한해 전용 시험용 remud를 사용하는 것을 권장한다.
3. VM을 시작할 때 `--dxg-proxy`와 노드를 지정한다. VM이 중지된 상태에서 관리 UI의 WSL GPU-P 선택 항목으로 설정할 수도 있다.

```sh
remu node show node-b
remu vm start --name gpu-p-vm --node node-b --dxg-proxy \
  --mem 6144 --cpus 4 guest.raw
```

노드의 `dxg_proxy_available` 및 VM의 `dxg_proxy` 값으로 할당 가능 여부와 설정을 확인한다.

같은 노드에서 GPU-P를 지정한 VM을 여러 대 시작할 수 있다. Windows GPU-P가 물리 GPU 연산을 스케줄링하고 GPU 메모리는 작업량에 따라 사용된다. VM별 최대 GPU 메모리 및 WDDM 전용 메모리 예약량을 MiB 단위로 설정할 수 있다.

```sh
remu vm start --name gpu-p-vm-a --node node-b --dxg-proxy --mem 4096 --cpus 2 guest-a.raw
remu vm start --name gpu-p-vm-b --node node-b --dxg-proxy --mem 4096 --cpus 2 guest-b.raw
```

### GPU 메모리 정책

관리 UI의 WSL GPU-P 항목에서 최대 GPU VRAM 및 고정 GPU VRAM을 지정한다. 설정은 중지된 VM에서도 변경할 수 있으며, 다음 부팅에 적용한다.

| 필드 | 동작 |
|---|---|
| `dxg_vram_max_mib` | GPU 메모리 매핑 및 관측된 WDDM 사용량에 적용할 최대값. 0이면 고정 예약량을 최대값으로 사용하거나, 고정 예약량도 0이면 제한하지 않는다. |
| `dxg_vram_fixed_mib` | 게스트의 GPU 장치가 생성될 때 해당 WDDM 프로세스에 요청하는 로컬 GPU 메모리 예약량. 0이면 예약을 요청하지 않는다. |

두 값을 지정하면 고정 예약량은 최대값 이하여야 한다. 최대값을 초과하는 새로운 GPU 매핑이나 할당은 메모리 부족 오류로 거절한다. 게스트의 고정 VRAM 설정은 GPU 장치를 생성할 때 WDDM이 반환한 실제 예약량으로 확인하며, 예약을 확보하지 못할 경우 장치 생성을 거절한다. Windows는 GPU 메모리의 최종 배치와 스케줄링을 담당하므로 예약은 WDDM 관리 정책의 영향을 받는다. CUDA가 표시하는 물리 장치의 전체 메모리 용량은 그대로 표시될 수 있다.

### 컨테이너 이미지에서 GPU VM 생성

관리 UI의 **컨테이너 이미지에서 VM 생성** 화면에서도 GPU-P 및 최대·고정 VRAM 설정을 사용할 수 있다. `POST /v1/container-jobs`의 `kind: "vm"` 요청에서 `dxg_proxy`, `dxg_vram_max_mib`, `dxg_vram_fixed_mib`를 최상위 필드로 지정한다. VFIO GPU와 GPU-P는 함께 선택할 수 없다.

컨테이너 VM은 일반 Linux VM과 달리 자체 REmu 부팅 커널과 런타임을 사용한다. GPU-P 노드에서 해당 커널의 헤더 및 현재 NVIDIA WSL 드라이버 디렉터리를 이용해 부팅용 아카이브를 준비한다.

```sh
sudo bash tools/dxg-proxy/prepare-container-runtime.sh \
  6.8.0-155-generic /usr/lib/wsl/drivers/<현재-NVIDIA-드라이버-디렉터리> \
  /var/lib/remu/dxg-container-runtime
```

다른 저장 경로를 사용하는 경우 remud에 `REMU_DXG_CONTAINER_RUNTIME_DIR`를 지정한다. 커널 또는 호스트 GPU 드라이버가 변경되면 아카이브를 다시 준비한다. 컨테이너 VM 부팅 시 커널 릴리스에 맞는 아카이브가 initramfs에 추가되고, 게스트 DXG 모듈 및 WSL 라이브러리가 자동으로 로드된다. 컨테이너 이미지 자체에는 CUDA 지원 프레임워크와 필요한 사용자 공간 런타임을 설치해야 한다.

```sh
# 최대 4 GiB, 필요한 만큼 할당
remu vm start --name gpu-max --node node-b --dxg-proxy --dxg-vram-max-mib 4096 guest-a.raw

# 최대 및 고정 예약량 2 GiB
remu vm start --name gpu-fixed --node node-b --dxg-proxy --dxg-vram-fixed-mib 2048 guest-b.raw

# 로컬 2 GiB 예약, 최대 6 GiB까지 증설
remu vm start --name gpu-reserved --node node-b --dxg-proxy \
  --dxg-vram-fixed-mib 2048 --dxg-vram-max-mib 6144 guest-c.raw
```

4. Linux 게스트의 실행 커널에 맞는 헤더, 컴파일러 및 make를 설치하고 `tools/dxg-proxy` 소스를 게스트에서 빌드한다.

```sh
make -C tools/dxg-proxy
sudo insmod tools/dxg-proxy/remu_dxg.ko
ls -l /dev/dxg
```

5. 해당 WSL2 호스트의 Windows GPU 드라이버와 버전이 일치하는 WSL용 사용자 공간 라이브러리를 게스트에 설치한다. `/usr/lib/wsl/lib`의 CUDA 로더 및 `libdxcore.so`와 DXG가 보고하는 NVIDIA 드라이버 스토어의 `/usr/lib/wsl/drivers/<드라이버 디렉터리>` 경로가 필요하다. CUDA JIT 및 기타 기능에 필요한 동반 라이브러리도 같은 위치에서 사용한다. NVIDIA 라이브러리는 REMu에 포함되어 있지 않으며 호스트 라이브러리의 사용 조건을 따른다.

```sh
export LD_LIBRARY_PATH=/usr/lib/wsl/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}
cc -O2 tools/dxg-proxy/probe.c -o /tmp/dxg-probe
sudo /tmp/dxg-probe
cc -O2 tools/dxg-proxy/cuda_probe.c -ldl -o /tmp/cuda-probe
sudo env LD_LIBRARY_PATH=/usr/lib/wsl/lib /tmp/cuda-probe
sudo env LD_LIBRARY_PATH=/usr/lib/wsl/lib python3 tests/gpu_pytorch.py --size 1024
```

CUDA 지원 PyTorch를 게스트에 사전에 설치한다. 게스트 모듈의 `/dev/dxg`는 기본적으로 root만 접근 가능하다.

두 VM에서 동시 연산을 확인하려면 각 게스트에서 서로 다른 ID로 다음 스크립트를 실행한다. 스크립트는 CUDA 텐서를 먼저 할당하고 대기한 후, 12초 이상 행렬 곱을 반복하고 CPU 결과와 비교한다.

```sh
# VM A
sudo env LD_LIBRARY_PATH=/usr/lib/wsl/lib python3 tests/gpu_pytorch_shared.py --id 1
# VM B
sudo env LD_LIBRARY_PATH=/usr/lib/wsl/lib python3 tests/gpu_pytorch_shared.py --id 2
```

## 검증

node-b (Windows 11 Pro, WSL2 6.6.87.2, NVIDIA GeForce RTX 4060 Laptop GPU, Ubuntu 게스트 커널 6.8.0-155-generic)에서 별도의 REMu 노드 프로세스로 VM을 시작해 다음 검증을 통과했다.

- DXG 어댑터 3개의 LUID 및 속성 조회
- CUDA 초기화, NVIDIA GPU 1개 인식, 컨텍스트와 메모리 할당
- GPU 메모리 전송, 메모리 설정, PTX CUDA 커널 실행 후 결과 비교
- PyTorch 2.14.0+cu132, CUDA 13.2에서 1024×1024 행렬 곱 실행 및 CPU 결과와 일치 확인

```text
torch=2.14.0+cu132 cuda_build=13.2
cuda_devices=1
PASS: NVIDIA GeForce RTX 4060 Laptop GPU CUDA matrix multiplication 1024x1024
```

2026-12-20 검증에서는 단일 remud 노드 프로세스에서 GPU-P VM 2대(각각 4 GiB RAM, 2 vCPU)를 동시에 실행했다. 두 VM의 PyTorch CUDA 컨텍스트와 텐서가 동시에 활성화되었고, 두 VM이 같은 RTX 4060에서 12초 이상 반복해서 1024×1024 행렬 곱을 수행했다. VM 1은 3,487회, VM 2는 3,545회 연산했으며 두 결과를 CPU 계산과 비교하여 통과했다. 두 VM은 정상 종료되었다.

추가로 VM 1과 VM 2가 각각 CUDA 컨텍스트를 유지하는 동안 VM 1을 종료했다. VM 1의 DXG 작업 프로세스만 회수되었고, 계속 실행 중인 VM 2와 새로 시작한 VM 3은 CUDA 커널 실행 및 결과 검증을 통과했다. VM 2와 VM 3 종료 후에도 작업 프로세스가 모두 회수되었다.

### 전용 VRAM 초과 검증

node-b의 RTX 4060에서 CUDA가 보고한 장치 메모리는 8,188 MiB였다. `tests/gpu_pytorch_vram.py`로 REMu VM에서 64 MiB CUDA 텐서 136개를 생성하고 GPU 행렬 곱과 행렬-벡터 곱을 수행했다. 모든 8,704 MiB(8.5 GiB)의 텐서를 동시에 유지한 상태에서 연산 결과를 검증했다.

Windows DXGI로 RTX 4060의 어댑터 LUID를 식별한 후 해당 GPU의 성능 카운터를 측정했다.

| 상태 | 전용 GPU 메모리 사용량 (MiB) | 공유 GPU 메모리 사용량 (MiB) |
| --- | ---: | ---: |
| CUDA 텐서 할당 전 | 104 | 15 |
| 8,704 MiB 텐서 유지 중 | 7,847 | 1,177 |
| 시험 VM 종료 후 | 102 | 14 |

이 결과는 테스트한 행렬 연산에서 Windows 공유 GPU 메모리를 활용해 전용 VRAM보다 큰 CUDA 텐서 작업 집합을 유지할 수 있음을 보여준다.

### CUDA 호스트 메모리 및 16 GiB 검증

기존 프록시는 `QueryVideoMemoryInfo` 요청을 처리하지 않아 PyTorch의 고정 호스트 메모리 할당(`cuMemHostAlloc`)이 GPU 메모리 부족 오류로 실패했다. 게스트 드라이버와 호스트 백엔드에 이 D3DKMT 요청을 추가하여 실제 DXG 메모리 예산 조회를 전달한다. `tests/gpu_pytorch_ops.py`를 VM에서 실행해 아래 동작을 검증했다.

- `fill_()`으로 256 MiB CUDA 텐서 전체를 쓰고 CPU 결과와 비교했다.
- `.item()`으로 GPU 스칼라를 읽어 예상값 17.25와 일치함을 확인했다.
- `pin_memory=True`로 4 MiB의 호스트 메모리를 할당하고 CUDA 비동기 복사를 양방향으로 검증했다.

```sh
sudo env LD_LIBRARY_PATH=/usr/lib/wsl/lib python3 tests/gpu_pytorch_ops.py
sudo env LD_LIBRARY_PATH=/usr/lib/wsl/lib python3 tests/gpu_pytorch_vram.py --target-mib 16384 --mode fill
```

node-b의 같은 RTX 4060에서 64 MiB 텐서 256개(총 16,384 MiB)를 각각 `fill_()`으로 채워 동시에 유지했다. 각 텐서에 GPU 덧셈과 합계 연산을 실행하고 `.item()`으로 읽은 결과를 기대값과 비교하여 256개 모두 통과했다.

```text
VERIFIED: 16384 MiB of live CUDA tensors
RESULT: PASS, 16384 MiB verified, exceeded physical VRAM
```

| 상태 | 전용 GPU 메모리 사용량 (MiB) | 공유 GPU 메모리 사용량 (MiB) |
| --- | ---: | ---: |
| CUDA 텐서 할당 전 | 106 | 16 |
| 16,384 MiB 텐서 유지 및 연산 중 | 7,844 | 8,864 |

16 GiB의 CUDA 텐서 작업 집합을 확인했으며, 기록된 공유 GPU 메모리 사용량은 약 8.66 GiB였다. GPU-P의 전체 PyTorch 연산 호환성과 최대 공유 메모리 용량은 추가 검증이 필요하다.

## 지원 범위

현재 사용 가능한 D3DKMT 명령의 부분집합은 CUDA 초기화, GPU 메모리와 주소 공간 할당, 명령 제출, 동기화 및 자원 해제에 집중되어 있다. VM의 RAM은 공유 메모리로 구성하고 게스트에서 GPU 접근용 페이지를 고정한다. 동기화 fence는 KVM 메모리 슬롯으로 게스트에 매핑한다.

remud는 DXG 프록시 VM마다 별도의 Linux 작업 프로세스를 생성한다. 작업 프로세스는 개별 TGID와 파일 디스크립터 테이블을 갖고 `/dev/dxg`를 독립적으로 열어 어댑터·컨텍스트·할당 핸들을 관리한다. KVM 메모리 슬롯 등록을 위해 작업 프로세스는 remud의 주소 공간을 `CLONE_VM`으로 공유한다. VM의 종료 시 해당 작업 프로세스의 DXG 객체와 메모리 매핑을 해제하고 프로세스를 회수한다.

게스트 커널 모듈은 GPL-2.0으로 구현되었으며, 호스트 Rust 백엔드는 기존 REMu 의존성을 사용한다.

- 단일 remud에서 여러 DXG 프록시 VM을 동시에 지원한다. 현재 게스트 드라이버는 VM 안의 GPU 사용 프로세스 하나를 지원한다.
- WDDM 예약은 GPU 메모리 관리 예약으로 구현한다. 물리 VRAM의 독점 하드웨어 분할, Windows 게스트, 한 게스트 안의 여러 GPU 프로세스 동시 접근, 그래픽 API 전반, GPU 메모리 스냅샷·복원 및 실행 중 장치 변경은 검증되지 않았다.
- 물리 VFIO GPU와 DXG 프록시를 같은 VM에서 사용하거나 빈 페이지 회수를 활성화할 수 없다.
- 사용 가능한 ioctl을 제한하며 프로토콜에서 사용자 주소를 검증한다. 다양한 GPU 드라이버 버전과 비신뢰 게스트에 대한 격리 및 안정성 검증이 추가로 필요하다.

API의 `boot.dxg_proxy`로 개별 VM 생성 시 장치를 활성화할 수 있으며 배치 노드를 지정해야 한다. 중지된 VM의 설정 API에서는 `hardware.dxg_proxy`를 사용한다.

참고 문서 [Microsoft GPU paravirtualization](https://learn.microsoft.com/en-us/windows-hardware/drivers/display/gpu-paravirtualization), [WSL DXG UAPI](https://github.com/microsoft/WSL2-Linux-Kernel/blob/linux-msft-wsl-6.6.y/include/uapi/misc/d3dkmthk.h), [NVIDIA CUDA on WSL](https://docs.nvidia.com/cuda/wsl-user-guide/).
