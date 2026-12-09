# Alpine VM 20대의 호스트 CPU와 메모리

## 측정 조건

AMD Ryzen 7 8845HS, 16개 논리 CPU, Ubuntu 24.04 WSL2와 호스트 커널 `6.6.87.2-microsoft-standard-WSL2`에서 측정했습니다. remu는 `15264cf`의 릴리스 빌드, Firecracker는 v1.18.0입니다. 두 그룹 모두 Alpine 3.25의 `7.3.8-0-virt` 커널과 initrd, VM별로 같은 RAW 디스크의 새 사본, 1 vCPU와 512 MiB RAM을 사용했습니다. VM에 설정한 RAM은 그룹당 총 10 GiB입니다. 네트워크는 껐습니다. 디스크 사본 준비와 동기화를 마친 뒤 측정을 시작했습니다.

remu 그룹은 REST 서버 프로세스 하나에서 20대를, Firecracker 그룹은 프로세스 20개에서 각 한 대를 관리했습니다. 그룹마다 시작 요청 20개를 동시에 제출하고 모든 시리얼 로그인 프롬프트의 출력을 확인했습니다. 그룹 실행 순서를 번갈아 바꾸면서 각각 4회 측정했습니다. 부팅 이후 5초간 안정화한 뒤 로그인 대기 상태에서 20초 동안 CPU를 측정했습니다. 이 구간에는 시리얼 폴링과 게스트 작업을 멈췄습니다.

## 결과

표는 구현별 4회의 중앙값입니다. 부팅 CPU와 소요 시간은 시작 요청부터 마지막 로그인 프롬프트까지입니다. 부팅 메모리 최고치는 VMM을 준비하는 구간부터 마지막 로그인 프롬프트까지의 값입니다. CPU 총량의 코어·초는 논리 CPU 하나 사용 시 1초당 1코어·초입니다. 유휴 CPU는 논리 CPU 하나를 100%로 놓은 그룹 합계입니다. 메모리의 PSS는 공유 페이지를 비례 배분한 VMM 프로세스의 상주 메모리 합계입니다. cgroup 메모리는 해당 그룹에 청구된 익명 메모리, 파일 캐시와 커널 메모리 등을 포함합니다. [Linux cgroup v2](https://docs.kernel.org/6.6/admin-guide/cgroup-v2.html), [Linux procfs의 RSS와 PSS](https://docs.kernel.org/6.6/filesystems/proc.html)

| 지표 | remu | Firecracker 1.18.0 |
| --- | ---: | ---: |
| 부팅 중 CPU 총량 | 190.70 코어·초 | 154.54 코어·초 |
| 부팅 중 평균 CPU | 15.57 코어 | 15.62 코어 |
| 20대 로그인 프롬프트까지 | 12.25초 | 9.75초 |
| 부팅 중 cgroup 메모리 최고치 | 2,732.5 MiB | 2,819.8 MiB |
| 유휴 CPU 합계 | 6.05% | 8.86% |
| 유휴 VMM PSS 합계 | 2,588.1 MiB | 2,715.9 MiB |
| 유휴 VMM RSS 합계 | 2,590.2 MiB | 2,766.5 MiB |
| 유휴 cgroup 메모리 합계 | 2,732.1 MiB | 2,820.4 MiB |
| 그중 익명 메모리 | 2,585.3 MiB | 2,713.1 MiB |
| 그중 커널 메모리 | 14.5 MiB | 24.3 MiB |
| 그중 파일 캐시 | 131.3 MiB | 81.9 MiB |

remu의 유휴 CPU 중앙값은 2.80%p 낮았고, PSS 합계는 127.8 MiB, cgroup 메모리는 88.3 MiB 작았습니다. 유휴 CPU 관측 범위는 remu 5.85~12.26%, Firecracker 5.94~13.20%였습니다. 두 그룹의 cgroup 스왑 사용량은 모두 0이었습니다.

20대 동시 부팅에서 remu의 CPU 총량 중앙값은 23.4% 높았고 마지막 로그인 프롬프트까지 2.50초 더 걸렸습니다. 부팅 소요 시간의 관측 범위는 remu 3.29~22.57초, Firecracker 3.47~19.41초였습니다. CPU 값은 Linux cgroup이 계상한 시간입니다. 개별 실행의 평균 회계값은 Firecracker 3회차에 16.33코어였습니다.

[측정 CSV](fleet20-wsl2.csv), [실행 스크립트](../tools/benchmark_fleet.py)

## 재현

Linux KVM과 CPU·메모리 회계가 활성화된 cgroup v2 상위 디렉터리에 쓰기 권한이 필요합니다. 기본값은 VM 20대, 구현별 4회, 512 MiB RAM, 1 vCPU입니다.

```bash
python3 tools/benchmark_fleet.py --remud /path/to/remud --firecracker /path/to/firecracker \
  --disk /path/to/alpine.img --profile /path/to/alpine.img.boot.json --csv fleet20.csv
```
