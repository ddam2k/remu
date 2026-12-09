# Alpine 부팅 p95와 디스크 쓰기 재측정

## 부팅 지연 분석

이전 비교의 p95 2,943ms는 10회 중 가장 느린 한 번의 기록입니다. 해당 실행의 VMM CPU 시간은 1,600ms였으나 당시에는 구간별 기록이 없어 남은 지연을 특정할 수 없습니다. 이번에는 시작 요청 응답, 시리얼 첫 출력, OpenRC 출력, 로그인 프롬프트와 호스트 I/O 압력을 따로 기록했습니다. [이전 비교](performance-wsl2.md)

- 이전 remu 빌드의 별도 진단 20회에서 가장 느린 두 부팅은 2,118ms와 2,116ms였습니다. 각각 OpenRC 출력 이후와 이전 구간이 길어졌습니다. 시작 요청 응답은 1ms 미만, 시리얼 읽기 간격은 최대 10ms 미만이었고 두 실행에서 VMM CPU 시간은 2,270ms와 2,180ms였습니다.
- 디스크 사본을 동기화하지 않은 Firecracker 진단 실행 중 두 번이 4,054ms와 2,643ms까지 늘어났습니다. 같은 구간의 WSL2 전체 I/O 압력은 각각 2,228ms와 686ms 증가했습니다. 사본을 미리 동기화한 Firecracker 10회의 최댓값은 1,707ms였습니다. 최종 비교에서는 모든 VMM의 사본을 타이머 시작 전에 `fsync`했습니다. 호스트 I/O 압력은 WSL2 전체 지표입니다. [WSL2 디스크 구조](https://learn.microsoft.com/en-us/windows/wsl/disk-space)
- 블록 요청을 전부 워커로 넘긴 빌드는 6회씩 교차한 별도 시험에서 단건 읽기를 즉시 처리하는 빌드보다 부팅 중앙값이 26ms 길었습니다. 단건 읽기가 반복되는 부팅 경로에서는 스레드 간 전달을 제거했습니다.

## 디스크 쓰기 병목과 변경

시스템 호출을 추적한 별도 1회 실험에서 기존 remu의 128 MiB `dd`는 0.57초, 이어진 `sync`는 0.11초였습니다. Firecracker는 각각 0.42초와 0.10초였습니다. 기존 remu는 VirtIO 블록 알림을 받은 vCPU에서 요청을 동기 처리했습니다. Firecracker v1.18.0은 장치 이벤트 처리 경로에서 블록 큐를 비우고 완료를 알립니다. [Firecracker 블록 구현](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/src/vmm/src/devices/virtio/block/virtio/device.rs), [Firecracker 동기 I/O](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/src/vmm/src/devices/virtio/block/virtio/io/sync_io.rs)

remu도 블록 큐에 `VIRTIO_RING_F_EVENT_IDX`를 협상하고, 여러 요청의 완료를 한 번에 게시해 게스트가 지정한 인덱스에서 인터럽트를 발생시킵니다. 단건 읽기는 알림을 받은 vCPU에서 처리하고, 쓰기·플러시·다중 요청은 장치 워커에서 큐 순서대로 처리합니다. vCPU가 멈춘 직후에는 남은 장치 작업을 반영한 상태를 스냅샷에 저장합니다. [VirtIO 1.2 Split Virtqueues](https://docs.oasis-open.org/virtio/virtio/v1.2/virtio-v1.2.html#x1-390007), [remu 블록 구현](../src/virtio.rs)

## 동일 Alpine 환경 비교

AMD Ryzen 7 8845HS, Ubuntu 24.04 WSL2, KVM 호스트 커널 `6.6.87.2-microsoft-standard-WSL2`에서 Alpine 3.25의 동일한 `7.3.8-0-virt` 커널과 initrd, 설치 RAW 디스크 사본, 1 vCPU와 512 MiB RAM을 사용했습니다. 네트워크를 끄고 Firecracker v1.18.0은 기본 `Sync` 엔진과 `Writeback` 캐시 정책으로 실행했습니다. 개선 전 remu는 [직전 성능 보고서](performance-wsl2.md)의 개선 후 빌드입니다.

세 VMM을 순서를 바꿔가며 교차 실행했습니다. 부팅은 각각 45회, 쓰기는 각각 15회이며 예열 1회는 따로 진행했습니다. 부팅 시간은 remu VM 생성 또는 사전 구성된 Firecracker의 `InstanceStart` 요청부터 시리얼 로그인까지입니다. p95는 근접 순위 방식의 43번째 표본입니다. 쓰기는 게스트에서 `dd`로 ext4에 128 MiB를 기록하고 `sync`까지 실행한 시간입니다. 쓰기 구간과 `sync` 구간은 각각 10ms 해상도의 게스트 uptime으로 기록했습니다.

| 지표 | 직전 remu | 개선 remu | Firecracker v1.18.0 |
| --- | ---: | ---: | ---: |
| 시리얼 로그인까지 부팅, 중앙값 | 1539.0 ms | 1537.3 ms | 1596.1 ms |
| 시리얼 로그인까지 부팅, p95 | 1565.4 ms | 1573.9 ms | 1633.3 ms |
| 시리얼 로그인까지 부팅, 최댓값 | 1590.7 ms | 1582.0 ms | 1646.5 ms |
| OpenRC 출력까지, 중앙값 | 903.1 ms | 901.5 ms | 905.5 ms |
| 128 MiB 쓰기, 중앙값 | 0.58초 | 0.43초 | 0.42초 |
| `sync`, 중앙값 | 0.10초 | 0.10초 | 0.10초 |
| 128 MiB 쓰기와 `sync`, 중앙값 | 188.2 MiB/s | 237.0 MiB/s | 246.2 MiB/s |

부팅 전용 시험에서 개선 remu의 p95는 직전 빌드보다 8.5ms 늘었고 Firecracker보다 59.4ms 짧았습니다. 별도 쓰기 시험에 포함된 15회 부팅 중 개선 remu에서 3,426ms가 한 번 나왔습니다. 이 실행에서 OpenRC 출력까지 2,750ms, VMM CPU 시간은 3,730ms, WSL2 전체 I/O 압력 증가는 0.8ms였습니다. 간헐적인 부팅 지연은 계속 관측됐습니다. 게스트 커널 로그를 수집한 추가 부팅 24회는 최대 1,612ms여서 3초대 실행에 해당하는 커널 내부 원인은 확인할 수 없었습니다.

동기화 포함 쓰기 처리량은 직전 빌드보다 25.9% 늘었습니다. Firecracker와의 격차는 23.5%에서 3.7%로 줄었습니다.

[부팅 측정 원본](tail-boot-wsl2.csv), [쓰기 측정 원본](tail-write-wsl2.csv), [벤치마크 스크립트](../tools/benchmark.py)

## Alpine 회귀 검증

Alpine 전체 통합 테스트에서 SeaBIOS·OVMF 부팅, IDE·ATAPI·VirtIO, REST·CLI 수명 주기 관리, NAT·TAP·릴레이, 전체·증분 스냅샷과 동시 복원을 확인했습니다. Alpine이 블록 EventIdx를 협상했는지 확인하고 8 MiB 쓰기, `sync`, 재읽기와 SHA-256 검증까지 실행했습니다. 직전 remu에서 저장한 증분 스냅샷을 복원해 EventIdx 협상 전 게스트의 메모리와 디스크 상태, 복원 후 쓰기와 플러시도 확인했습니다. Rust 단위 테스트, Clippy, 릴리스 빌드도 통과했습니다. [Alpine 통합 테스트](../tests/alpine.py)
