# 내장 CephFS `FLUSH` 동기화 제거 — 2026-12-13

남은 읽기·삭제 지연의 요청별 분석과 일관성 검사 결과는 [후속 분석](cephfs-metadata-analysis-20261213.md)에 있다.

## 원인과 변경

기존 내장 CephFS 백엔드는 VirtIO-fs `FLUSH` 요청마다 `ceph_ll_fsync`를 호출했다. 게스트는 파일을 닫을 때도 `FLUSH`를 보내므로, 작은 파일을 쓰고 `sync`한 뒤 닫는 작업에서 명시적인 동기화 다음에 원격 동기화가 다시 일어났다. QEMU 비교 대상의 `virtiofsd` 1.10.0은 `FLUSH`에서 파일 디스크립터를 복제하고 닫으며, `FSYNC`에서만 `fsync`/`fdatasync`를 호출한다.

`src/cephfs.rs`의 `flush()`는 이제 유효한 파일 핸들인지 확인하고 성공을 반환한다. 명시적인 VirtIO-fs `FSYNC`와 flush 플래그를 가진 `RELEASE`의 `ceph_ll_fsync`는 유지했다. 따라서 게스트가 요청한 내구성 동기화는 그대로 수행한다.

## 검증

- `cargo build --release --bin remud` 성공. node-a와 node-b에 같은 바이너리(SHA-256 `41239935816b88866e82a7936cff34110a84be114b23c573d46aa24f5ba07190`)를 설치했다.
- 라이브 CephFS 통합 테스트 3개가 통과했다. inode 읽기·쓰기와 다른 CephFS 클라이언트의 가시성, export 루트 제한, 내장 vhost 연결을 확인했다.
- 이전 [비교 측정](cephfs-embedded-vs-qemu-20261213.md)과 같은 Alpine VM 이미지, vCPU 1개, RAM 1 GiB, QEMU 호스트 커널 CephFS 마운트 + `virtiofsd --cache never`, remu 내장 `libcephfs` 구성을 사용했다. 게스트 `/proc/uptime`의 10 ms 단위로 작업 시간을 기록했다. QEMU와 remu를 같은 노드에서 함께 실행하고 작업 순서를 교차했다. 아래 표는 각 측정의 3회 중앙값이다.

| 노드 | 작업 | 이전 QEMU | 이전 remu | 변경 후 QEMU | 변경 후 remu | remu/QEMU 이전→변경 후 |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| node-a | 32 MiB 쓰기 + `fsync` | 210 | 190 | 210 | 180 | 0.90→0.86배 |
| node-a | 파일 50개 생성 + 개별 `sync` | 890 | 1,200 | 1,670 | 1,630 | 1.35→0.98배 |
| node-a | 파일 50개 읽기 + 삭제 | 570 | 680 | 1,380 | 1,530 | 1.19→1.11배 |
| node-b | 32 MiB 쓰기 + `fsync` | 3,090 | 3,090 | 3,100 | 3,020 | 1.00→0.97배 |
| node-b | 파일 50개 생성 + 개별 `sync` | 3,990 | 6,710 | 3,960 | 4,810 | 1.68→1.21배 |
| node-b | 파일 50개 읽기 + 삭제 | 2,110 | 3,540 | 2,040 | 3,860 | 1.68→1.89배 |

node-a에서는 두 측정일 사이 QEMU와 remu 모두 작은 파일 작업 절대 시간이 커졌다. 따라서 node-a 개선은 같은 회차의 QEMU 대비 비율로 판단한다. node-b의 파일 생성·동기화는 QEMU 절대 시간이 거의 같은 가운데 remu 중앙값이 **6,710→4,810 ms**로 줄었다. 확인을 위해 node-b에서 5회 더 실행했으며 중앙값은 QEMU **3,920 ms**, remu **4,750 ms**였다. 이 작업에서 중복 `FLUSH` 동기화 제거는 유의미했다.

읽기·삭제 작업의 node-b 격차는 남았다. 이번 변경이 이 경로를 개선했다고 볼 수 없으며, 커널 CephFS 클라이언트와 `libcephfs`의 메타데이터 경로 차이 등을 별도로 분리해 봐야 한다. 짧은 읽기 시간에는 캐시와 10 ms 측정 해상도의 영향이 크다. 이번 측정은 콜드 캐시나 장기 부하를 나타내지 않는다.

- [변경 후 두 노드 원시값](cephfs-flush-optimized-20261213.json)
- [node-b 5회 확인 원시값](cephfs-flush-node-b-confirm-20261213.json)

시험 후 두 노드의 QEMU용 임시 CephFS 마운트를 해제했다. 두 `remud` 서비스는 active, 클러스터의 node-a와 node-b는 ready, 활성 VM은 각각 0개였다.
