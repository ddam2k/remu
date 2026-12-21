# CUDA Proxy 전체 VM 스냅샷 검증 기록

node-b WSL2의 RTX 4060 Laptop GPU, NVIDIA 드라이버 610.91 및 PyTorch 2.14.0+cu132를 사용했다. 실행 중인 PyTorch 프로세스의 전체 REMu 스냅샷을 생성한다. 최초 전체 복원 시험은 호스트 디스크 공간 부족으로 실패했으며, WSL VHDX 압축 후 재시험은 통과했다.

| 시험 | 결과 |
| --- | --- |
| 독립 CUDA 워커 종료 후 동일 GPU 주소 및 VRAM 복원 | PASS |
| VMM 기반 표준 PyTorch CUDA 1024×1024 행렬 곱 | PASS |
| GPU 텐서 초기화 및 덧셈 | PASS |
| PyTorch CUDA 텐서, 스트림, 이벤트를 유지한 전체 VM 스냅샷 저장 | PASS |
| 원래 VM 종료 및 GPU 워커 회수 | PASS |
| 새 VM 복원 후 기존 PyTorch 프로세스 연산 재개 | PASS (재시험) |
| 저장 시점과 복원 후 PyTorch PID 및 세 GPU 포인터 일치 | PASS |
| 텐서 데이터, 기존 스트림·이벤트·cuBLAS 행렬 곱 및 추가 CUDA 텐서 덧셈 | PASS |
| 복원 VM 종료 후 새 CUDA 워커 회수 | PASS |
| 기본 Driver API 두 VM 동시 실행 및 40 MiB VRAM 스냅샷 회귀 시험 | PASS |

```text
CUDA_COLD_READY pid=105 pointers=[42949672960, 42953867264, 42958061568]
PASS: full VM snapshot saved, CUDA_IMAGE_BYTES=63382940
PASS: original VM stopped and CUDA worker reaped
PASS: original PyTorch tensors and VRAM survived VM restore
PASS: PyTorch CUDA computation resumed after stopped VM restore pid=105 pointers=[42949672960, 42953867264, 42958061568]
PYTORCH_COLD_EXIT=0
PASS: original PyTorch computation resumed in restored VM
PASS: restored CUDA worker reaped
```

성공한 재시험에서는 Python 3.12 및 PyTorch 2.14.0+cu132가 설치된 새 8 GiB 디스크 이미지와 4 GiB RAM VM을 사용했다. 전체 스냅샷에는 63,382,940 bytes 크기의 `cuda.raw` 및 장치/CPU 매니페스트가 저장되었다. 원래 VM을 중지하고 GPU 워커가 회수된 것을 검증한 후 새 VM과 CUDA 워커를 시작했다. 저장 전후 GPU 주소는 각각 `0xa00000000`, `0xa00400000`, `0xa00800000`으로 일치했다. 기존 텐서 데이터와 행렬 곱 결과를 CPU 기준값과 비교했으며, 복원 후 기존 스트림 및 이벤트를 사용한 행렬 곱과 새 텐서 덧셈을 검증했다. 시험 러너는 종료 코드 0을 반환했다.

최초 실패에서는 전체 스냅샷 저장 및 GPU 워커 종료까지 성공했으나 Windows C: 드라이브 여유 공간이 0 bytes가 되면서 복원 시 `Input/output error (os error 5)`를 반환했다. WSL2 재시작으로 임시 `/tmp` 시험 파일이 정리됐다. 이후 Hyper-V `Optimize-VHD`를 사용해 Ubuntu VHDX를 오프라인 압축했다.

| 압축 지표 | 값 |
| --- | ---: |
| 압축 전 VHDX 파일 크기 | 648,492,875,776 bytes (603.96 GiB) |
| 압축 후 VHDX 파일 크기 | 466,799,820,800 bytes (434.74 GiB) |
| 회수 공간 | 181,693,054,976 bytes (169.21 GiB) |
| 압축 직후 C: 여유 공간 | 183,760,961,536 bytes (171.14 GiB) |

재시험 로그 위치는 `/var/tmp/remu-cuda-test-4an6dyid`이며 스냅샷 ID는 `snap-6fafdb78145de7816c302823ac85c88b`이다. 시험 이미지는 [PyTorch 테스트 이미지 생성 도구](../tools/cuda-proxy/prepare-pytorch-test.py)를 이용해 구축했다. CUDA VMM과 객체 재생성 경로를 사용하는 전체 VM 스냅샷은 지원되는 CUDA API 부분집합에 한하며, Jetson Nano 및 CUDA VMM이 없는 구형 드라이버의 종료 후 복원은 검증 대상에서 제외했다.

기본 Driver API 워커로 별도 두 VM을 동시에 실행하는 회귀 시험도 통과했다. 각 VM에서 일반 인자 및 packed 인자 방식의 GPU 커널 실행, 공유 스테이징 경계를 초과하는 40 MiB VRAM 저장·복원, VM 종료 후 워커 회수를 검증했다. 시험 로그는 `/var/tmp/remu-cuda-test-wciyt_at`에 남겨 뒀다.

## 동일한 스냅샷의 두 VM 동시 복원

`--cold-snapshot --cold-clones 2`로 같은 node-b GPU에서 두 VM을 동시에 복원했다. 테스트 노드에 별도의 VM ID, 스냅샷 소유 메타데이터, 대상 RAW 디스크를 가진 두 복원 엔트리를 만들고, 원본 `ram.raw`, `disk.raw`, `cuda.raw` 파일을 각각 하드링크로 공유했다. 세 엔트리의 CUDA 파일 inode는 모두 508348, RAM은 508349, 디스크는 105314로 일치했다. 원본 VM과 GPU 워커를 먼저 종료했다.

| 시험 | VM 1 | VM 2 |
| --- | --- | --- |
| 동시 실행된 호스트 CUDA 워커 PID | 1833 | 1848 |
| 복원된 게스트 PyTorch PID | 105 | 105 |
| 복원된 GPU 주소 | `0xa00000000`, `0xa00400000`, `0xa00800000` | 동일 |
| `0xa00800000`에 기록한 값 | 17 | 29 |
| 두 VM의 기록 완료 이후 읽어 온 값 | 17 (PASS) | 29 (PASS) |
| 저장된 텐서 및 VRAM 데이터 검증 | PASS | PASS |
| 1024×1024 행렬 곱, 스트림·이벤트, 추가 텐서 덧셈 | PASS | PASS |
| PyTorch 종료 코드 | 0 | 0 |

```text
PASS: two restored GPU VM workers running simultaneously: [1833, 1848]
CUDA_CLONE_ISOLATION_READY marker=17 pointer=0xa00800000
CUDA_CLONE_ISOLATION_READY marker=29 pointer=0xa00800000
PASS: simultaneous VM restores use independent VRAM at identical GPU virtual addresses
PASS: restored CUDA worker reaped
```

두 VM이 모두 메모리 쓰기를 완료할 때까지 검증을 시작하지 않도록 배리어를 두었다. 그 뒤 각 VM이 자기 값 전체를 CPU 기준값과 비교했고, 원래 PyTorch 텐서의 주소를 유지한 채 실제 CUDA 행렬 곱을 재실행했다. 두 VM과 GPU 워커 종료까지 확인했으며 러너 종료 코드는 0이었다. 로그는 `/var/tmp/remu-cuda-test-00fqibgl`에 기록했다. 이 시험은 기존 동일 VM 복원 API 정책을 유지하면서 격리된 시험 노드의 복원 엔트리로 주소 공간 격리를 검증한다.

## 관리 API 및 스냅샷 템플릿 통합 검증

`snapshot_memory_clone: true`를 기존 스냅샷 템플릿 생성 요청에 추가한 실제 노드 API로 재시험했다. 시험용 스냅샷 소유 메타데이터를 별도로 생성하는 과정 없이 원본 스냅샷 ID 하나로 두 VM을 생성하고, 기존 `artifacts/snapshot-template` 및 `artifacts/disk-copy` 경로에서 독립적인 관리형 RAW 루트 볼륨을 만들었다.

이어서 별도 PostgreSQL 컨테이너, REMu `combined` 테스트 노드 및 관리 Go 서버를 실행하여 인증된 관리 API `POST /api/remu/vms`로 두 복제 요청을 동시에 전송했다. 같은 요청 ID로 재시도하고 VM ID가 유지됨을 확인했다.

| 검증 항목 | 결과 |
| --- | --- |
| 노드 API 및 컨트롤러의 CUDA 복제 가능 스냅샷 조회 | PASS |
| 관리 API의 CUDA 복제 가능 스냅샷 조회 | PASS |
| 동일 스냅샷 ID를 사용한 동시 복제 요청 및 요청 ID 재시도 | PASS |
| 기존 템플릿 기반 독립 관리형 RAW 루트 볼륨 생성 | PASS |
| 두 VM의 `0xa00800000` 주소에서 각각 17·29 기록 및 읽기 | PASS |
| 두 VM의 기존 PyTorch PID 105, 텐서 포인터 및 행렬 곱 복원·실행 | PASS |
| 복제 시험 VM 및 관리형 루트 볼륨 삭제 | PASS |
| 관리 UI Vite 빌드 및 기존 프론트엔드 테스트 | PASS |

```text
PASS: controller exposes CUDA memory clone capability
PASS: management API exposes CUDA memory clone capability
PASS: two clone VM create requests from one snapshot, including idempotent retries
CUDA_CLONE_ISOLATION_READY marker=17 pointer=0xa00800000
CUDA_CLONE_ISOLATION_READY marker=29 pointer=0xa00800000
PASS: controller-created CUDA clones ran PyTorch independently at identical GPU addresses
PASS: test clone records and root volumes cleaned via controller
```

직접 노드 API 시험 로그는 `/var/tmp/remu-cuda-test-u19h688q`, 컨트롤러 및 관리 API 로그는 `/var/tmp/remu-cuda-cluster-clone-xsmhtzej`에 저장했다. 두 시험 모두 종료 코드 0을 반환했다. 관리 API 시험은 운영 클러스터와 독립된 테스트 환경에서 수행했다. [통합 시험 러너](../tools/cuda-proxy/test-cluster-clone.py)를 사용했다.

새 스냅샷을 만들 때 저장 경로를 지속 가능한 디렉터리로 지정하면 [복원 시험 러너](../tools/cuda-proxy/test-cold-restore.py)로 별도 복원 시도를 실행할 수 있다.

```sh
python3 tools/cuda-proxy/test-cold-restore.py \
  --snapshot /path/to/persistent/node/snap-ID \
  --remud "$PWD/target/debug/remud" \
  --cuda-sdk /tmp/remu-cuda-compat-sdk-cu13
```

- [전체 VM 시험 코드](../tests/gpu_pytorch_cuda_cold_snapshot.py)
- [스냅샷 구성 및 사용 방법](../docs/cuda-proxy.md)
