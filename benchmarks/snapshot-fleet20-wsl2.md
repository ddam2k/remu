# Alpine VM 20대 전체 스냅샷 복원 비교

## 조건과 측정 기준

remu `002eac0`과 Firecracker v1.18.0을 Ubuntu 24.04 WSL2, KVM 호스트 커널 `6.6.87.2-microsoft-standard-WSL2`, 16개 논리 CPU에서 실행했습니다. 양쪽 모두 이전 동시 부팅 시험과 같은 Alpine 3.25 설치 이미지, `7.3.8-0-virt` 커널과 initrd, VM당 1 vCPU와 512 MiB RAM, 네트워크 비활성화 조건을 사용했습니다. remu는 서버 프로세스 하나가 20대를 관리했고, Firecracker는 VM마다 별도 프로세스를 사용했습니다. [이전 동시 부팅 시험](fleet20-boot-wsl2.md)

각 엔진에서 로그인한 셸의 환경 변수와 디스크의 마커 파일을 설정하고 `sync`한 뒤 VM을 일시정지해 전체 스냅샷을 생성했습니다. 같은 엔진의 20개 복제본이 같은 저장 상태와 메모리 파일을 공유했습니다. 각 그룹 시작 전에 메모리 파일을 읽어 Linux 페이지 캐시를 예열했습니다. 번갈아 순서를 바꿔 엔진별로 6회 실행했습니다.

- **복원 및 응답** VMM API를 준비하고 20개 요청을 동시에 보낸 시점부터 마지막 복제본이 시리얼 명령에 응답할 때까지입니다. 명령이 저장된 셸 변수와 가상 디스크의 마커를 모두 읽어야 준비 완료로 집계했습니다.
- **프로비저닝 포함** 쓰기 가능한 디스크 준비와 VMM API 준비 시간을 앞의 복원 구간에 더했습니다. Firecracker v1.18.0의 스냅샷에는 블록 디스크 파일이 따로 있으므로, 이 ext4 환경에서 `cp --sparse=always --reflink=auto`와 `fsync`로 디스크 사본 20개를 준비했습니다. 각 프로세스는 별도 작업 디렉터리의 같은 상대 경로를 사용했습니다. remu는 읽기 전용 기반 디스크에 VM별 쓰기 오버레이를 복원 요청 중에 열었습니다. [Firecracker v1.18.0 스냅샷 API](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/snapshot-support.md#loading-snapshots)
- **CPU와 메모리** CPU 시간은 각 엔진의 Linux cgroup에서 읽었습니다. 마지막 응답 후 5초 대기하고 5초간 유휴 CPU를 측정했습니다. 메모리는 20대 VMM의 PSS를 합산했습니다. PSS는 공유 페이지를 비례 배분합니다. [Linux cgroup v2](https://docs.kernel.org/6.6/admin-guide/cgroup-v2.html), [Linux procfs PSS](https://docs.kernel.org/6.6/filesystems/proc.html)

## 결과

| 지표 · 6회 중앙값 | remu | Firecracker 1.18.0 |
| --- | ---: | ---: |
| 마지막 VM 재개까지 | 105.0ms | 34.5ms |
| 첫 게스트 응답까지 | 172.5ms | 119.1ms |
| 20대 모두 게스트 응답까지 | 237.2ms | 164.7ms |
| 게스트별 응답 지연 p95 | 232.3ms | 161.8ms |
| 복원 CPU 총량 | 1.81 코어·초 | 2.00 코어·초 |
| 유휴 CPU 합계 · 논리 코어 1개 기준 | 7.02% | 6.72% |
| 유휴 VMM 메모리 합계(PSS) | 73.4 MiB | 83.2 MiB |
| 유휴 cgroup 메모리 합계 | 66.3 MiB | 77.4 MiB |
| 쓰기 가능한 디스크 준비 | 0.000초 | 7.267초 |
| 디스크 및 API 준비부터 20대 응답까지 | 0.263초 | 7.617초 |
| 디스크 사본의 파일시스템 할당량 | 0.0 MiB | 2,504.8 MiB |
| 전체 RAM 스냅샷 파일의 할당량 | 97.3 MiB | 512.0 MiB |

디스크와 API를 준비한 뒤 20대 응답까지의 중앙값은 Firecracker가 72.5ms 짧았습니다. 그 구간의 복원 CPU 총량은 remu가 9.1% 낮았고, 유휴 PSS는 9.9 MiB 작았습니다. 20대 응답 시간의 관측 범위는 remu 214.2~257.6ms, Firecracker 154.4~315.6ms였습니다.

프로비저닝 측정에서는 Firecracker의 디스크 사본 준비가 중앙값 7.267초를 차지했습니다. 시험 파일시스템에서 reflink를 시도했을 때 지원되지 않아 희소 파일을 실제로 복사했습니다. 이 구간의 결과에는 해당 디스크 복제 방식의 비용이 포함됩니다.

양쪽 모두 첫 회차의 20대에 서로 다른 셸 변수와 디스크 값을 기록한 뒤 각 복제본에서 고유 값을 읽었습니다. 기존 단일 VM 직접 부팅 벤치마크도 양쪽에서 재실행해 확인했습니다.

[반복 측정 CSV](snapshot-fleet20-wsl2.csv), [벤치마크 스크립트](../tools/benchmark_snapshot_fleet.py)

## 재현

Linux KVM과 쓰기 가능한 cgroup v2 상위 디렉터리가 필요합니다. 스크립트는 설치 디스크 사본에서 로그인 정보를 사용해 템플릿을 만들고 시험이 끝나면 테스트 VM과 임시 사본을 정리합니다.

```bash
python3 tools/benchmark_snapshot_fleet.py --remud /path/to/remud --firecracker /path/to/firecracker \
  --disk /path/to/alpine.img --profile /path/to/alpine.img.boot.json \
  --password-file /path/to/login-secret --csv snapshot-fleet20.csv
```
