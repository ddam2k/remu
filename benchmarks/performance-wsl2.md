# remu 성능 개선 및 재측정

## 원인과 변경

- **커널 초기 부팅** 전에는 호스트 KVM이 지원하는 `kvm-clock`과 TSC 데드라인 타이머가 게스트에 노출되지 않았습니다. Alpine은 PIT·ACPI PM 타이머로 보정했습니다. CPUID에 지원 기능을 노출한 뒤 Alpine 로그에 `kvm-clock`과 TSC 데드라인 타이머가 나타났습니다. 이전 스냅샷을 복원할 때는 저장된 CPUID 모델을 사용합니다. [KVM CPUID](https://docs.kernel.org/virt/kvm/x86/cpuid.html), [KVM API](https://docs.kernel.org/virt/kvm/api.html#kvm-get-supported-cpuid)
- **대기 CPU** 네트워크가 꺼진 VM도 장치 처리 스레드가 1ms 간격으로 깨어났습니다. 콘솔 입력, VM 제어 요청, vCPU 종료 알림과 UART·RTC 타이머에 맞춰 대기하도록 변경했습니다. 네트워크가 켜진 구성에는 네트워크 폴링 주기가 적용됩니다.
- **RAW 디스크 I/O** 기존 경로는 요청마다 임시 버퍼를 만들고, VirtIO 데이터 디스크립터마다 복사 및 파일 시스템 호출을 수행했습니다. 복수 디스크립터를 `preadv`와 `pwritev`로 한 번에 처리하고, 일반 RAW 디스크와 게스트 RAM 사이의 중간 버퍼를 제거했습니다. 게스트 flush는 `fdatasync`로 처리합니다.
- **스냅샷 변경 추적** 첫 전체 스냅샷 전에는 증분의 부모가 없습니다. 새 VM은 첫 전체 스냅샷을 준비할 때 KVM 메모리 및 디스크 변경 추적을 시작합니다. 복원한 VM은 저장된 스냅샷을 부모로 사용해 시작 시점부터 추적합니다.

타이머 변경 전후의 별도 부팅 로그에서 Alpine의 `Run /init` 타임스탬프는 각각 370~421ms와 269~277ms였습니다. 이 값은 게스트 커널 로그의 상대 시간입니다. 블록 경로 변경 후, CPUID 타이머 변경 전에 진행한 별도 시스템 호출 추적에서는 읽기·쓰기 호출이 4,035회에서 713회로 줄었으며, `fdatasync`는 각각 9회였습니다. 시스템 호출 추적은 최종 처리량 측정과 별도로 실행했습니다.

## 최종 비교

AMD Ryzen 7 8845HS, Ubuntu 24.04 WSL2, Linux KVM `6.6.87.2-microsoft-standard-WSL2`에서 측정했습니다. 개선 전 `remu`는 `08d3b21` 빌드입니다. 세 구현을 같은 세션에서 순서를 바꿔가며 각각 10회 실행했고, 예열 1회는 별도로 진행했습니다. 모두 동일한 Alpine 3.25 커널 `7.3.8-0-virt`, initrd와 원본 RAW 디스크의 새 사본, 1 vCPU와 512 MiB RAM을 사용했습니다. 네트워크는 비활성화했습니다. [Firecracker v1.18.0 블록 I/O 설정](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/api_requests/block-io-engine.md)

| 지표 | remu 개선 전 | remu 개선 후 | Firecracker v1.18.0 |
| --- | ---: | ---: | ---: |
| 시리얼 로그인까지 부팅, 중앙값 | 1,814 ms | 1,570 ms | 1,686 ms |
| 시리얼 로그인까지 부팅, p95 | 2,002 ms | 2,943 ms | 1,752 ms |
| 부팅 중 호스트 CPU 시간, 중앙값 | 1,740 ms | 1,515 ms | 1,595 ms |
| 로그인 대기 중 호스트 CPU, 중앙값 | 2.0% | 1.0% | 0.0% |
| 로그인 대기 중 호스트 PSS, 중앙값 | 126.5 MiB | 126.2 MiB | 138.2 MiB |
| 256 MiB SHA-256, 중앙값 | 1.06초 | 1.08초 | 1.08초 |
| 128 MiB 쓰기와 `sync`, 중앙값 | 201.6 MiB/s | 206.5 MiB/s | 256.0 MiB/s |

부팅 시간은 `remu`의 VM 생성 요청 또는 사전 구성된 Firecracker의 `InstanceStart` 요청부터 시리얼 로그인 프롬프트까지입니다. 이번 10회 표본에서 근접 순위 p95는 최댓값에 해당합니다. 최종 `remu` 표본 중 한 번은 전체 부팅에 2,943ms가 걸렸고 해당 실행의 호스트 CPU 시간은 1,600ms였습니다. 이 벤치마크에서 부팅 중앙값은 개선 전 대비 13.4% 단축됐으며, 동기화 포함 쓰기에서는 Firecracker가 더 빨랐습니다. [30회 측정 원본](performance-wsl2.csv), [벤치마크 스크립트](../tools/benchmark.py)

## 회귀 검증

Alpine 전체 통합 시험을 통과했습니다. 네트워크가 꺼진 VM의 시리얼 입력과 일시정지·재개·스냅샷, 첫 전체 스냅샷 이후의 증분과 동시 복원, 이전 빌드로 저장한 증분 스냅샷의 복원까지 확인했습니다. Rust 단위 테스트와 Clippy, 릴리스 빌드도 통과했습니다. [Alpine 테스트](../tests/alpine.py)
