# CephFS 공유 폴더: QEMU 9P와 remu 9P 비교 — 2026-12-12

이 문서는 VirtIO-fs 구현 전의 역사적 측정이다. 현재 remu는 9P를 제거하고 VirtIO-fs를 사용한다. [현재 구현의 QEMU 비교](cephfs-virtiofs-qemu-remu-20261212.md)를 참조한다.

## 비교 대상

두 제품 모두 node-a와 node-b에 이미 마운트된 **같은 CephFS `remu-share/vm-shared` 디렉터리**를 게스트에 VirtIO 9P 장치로 제공했다. 게스트에는 CephX 키나 Ceph 네트워크 연결을 주지 않았다.

| 항목 | QEMU | remu |
| --- | --- | --- |
| 게스트 장치 | `virtio-9p-pci` | remu VirtIO 9P |
| 호스트 9P 서버 | QEMU 내장 `-fsdev local,security_model=none` | `diod` Unix 소켓 |
| 서버 파일 접근 | QEMU 프로세스, 호스트 UID 1000 | `diod` 프로세스, 호스트 UID 1000 |
| 하위 파일시스템 | 호스트 커널 CephFS 마운트 | 동일한 호스트 커널 CephFS 마운트 |

따라서 이 결과는 **QEMU 내장 9P 경로와 remu + diod 9P 경로 전체**의 비교다. QEMU의 `-fsdev proxy`는 `diod`의 일반 9P 소켓과 다른 프록시 프로토콜을 사용하므로 동일한 서버 프로세스를 두 제품에 연결한 시험은 아니다. QEMU의 `local` 백엔드와 VirtIO 9P 장치 사용법은 [QEMU 8.2 옵션 문서](https://qemu.googlesource.com/qemu/+/refs/tags/v8.2.8/qemu-options.hx)에 설명되어 있다.

## 동일하게 맞춘 조건

- 두 노드 각각 Alpine Linux 3.25 VM 1대. vCPU 1개, RAM 1 GiB, 같은 원본에서 복제한 4 GiB RAW 부트 이미지, 같은 Alpine 커널·initrd·부트 인자, NIC 없음, KVM 가속. QEMU는 `pc-i440fx-8.2`, `-cpu host`, VirtIO 블록 디스크를 사용했다. remu도 VirtIO 블록 디스크와 직접 커널 부팅을 사용했다.
- QEMU 버전은 두 노드 모두 8.2.2이며 Ubuntu 패키지 수정 버전은 node-a `0ubuntu1.18`, node-b `0ubuntu1.20`이었다.
- 두 게스트 모두 `version=9p2000.L,trans=virtio,cache=none,access=any,msize=65536`을 요청했다. remu에는 `diod` export 경로를 가리키는 `aname`을 추가했다. 요청 크기는 같게 지정했지만 두 서버의 내부 구현과 실제 협상 방식까지 동일하다고 가정하지 않는다.
- 32 MiB 순차 쓰기(`dd bs=1M count=32 conv=fsync`), 같은 파일의 32 MiB 읽기, 파일 50개 생성·동기화, 파일 50개 읽기·삭제를 노드별로 순서대로 3회 실행했다. 값은 명령 송신부터 게스트 완료 표시까지 호스트 단조 시계로 잰 **중앙값(초)**이다. 낮을수록 빠르다.
- QEMU는 직렬 소켓, remu는 콘솔 API로 명령을 전달했다. 특히 작은 파일 측정에는 이 제어 경로의 왕복 시간이 포함된다. 호스트·게스트 캐시를 제거하지 않았으며 QEMU 측정 뒤 remu를 측정했다. 두 제품 모두 각 노드 VM에서 상대 노드 파일을 읽었고, 마지막에 두 노드가 동시에 서로 다른 파일에 32 MiB씩 썼다.

회차별 원시 측정값은 [JSON 파일](cephfs-qemu-remu-20261212.json)에 기록했다.

## 결과

| 노드 | 작업 | QEMU | remu | 해석 |
| --- | --- | ---: | ---: | --- |
| node-a | 32 MiB 쓰기·fsync | 0.629 | 1.522 | QEMU 2.42배 빠름 |
| node-a | 32 MiB 읽기 | 0.354 | 1.040 | QEMU 2.94배 빠름 |
| node-a | 파일 50개 생성·동기화 | 2.169 | 1.990 | 거의 비슷함 |
| node-a | 파일 50개 읽기·삭제 | 1.602 | 2.109 | QEMU 1.32배 빠름 |
| node-b | 32 MiB 쓰기·fsync | 4.085 | 5.800 | QEMU 1.42배 빠름 |
| node-b | 32 MiB 읽기 | 0.945 | 2.534 | QEMU 2.68배 빠름 |
| node-b | 파일 50개 생성·동기화 | 6.983 | 4.494 | remu 1.55배 빠름 |
| node-b | 파일 50개 읽기·삭제 | 3.016 | 2.700 | remu 1.12배 빠름 |

32 MiB 기준 중앙값 처리량은 node-a에서 QEMU 쓰기 50.9 MiB/s·읽기 90.4 MiB/s, remu 쓰기 21.0 MiB/s·읽기 30.8 MiB/s다. node-b에서는 QEMU 쓰기 7.8 MiB/s·읽기 33.9 MiB/s, remu 쓰기 5.5 MiB/s·읽기 12.6 MiB/s다. node-b의 쓰기 시간은 각 회차 변동이 커서 단일 수치로 일반화하기 어렵다.

두 노드가 동시에 쓴 1회 시험에서는 QEMU node-a 0.597초·node-b 4.004초, remu node-a 1.435초·node-b 5.701초였다. 양쪽 제품 모두 상대 노드가 쓴 표시 파일의 내용을 확인했고 9P I/O 오류는 없었다.

`msize`를 지정하지 않은 1차 시험에서도 큰 파일 읽기의 QEMU 우세와 node-b 작은 파일 생성의 remu 우세가 같은 방향으로 나타났다. 위 표는 64 KiB 요청 크기를 명시한 재시험 값이다.

## 결론과 범위

큰 파일 읽기·쓰기는 QEMU 내장 9P 서버가 이 환경에서 더 빨랐다. remu가 node-b에서 작은 파일 생성·동기화에 앞선 것은 작업 종류에 따라 9P 서버와 CephFS 메타데이터 경로의 비용이 달라짐을 보여 준다. 이 시험만으로 차이를 특정 함수나 큐 구현 하나에 귀속할 수는 없다. 다음 remu 개선을 검토한다면 9P 요청별 지연, `diod` 처리 시간, 호스트 CephFS 호출 시간을 나눠 측정해야 한다.

이 수치는 **Proxmox의 CephFS 성능 측정이 아니다.** Proxmox의 CephFS 스토리지 플러그인은 기본적으로 호스트 커널 클라이언트로 마운트하며 ISO·백업·템플릿·설정 조각을 저장한다. VM 블록 디스크에는 보통 RBD를 사용한다. [Proxmox CephFS 문서](https://pve.proxmox.com/pve-docs/pve-admin-guide.pdf#page=188), [스토리지 기능 표](https://pve.proxmox.com/pve-docs/pve-admin-guide.pdf#page=190)
