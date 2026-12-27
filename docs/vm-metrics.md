# VM 자원 사용량

관리 UI의 VM 목록과 상세 화면은 실행 중인 VM의 자원 사용량을 주기적으로 갱신한다. `GET /v1/vms`와 `GET /v1/vms/{vm}`에서 아래 필드를 제공한다. 클러스터 API는 노드에서 수집한 값을 전달하므로 최대 수 초 늦을 수 있다.

| 필드 | 의미 | 제공 조건 |
| --- | --- | --- |
| `cpu_percent` | 할당된 vCPU 전체 시간 대비 최근 1초의 vCPU 실행 시간 | VM 실행 중 |
| `memory_used_bytes`, `memory_total_bytes`, `memory_percent` | 게스트의 `MemTotal - MemAvailable`과 `MemTotal` | 메모리 통계를 켜고 VirtIO balloon 드라이버 또는 Guest Agent가 응답한 경우 |
| `host_memory_resident_bytes` | `mincore`로 센 호스트에 상주하는 게스트 RAM 페이지 | VM 실행 중, 약 10초 간격 |
| `disk_allocated_bytes` | 연결된 RAW 파일과 임시 오버레이가 호스트 파일시스템에 할당한 블록 합계 | 연결된 모든 디스크가 RAW인 경우, 약 10초 간격 |
| `disk_bytes` | 게스트에 보이는 가상 디스크 용량 합계 | 디스크가 있는 VM |

호스트 상주 RAM에는 게스트의 페이지 캐시도 포함되며 게스트 프로세스가 사용한 메모리와 같지 않다. RAW 할당량은 게스트 파일시스템의 사용량과 다르다. RBD 이미지의 실제 할당량은 현재 제공하지 않는다. 기존 RBD 이미지는 fast-diff가 켜져 있지 않아 이미지 전체를 훑지 않고 빠르게 측정할 수 없기 때문이다. 혼합 RAW·RBD VM도 부분 합계를 전체 사용량처럼 보이지 않도록 `disk_allocated_bytes`를 생략한다.

x86-64에서는 VirtIO balloon 통계를 우선 사용한다. ARM64에서는 Guest Agent가 `/proc/meminfo`를 읽는다. 기존 VM은 중지 후 상세 화면의 **게스트 메모리 사용량 계측**을 켜고 **설정 저장**한 다음 다시 시작한다. ARM64는 Guest Agent도 활성화해야 한다.

## 프로세스

VM 관리 권한이 있는 사용자는 **VM 상세 → 프로세스**에서 PID, 프로세스 이름, 상태, CPU 사용률과 상주 메모리(RSS)를 확인할 수 있다. x86-64와 ARM64 Linux 게스트에서 VirtIO vsock 드라이버를 로드하고 Guest Agent를 실행한 뒤 VM의 `guest_agent` 옵션을 켠다.

`GET /v1/vms/{vm}/processes`는 실행 중인 VM에서 `total`, `processes`, `memory`를 반환한다. CPU는 두 측정 사이의 사용자·커널 실행 시간을 vCPU 1개 기준으로 표시하므로 다중 스레드 프로세스는 100%를 넘을 수 있다. 첫 측정과 새 프로세스는 CPU 값이 비어 있다. RSS에는 공유 페이지가 포함된다. 프로세스가 4096개를 넘으면 사용량이 높은 순으로 4096개까지 표시한다.

관리 화면은 3초마다 프로세스 목록을 조회한다. Guest Agent는 VMM이 메모리를 조회하는 동안 프로세스 목록에 마지막으로 VMM에 반환한 메모리 값을 함께 보낸다. 메모리 조회가 5초 이상 없으면 프로세스 목록 조회 시 3초 간격으로 메모리를 갱신한다. 커널 스레드 통계는 15초마다 수집해 마지막 측정값을 반환한다. 사용자 공간 프로세스 통계는 조회가 이어지는 동안 3초마다 갱신한다. CPU 사용률은 해당 프로세스의 실제 두 측정 사이 경과 시간을 기준으로 계산한다.
