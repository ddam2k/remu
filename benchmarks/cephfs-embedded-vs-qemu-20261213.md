# 내장 CephFS remu와 호스트 마운트 QEMU 비교 — 2026-12-13

이 문서는 `FLUSH` 최적화 전 측정이다. 변경 후 결과는 [후속 측정](cephfs-flush-optimization-20261213.md)에 있다.

## 구성

- remu: 커밋 `2dbb17f`의 `remud`가 `libcephfs`로 `remu-share/vm-shared`를 직접 열고, 내장 VirtIO-fs 백엔드로 게스트에 제공한다. node-a와 node-b의 설치 바이너리 SHA-256은 모두 `715ae0f73005a5990e7ee19167bae761b88e1c1dd9f843aa44721b5cd0d447d8`이었다.
- QEMU: QEMU 8.2.2와 `virtiofsd` 1.10.0. 호스트 커널에 동일한 CephFS를 `noatime`으로 임시 마운트하고 `vm-shared`를 `virtiofsd --cache never --sandbox none`으로 export했다.
- 각 노드에서 Alpine Linux 3.25, kernel `7.3.8-0-virt`, vCPU 1개, RAM 1 GiB, 동일 원본에서 복제한 RAW 부트 이미지를 사용했다. 게스트 NIC는 없고 CephX 키를 게스트에 주지 않았다. QEMU와 remu는 별도 VM과 별도 시험 파일을 썼다.
- node-a 측정을 마친 뒤 node-b를 측정하여 두 노드의 작업량이 겹치지 않게 했다. 노드마다 QEMU와 remu VM을 함께 켜 두고 작업은 순차 실행했으며, 회차마다 실행 순서를 교차했다.

게스트에서 `/proc/uptime`으로 파일 작업 전후 시간을 10 ms 단위로 읽었다. 아래 값은 3회 **게스트 내부 시간 중앙값**이다. 호스트에서 관찰한 시간은 QEMU의 직렬 소켓과 remu의 HTTP 콘솔 API가 달라 파일시스템 성능 비교에 사용하지 않았다. 캐시는 강제로 비우지 않았다.

| 노드 | 작업 | QEMU 호스트 마운트 | remu 내장 CephFS | remu/QEMU |
| --- | --- | ---: | ---: | ---: |
| node-a | 32 MiB 쓰기 + `fsync` | 210 ms | 190 ms | 0.90배 |
| node-a | 직후 32 MiB 읽기 | 20 ms | 50 ms | 2.50배 |
| node-a | 작은 파일 50개 생성 + 개별 `sync` | 890 ms | 1,200 ms | 1.35배 |
| node-a | 작은 파일 50개 읽기 + 삭제 | 570 ms | 680 ms | 1.19배 |
| node-b | 32 MiB 쓰기 + `fsync` | 3,090 ms | 3,090 ms | 1.00배 |
| node-b | 직후 32 MiB 읽기 | 10 ms | 30 ms | 3.00배 |
| node-b | 작은 파일 50개 생성 + 개별 `sync` | 3,990 ms | 6,710 ms | 1.68배 |
| node-b | 작은 파일 50개 읽기 + 삭제 | 2,110 ms | 3,540 ms | 1.68배 |

32 MiB 동기 쓰기는 두 방식이 거의 같았다. 작은 파일 작업은 remu가 node-a에서 19~35%, node-b에서 68% 오래 걸렸다. 직후 읽기는 캐시가 개입하고 측정 시간이 10~50 ms에 불과해 배수보다 절대 차이(20~30 ms)를 봐야 한다. 이 비교만으로 차이가 remu의 VirtIO-fs 구현, `libcephfs`, 호스트 커널 CephFS의 캐시 정책 중 어디에서 발생하는지는 분리할 수 없다.

QEMU 측정에만 만든 호스트 CephFS 마운트는 양쪽 노드에서 해제했다. 측정 후 두 `remud` 서비스는 active, 클러스터 노드는 ready, 활성 VM은 각 0개였다. 운영용 호스트 CephFS 마운트는 만들지 않았다.

## 원시 데이터와 재현

- [회차별 게스트/호스트 시간 JSON](cephfs-embedded-vs-qemu-20261213.json)
- [측정 제어 스크립트](cephfs-embedded-vs-qemu-20261213.py), [QEMU 작업자](cephfs-qemu-host-worker-20261213.py)

스크립트는 두 노드에 `/tmp/remu-cephfs-qemu-bench/` 아래 동일한 게스트 kernel/initrd, 자동 로그인 가능한 같은 원본의 `qemu.img`와 `remu.img`, QEMU용 임시 CephFS 마운트 `mount/vm-shared`가 준비된 상태를 전제로 한다. QEMU 작업자를 두 노드의 `/tmp/qemu-vfs-worker-diagnose.py`에 복사하고 node-a에서 제어 스크립트를 실행했다. 제어 스크립트는 로컬 API token `/var/lib/remu/api.token`을 사용한다. 측정용 게스트는 작업 후 중지했다.
