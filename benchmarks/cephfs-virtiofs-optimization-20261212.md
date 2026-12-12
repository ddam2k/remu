# remu VirtIO-fs 병목 분석과 개선 — 2026-12-12

이 문서는 당시의 **호스트 CephFS 마운트와 독립 `virtiofsd`** 구성을 측정한 기록이다. 현재 `remud` 내장 `libcephfs` 백엔드의 성능 측정값은 아니다. 현재 설치 방법은 [CephFS 공유 폴더 문서](../docs/cephfs-shared-folder.md)를 따른다.

초기 [QEMU 비교](cephfs-virtiofs-qemu-remu-20261212.md)의 시간에는 게스트 파일 작업 외에 서로 다른 콘솔 제어 경로가 포함됐다. QEMU는 직렬 Unix 소켓을, remu는 클러스터 HTTP API를 통해 명령과 완료 표시를 주고받았다. 초기 remu 측정 스크립트는 콘솔을 100ms 간격으로 조회했다. 이 차이를 분리하기 위해 게스트의 `/proc/uptime`을 작업 전후에 읽고 **게스트 내부 작업 시간**을 측정했다.

장치 경로에서도 차이를 확인했다. QEMU는 VirtIO-fs의 간접 디스크립터·`EVENT_IDX`·modern VirtIO 기능 비트(28·29·32)를 협상하고, 설정·hiprio·요청 큐에 별도 MSI-X 벡터를 사용했다. 이전 remu는 비트 28·32만 협상했고, 블록 디스크와 VirtIO-fs가 IRQ 10을 공유했다. 큐 알림도 매번 KVM MMIO exit를 거쳐 remu가 eventfd를 썼다.

remu에는 KVM `ioeventfd`로 큐 알림을 `virtiofsd`에 직접 전달하는 경로, 백엔드가 지원할 때 `EVENT_IDX` 협상, VirtIO-fs용 MSI-X 벡터 3개와 KVM `SIGNAL_MSI` 전달을 추가했다. 게스트에서 새 벡터가 `virtio1-config`, `virtio1-hiprio`, `virtio1-requests.0`으로 등록된 것을 확인했다. 호스트의 CephFS 마운트와 `virtiofsd --cache never` 구성은 동일하다.

## 측정 조건

- node-a와 node-b에서 각각 Alpine Linux 3.25 VM, vCPU 1개, RAM 1 GiB, 같은 원본의 RAW 부트 디스크, 같은 호스트 CephFS `remu-share/vm-shared` export를 사용했다. 게스트 NIC와 CephX 키는 없었다.
- 32 MiB 쓰기·`fsync`, 직후 읽기, 작은 파일 50개 생성·개별 `sync`, 50개 읽기·삭제를 각각 3회 실행했다. 아래 값은 **게스트 내부 시간 중앙값(ms)**이며 `/proc/uptime`의 10ms 단위로 기록했다. 낮을수록 빠르다.
- 이전 remu 빌드와 최종 빌드를 순차적으로 시험했다. 최종 QEMU·remu 시험에서는 두 VM을 함께 띄우고 회차별 순서를 번갈아 실행했다. CephFS 캐시는 강제로 비우지 않았다. 회차별 게스트·호스트 시간과 `ioeventfd`만 적용한 단계, `EVENT_IDX`까지 적용한 단계의 원시값은 [JSON](cephfs-virtiofs-optimization-20261212.json)에 있다.

| 노드 | 작업 | 이전 remu | 개선 remu | QEMU 동시 비교 |
| --- | --- | ---: | ---: | ---: |
| node-a | 32 MiB 쓰기·fsync | 200 | 180 | 190 |
| node-a | 32 MiB 읽기 | 40 | 20 | 10 |
| node-a | 파일 50개 생성·동기화 | 980 | 880 | 910 |
| node-a | 파일 50개 읽기·삭제 | 750 | 600 | 560 |
| node-b | 32 MiB 쓰기·fsync | 3540 | 3300 | 3240 |
| node-b | 32 MiB 읽기 | 20 | 10 | 10 |
| node-b | 파일 50개 생성·동기화 | 4470 | 4250 | 4120 |
| node-b | 파일 50개 읽기·삭제 | 2340 | 2210 | 2130 |

node-a의 작은 파일 읽기·삭제는 750→600ms로 20% 줄었다. node-b는 2340→2210ms로 약 6% 줄었다. 쓰기는 node-a에서 200→180ms, node-b에서 3540→3300ms였지만, 단일 OSD와 node-b의 네트워크 CephFS 쓰기 변동이 있어 이 차이를 장치 최적화만의 효과로 단정하지 않는다. 중간 단계의 결과도 일관된 개선을 보이지 않았다. 세 가지 변경을 함께 적용한 최종 경로가 작은 파일 작업에서 가장 안정적으로 QEMU에 접근했다.

호스트에서 본 최종 무작업 명령의 중앙값은 node-a에서 QEMU 90ms·remu 151ms, node-b에서 61ms·147ms였다. 게스트 내부 작업은 모두 0~10ms였다. 따라서 초기 비교에서 remu에 붙은 고정 지연의 상당 부분은 저장장치 작업이 아닌 콘솔 API·조회 경로다. 최종 측정에서도 이 제어 경로는 다르므로 호스트 시간으로 순수 VirtIO-fs 성능을 판단하지 않는다.

최종 빌드에서 두 노드의 VirtIO-fs VM이 마운트·읽기·쓰기 및 서로가 쓴 파일 읽기를 완료했다. 공유 폴더 없는 VM 경로와 단위 테스트도 확인했다. QEMU의 MSI-X 전달은 여전히 더 최적화된 구현일 수 있고, node-a의 작은 파일 읽기·삭제에는 40ms 차이가 남았다. 이번 결과의 반복 수는 3회이며 콜드 캐시 성능이나 장기 부하를 나타내지 않는다.
