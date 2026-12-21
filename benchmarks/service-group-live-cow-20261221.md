# 서비스 그룹 실행 상태 CoW 검증 (2026-12-21)

## 환경 및 배포 상태

- 실제 KVM 호스트 `node-b`(WSL2)에서 독립적인 PostgreSQL 컨테이너와 Linux 네트워크 네임스페이스를 사용하여 신규 `combined` 테스트 클러스터를 실행했다.
- 기존 설치 바이너리로 만든 테스트 DB를 신규 릴리스 바이너리로 재기동하여 스키마 버전 28 마이그레이션을 검증했다.
- 운영 `remu` 클러스터는 노드 2대 모두 ready, VM 0대, 서비스 그룹 0대다. 컨트롤러 `node-a`(10.1.0.4)는 기존에 기록된 호스트 키를 확인했으나 SSH 공개키 인증이 거절됐다. 기존 컨트롤러는 신규 스케일 API에 404를 반환한다. 따라서 운영 클러스터에 새 바이너리를 설치하거나 재시작하지 않았다.
- `node-b`의 기존/신규 `remud`, `remu` 바이너리는 `/var/tmp/remu-live-cow-release.j7g6b1pe`에 백업 및 준비했다. 검증 완료 신규 `remud` SHA-256은 `66de06be326aba76506e1d77adf64e83032319640c236d3db3f81c31131ace7b`이다.

## 테스트 결과

| 항목 | 결과 |
| --- | --- |
| 기존 릴리스 DB를 신규 버전으로 마이그레이션 | PASS (버전 28) |
| 512 MiB RAM, 128 MiB 디스크, 1 vCPU 최초 VM 부팅 | PASS |
| HTTP 헬스체크 성공 후 자동 스냅샷 | PASS |
| 최초 VM 동일 ID 및 IP 재실행 | PASS |
| 고정 리플리카 1 → 3 확장 | PASS |
| 세 VM의 동일 스냅샷 및 애플리케이션 PID 453 | PASS |
| 세 VM에서 128 MiB RAM 전체 페이지 읽기 및 체크섬 확인 | PASS |
| RAM `MAP_PRIVATE` 매핑 3개가 동일 inode 공유 | PASS (1311809) |
| 디스크 베이스 파일 3개 핸들이 동일 inode 공유 | PASS (1311810) |
| 복제본에 RAM 16 MiB, 디스크 4 MiB 별도 쓰기 | PASS |
| 원본/복제본 RAM 및 디스크 값 42/17/29 격리 | PASS |
| 리플리카 3 → 1 축소, 원본 및 스냅샷 유지 | PASS |
| 리플리카 1 → 2 재확장, 동일 스냅샷의 원래 값 복원 | PASS |
| 실행 중 자동 스냅샷 수동 삭제 거부 | PASS (409) |
| 그룹 삭제와 자동 스냅샷 회수 | PASS |

### 공유 자원과 변경분

세 VM에서 서비스가 사용하는 128 MiB 전체 페이지를 읽고, 복제본 두 대에 서로 다른 값을 기록한 후 VM별 PSS와 디스크 오버레이 할당량을 확인했다.

| VM | RAM 첫 값 | Disk 첫 값 | RAM PSS | RAM 개별 페이지 | Disk 개별 할당 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 원본 | 42 | 42 | 63.72 MiB | 3.06 MiB | 0 MiB |
| 복제본 1 | 17 | 17 | 68.04 MiB | 23.10 MiB | 4 MiB |
| 복제본 2 | 29 | 29 | 68.27 MiB | 23.18 MiB | 4 MiB |
| 합계 | | | 200.03 MiB | 49.34 MiB | 8 MiB |

세 VM의 설정 RAM 합계는 1,536 MiB다. PSS는 실제로 매핑된 페이지의 비례 상주량이므로 미접근 메모리 영역은 별도 실제 사용량으로 해석해야 한다. 동일 RAM 파일 inode 및 `rw-p` 매핑, 전체 페이지 읽기, 쓰기 격리, 디스크 오버레이의 독립 할당을 함께 검증하여 CoW를 확인했다. 축소 중 두 VM의 `/proc/<remud>/smaps`에서도 동일 RAM inode에 `Shared_Clean` 132.68 MiB가 관찰됐다.

### 발견한 문제 및 수정

RAM 128 MiB를 읽는 헬스체크로 부하를 높였을 때 복원된 VM의 TCP 연결은 성공했으나 HTTP 헬스체크가 시간 초과되는 현상을 확인했다. 노드의 헬스체크 Unix 소켓이 블로킹 모드라 VirtIO TCP 펌프가 게스트 응답을 기다리며 실행을 지연시켰다. `src/server/node.rs`에서 소켓 양쪽을 논블로킹으로 바꾼 뒤 동일 부하에서 전체 수명주기 재시험을 통과했다.

최종 실행 디렉터리: `/var/tmp/cow-test-3732407a-517yk55w`

최종 로그: `/var/tmp/remu-live-cow-final-20261221.log`

테스트 코드: [서비스 그룹 KVM 시험 실행기](../.local/live-cow-e2e.py), [게스트 RAM/디스크 검증 서비스](../.local/live-cow-service.c)

## 운영 클러스터 `node-b` 배포 및 검증

`master`에 `dd00edf332c336b6072f7e512b8b791627abd229`를 머지하고 푸시했다. 커밋을 별도 작업 디렉터리에 내보내 릴리스 빌드를 수행한 뒤, `combined` 역할로 실행되는 운영 `node-b`의 `remud`와 `remu`만 교체했다. `node-a`에는 바이너리를 배포하거나 서비스를 재시작하지 않았다. 배포 직후 두 노드 모두 ready 상태였다.

- 설치 및 실행 중인 `remud` SHA-256: `d84c6e17f1769ec5c30d671b60b914f174f2e42b3a7fd1abbd828ff00b76897c`
- 기존 바이너리 백업: `/var/tmp/remu-node-b-master-backup-qi6g4ynw`
- 운영 클러스터: `remu`, 테스트 그룹: `cow-test-bd6c5343`, 실행 노드: `node-b`
- 자동 스냅샷: `snap-bdab425d66bd66477c6b75f02db8175f`, RAM 기반 inode: `1299052`, 디스크 기반 inode: `1299053`

| 검증 항목 | 결과 |
| --- | --- |
| HTTP 헬스체크 성공 후 자동 스냅샷, 최초 VM 동일 ID/IP로 복원 | PASS |
| 리플리카 1 → 3, 전원 준비 상태, 동일 애플리케이션 PID 454 | PASS |
| 512 MiB RAM 매핑 3개가 하나의 inode를 `MAP_PRIVATE`로 공유 | PASS |
| 128 MiB 디스크 기반 파일 핸들 3개가 하나의 inode를 공유 | PASS |
| 복제본별 RAM 16 MiB 및 디스크 4 MiB 쓰기 격리 | PASS |
| 리플리카 3 → 1 축소, 원본과 스냅샷 보존 | PASS |
| 리플리카 1 → 2 재확장, 초기 상태 복원 | PASS |
| 그룹 사용 중 자동 스냅샷 삭제 요청 거절 | PASS (409) |
| 그룹 삭제 후 자동 스냅샷 API 및 기반 파일 디렉터리 삭제 | PASS |
| 시험 후 클러스터 노드 2대 ready, VM 0대, 서비스 그룹 0개 | PASS |

복제본 두 대에 서로 다른 값을 기록한 직후의 측정 결과다. 게스트에서 128 MiB의 서비스 RAM 전체를 읽고 체크섬을 검증했다.

| VM | RAM 첫 값 | Disk 첫 값 | RAM PSS | RAM 개별 페이지 | Disk 개별 할당 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 원본 | 42 | 42 | 63.59 MiB | 2.92 MiB | 0 MiB |
| 복제본 1 | 17 | 17 | 67.83 MiB | 23.16 MiB | 4 MiB |
| 복제본 2 | 29 | 29 | 67.85 MiB | 23.13 MiB | 4 MiB |
| 합계 | | | 199.27 MiB | 49.21 MiB | 8 MiB |

관리 UI의 `PUT /api/remu/service-groups/{name}/scale` 프록시 허용 경로 누락을 발견해 추가했다. 인증된 관리자 요청은 전달하고, viewer와 CSRF 토큰 없는 요청은 차단하는 회귀 테스트를 포함해 Go 서버 테스트 전체를 통과했다. Vue 프로덕션 빌드와 `node-b` 관리 UI 배포도 성공했으며 Windows에서 `http://10.1.0.10:3400/login`의 HTTP 200 응답을 확인했다.

운영 검증용 게스트 콘솔 및 테스트 이미지: `/var/tmp/cow-test-bd6c5343-ku74ve1b`
