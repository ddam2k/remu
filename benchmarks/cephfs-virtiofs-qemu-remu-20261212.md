# CephFS VirtIO-fs: QEMU와 remu 비교 — 2026-12-12

이 문서는 VirtIO-fs 성능 개선 전의 비교다. 병목 분석과 개선 후 결과는 [후속 측정](cephfs-virtiofs-optimization-20261212.md)에 있다.

두 노드에서 **같은 호스트 커널 CephFS 마운트**(`/var/lib/remu/cephfs/remu-share/vm-shared`)를 QEMU와 remu의 VirtIO-fs 장치로 각각 제공했다. 회차별 원시 측정값은 [JSON](cephfs-virtiofs-qemu-remu-20261212.json)에 기록했다.

## 시험 조건

- node-a와 node-b 각각 Alpine Linux 3.25 VM 1대, vCPU 1개, RAM 1 GiB, 같은 원본에서 복제한 4 GiB RAW 부트 이미지, 같은 게스트 커널·initrd·부트 인자, KVM 가속을 사용했다. QEMU 8.2.2와 remu 모두 VirtIO 블록 부트 디스크, 공유 `memfd` RAM, 별도 `virtiofsd` 1.10.0을 사용했다. 게스트 NIC와 CephX 키는 없었다.
- 각 VM의 `virtiofsd`는 해당 호스트의 서비스 사용자(UID 1000)로 `--shared-dir /var/lib/remu/cephfs/remu-share/vm-shared --cache never --sandbox none`을 사용했다. 게스트는 `mount -t virtiofs remu-share /mnt/remu-share`로 연결했다.
- 32 MiB 순차 쓰기(`dd bs=1M count=32 conv=fsync`), 직후 같은 파일 읽기, 파일 50개 생성·각 파일 `sync`, 파일 50개 읽기·삭제를 노드별로 순서대로 3회 실행했다. 표는 명령 송신부터 게스트 완료 표시까지 호스트 단조 시계로 잰 **중앙값(초)**이다. 낮을수록 빠르다.
- 두 VM에서 상대 노드의 표시 파일을 읽고 내용을 확인했다. 마지막에는 두 노드가 동시에 서로 다른 32 MiB 파일을 쓰고 `fsync`했다. 파일 I/O 오류는 없었다.

## 결과

| 노드 | 작업 | QEMU | remu |
| --- | --- | ---: | ---: |
| node-a | 32 MiB 쓰기·fsync | 0.269 | 0.407 |
| node-a | 32 MiB 읽기 | 0.081 | 0.226 |
| node-a | 파일 50개 생성·동기화 | 1.766 | 1.956 |
| node-a | 파일 50개 읽기·삭제 | 1.475 | 1.702 |
| node-b | 32 MiB 쓰기·fsync | 3.139 | 3.430 |
| node-b | 32 MiB 읽기 | 0.056 | 0.220 |
| node-b | 파일 50개 생성·동기화 | 4.060 | 4.591 |
| node-b | 파일 50개 읽기·삭제 | 2.141 | 2.346 |

32 MiB 쓰기의 중앙값 처리량은 node-a에서 QEMU 119.0 MiB/s, remu 78.6 MiB/s이고 node-b에서 QEMU 10.2 MiB/s, remu 9.3 MiB/s다. 두 노드 동시 쓰기 1회는 node-a QEMU 0.235초·remu 1.093초, node-b QEMU 3.487초·remu 3.334초였다. 동시 쓰기 1회는 반복값이 없어 일반적인 성능 차이로 해석하지 않는다.

## 해석과 운영 확인

remu의 VirtIO-fs 구현은 두 노드에서 게스트 읽기·쓰기와 교차 노드 파일 가시성을 확인했다. 기존 9P 서버 의존성을 제거한 뒤 `remu-diod.service`를 중지·삭제하고 `diod` 패키지를 제거했다. 이후 두 노드에 다시 VirtIO-fs VM을 띄워 상대 노드 파일 읽기가 정상임을 확인했다.

읽기는 직전에 쓴 파일을 대상으로 해 호스트·게스트 캐시가 데워진 값이다. 모드 순서는 QEMU 다음 remu였고, 캐시를 강제로 제거하지 않았다. QEMU는 직렬 Unix 소켓, remu는 콘솔 API로 명령을 전달했으므로 작은 작업에는 제어 경로 시간도 포함된다. node-b QEMU 쓰기는 1회차 5.198초, 다음 두 회차 3.112·3.139초로 변동했다. 이 수치는 현재 구성의 **종단 간 성능**이며 VirtIO-fs 장치 구현의 순수 처리 시간만 분리한 값은 아니다.

`remu`의 `shared_folder: "remu-share"`는 이제 VirtIO-fs 장치를 뜻한다. 게스트에는 `virtiofs` 드라이버가 필요하고, 호스트에는 `virtiofsd` 패키지와 CephFS 마운트가 필요하다. QEMU 실행 파일은 remu 운영 경로에 포함되지 않는다. VM 스냅샷은 외부 CephFS 상태를 담지 않으므로 이 장치가 달린 VM에서는 지원하지 않는다. 설정 방법은 [CephFS 공유 폴더 문서](../docs/cephfs-shared-folder.md)를 따른다.
