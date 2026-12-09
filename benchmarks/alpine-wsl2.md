# Alpine 검증 및 Firecracker 비교

2026년 12월 9일, AMD Ryzen 7 8845HS의 Ubuntu 24.04 WSL2에서 Linux KVM으로 실행했습니다. 호스트 커널은 `6.6.87.2-microsoft-standard-WSL2`입니다.

## Alpine 기능 검증

Alpine 3.25의 Virt 및 Standard 미디어를 사용했습니다. 설치 디스크에는 `7.3.8-0-virt`를, ISO에는 `7.3.7-1-virt`와 `7.3.7-1-lts`를 사용했습니다.

| 범위 | 확인한 동작 |
| --- | --- |
| REST와 CLI | 토큰 인증, 입력 검증, VM 목록·상태·정지, 시리얼 로그와 입력, 대화형 콘솔의 Ctrl+] |
| 부팅 | SeaBIOS 및 OVMF 디스크·El Torito ISO, 명시적 커널·initrd, 프로필 생성·사용, 누락된 프로필과 게스트 부팅 오류에서 OVMF 재시도, 펌웨어 진단 출력 |
| 가상 하드웨어 | 희소 RAW 디스크 및 생성 시 덮어쓰기 방지, IDE·VirtIO 블록, ATAPI ISO 두 개, 3 vCPU 및 3 GiB RAM, OVMF 변수 저장, 게스트 종료·재부팅·재부팅 시 종료 |
| 네트워크 | VirtIO 및 RTL8139, DHCP·DNS·ICMP, TCP·UDP 호스트 포트 포워딩, 네트워크 비활성화, Linux TAP과 LAN DHCP, 인증 링크와 stdio 릴레이 |
| 스냅샷 및 메모리 | Free Page Reporting, 일시정지 상태 유지, 전체·증분 저장, 서버 재시작 후 복원, 증분 분기, 동시 복원 VM의 RAM·디스크 격리, 쓰기 가능한 디스크의 중복 열기 방지 |

인증 브리지 링크는 로컬 브리지로 직접 및 stdio 릴레이 연결을 검증했습니다. 설치용 RAW와 ISO는 별도 테스트 사본을 사용했습니다. `cargo test --locked`, `cargo clippy --all-targets --locked -- -D warnings`, `cargo build --release --locked`를 통과했습니다. [Alpine 통합 테스트](../tests/alpine.py)

## Firecracker v1.18.0 비교

Alpine 3.25, 동일한 `7.3.8-0-virt` 커널·initrd·RAW 디스크, 1 vCPU, 512 MiB RAM, 네트워크 비활성화로 측정했습니다. 구현마다 예열 1회를 제외하고 10회씩 교차 실행했으며, 매 실행에 같은 원본에서 만든 새 디스크 사본을 사용했습니다. Firecracker는 배포 바이너리의 SHA-256을 확인한 뒤 사용했습니다. [Firecracker v1.18.0 릴리스](https://github.com/firecracker-microvm/firecracker/releases/tag/v1.18.0)

| 지표 | remu 0.1.0 | Firecracker v1.18.0 |
| --- | ---: | ---: |
| 시리얼 로그인 프롬프트까지, 중앙값 | 1,786.49 ms | 1,650.41 ms |
| 시리얼 로그인 프롬프트까지, p95 | 1,919.35 ms | 1,714.96 ms |
| 부팅 중 호스트 프로세스 CPU 시간, 중앙값 | 1,780 ms | 1,565 ms |
| 로그인 대기 중 호스트 PSS, 중앙값 | 126.6 MiB | 138.4 MiB |
| 로그인 대기 중 호스트 CPU 사용률, 중앙값 | 2.0% | 0.0% |
| 256 MiB SHA-256, 중앙값 | 1.050 s | 1.065 s |
| 128 MiB RAW 게스트 쓰기와 `sync`, 중앙값 | 200 MiB/s | 256 MiB/s |

부팅 시간은 `remu`의 VM 생성 요청 또는 사전 구성된 Firecracker의 `InstanceStart` 요청부터 시리얼의 로그인 프롬프트까지입니다. p95는 근접 순위 방식이며 표본 10개에서는 최댓값에 해당합니다. PSS는 호스트 VMM 프로세스의 `smaps_rollup` 값입니다. 대기 CPU는 1초 동안의 프로세스 CPU 시간을 호스트 코어 하나 기준으로 환산했습니다. SHA-256과 쓰기 작업은 게스트 uptime으로 측정했습니다. 쓰기 결과에는 게스트 파일시스템과 WSL2 스토리지의 영향이 포함됩니다. [벤치마크 스크립트](../tools/benchmark.py), [20회 측정 원본](alpine-wsl2.csv)

이 환경에서 Firecracker의 부팅 중앙값은 136 ms 짧았고, 동기화 포함 쓰기는 56 MiB/s 높았습니다. `remu`의 대기 PSS는 11.8 MiB 작았으며 SHA-256 처리 시간은 비슷했습니다.
