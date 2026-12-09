# Alpine의 OpenRC 이전 부팅 지연

## 추적 결과

직전 시험의 3,426ms 부팅은 OpenRC 첫 출력까지 2,750ms가 걸렸습니다. 같은 RAW 디스크, 커널, initrd와 쓰기 시험 순서로 다시 실행하고 KVM 트레이스와 Alpine 커널 로그를 수집했습니다. 전체 KVM 추적을 켠 직전 remu 25회와 OpenRC가 늦을 때만 고빈도 추적을 켠 20회의 최댓값은 각각 1,602ms와 1,542ms였습니다. 대형 페이지 A/B 중 직전 remu에서 2,158ms 부팅을 포착했습니다. [직전 결과](tail-and-storage-wsl2.md)

| 구간 | 일반 부팅 | 지연 부팅 |
| --- | ---: | ---: |
| 호스트 요청부터 첫 커널 가상 주소 실행까지 | 287ms | 328ms |
| 게스트 커널 로그의 `Run /init` | 277ms | 414ms |
| 게스트 파티션 인식부터 ext4 복구 시작까지 | 162ms | 385ms |
| ext4 로그 복구 | 20ms | 30ms |
| 호스트 요청부터 첫 OpenRC 출력까지 | 857ms | 1,351ms |
| 호스트 요청부터 로그인 프롬프트까지 | 1,471ms | 2,158ms |

지연 실행에서 늘어난 시간은 커널 초기화 및 initramfs의 루트 장치 탐색·마운트 준비 구간에 걸쳐 있었습니다. 사용한 Alpine initrd의 `/init`은 `nlplug-findfs`로 루트 장치를 찾은 후 마운트합니다. 이 실행의 WSL2 전체 I/O 압력 증가는 0.27ms였습니다. 커널 진입 전의 중첩 페이지 폴트는 일반 실행과 지연 실행에서 각각 19,105회였습니다. 이 두 실행으로 확인되는 것은 2,158ms 부팅의 지연 구간과 평소에도 반복되는 초기 메모리 매핑 비용입니다. [Alpine initramfs 초기화](https://github.com/alpinelinux/mkinitfs/blob/master/initramfs-init.in)

## 초기 메모리 매핑 개선

직접 커널 부팅의 익명 게스트 RAM에서 2 MiB 경계에 맞는 주소 범위에 `MADV_HUGEPAGE`를 적용했습니다. 호스트가 대형 페이지를 제공하면 KVM이 그 단위로 게스트 RAM을 매핑할 수 있습니다. 대형 페이지를 할당할 수 없는 경우에는 일반 페이지로 계속 부팅합니다. [Linux KVM MMU](https://docs.kernel.org/virt/kvm/x86/mmu.html), [Linux 6.6 THP](https://docs.kernel.org/6.6/admin-guide/mm/transhuge.html)

같은 바이너리에 대형 페이지 힌트만 변경한 9회씩의 A/B에서 로그인 중앙값이 1,482ms에서 1,267ms로 줄었습니다. 대표 한 쌍에서 첫 커널 가상 주소 실행 전 중첩 페이지 폴트는 19,105회에서 42회로, 로그인까지의 전체 중첩 페이지 폴트는 32,150회에서 821회로 줄었습니다. 최종 Rust 빌드에서도 커널 진입 전 42회와 로그인까지 817~821회를 확인했습니다. [KVM 구간별 추적 요약](openrc-kvm-trace-wsl2.csv)

## Firecracker 부팅 비교

Ubuntu 24.04 WSL2, AMD Ryzen 7 8845HS, KVM 호스트 커널 `6.6.87.2-microsoft-standard-WSL2`에서 같은 Alpine 3.25의 `7.3.8-0-virt` 커널, initrd와 새 RAW 디스크 사본을 사용했습니다. 각 사본을 타이머 시작 전에 `fsync`했습니다. 1 vCPU, 512 MiB RAM, 네트워크 비활성화 조건이었습니다. 세 빌드를 순서가 돌아가도록 각각 48회 실행했고 예열 1회는 별도로 진행했습니다. p95는 근접 순위 방식의 46번째 표본입니다.

remu는 VM 생성 요청, Firecracker v1.18.0은 사전 구성한 VM의 `InstanceStart` 요청부터 시리얼 프롬프트까지 잰 값입니다. OpenRC 출력이 1,200ms까지 관측되지 않은 실행에는 KVM 추적을 시작하도록 설정했습니다.

| 지표 | 직전 remu | 개선 remu | Firecracker v1.18.0 |
| --- | ---: | ---: | ---: |
| 시리얼 로그인까지, 중앙값 | 1,460.7ms | 1,275.9ms | 1,509.7ms |
| 시리얼 로그인까지, p95 | 1,579.0ms | 1,357.0ms | 1,647.4ms |
| 시리얼 로그인까지, 최댓값 | 1,626.6ms | 1,418.4ms | 3,174.4ms |
| 첫 OpenRC 출력까지, 중앙값 | 866.6ms | 689.5ms | 858.9ms |
| 첫 OpenRC 출력까지, p95 | 923.3ms | 728.6ms | 940.9ms |

최종 비교에서 Firecracker는 31번째 실행에 3,174ms를 기록했습니다. OpenRC는 998ms에 시작했고 이후 로그인까지 2,176ms가 걸렸습니다. 앞선 remu 3,426ms 기록은 지연이 OpenRC 전에 집중됐습니다. 이번 재현과 최종 비교에서 remu의 3초대 실행을 포착하지 못해 그 기록의 정확한 원인은 미확인입니다.

[부팅 측정 원본](openrc-boot-wsl2.csv)

## 회귀 검증

Alpine 전체 통합 테스트에서 SeaBIOS·OVMF, IDE·ATAPI·VirtIO, REST·CLI 수명 주기, NAT·TAP·릴레이 및 전체·증분 스냅샷을 검증했습니다. 이전 빌드의 증분 스냅샷 복원, Rust 단위 테스트, Clippy와 릴리스 빌드도 통과했습니다. [Alpine 통합 테스트](../tests/alpine.py)
