# Ceph RBD VM 성능 비교: QEMU와 remu (2026-12-12)

후속 개선과 같은 조건의 재시험: [RBD 블록 I/O 개선 재시험](rbd-qemu-remu-optimized-20261212.md).

## 결론

현재 구현에서 가장 큰 차이는 **순차 읽기**다. 게스트 내부에서 8 MiB를 직접 I/O로 읽을 때 remu는 QEMU보다 node-a에서 약 9.1배, node-b에서 약 34.0배 오래 걸렸다. 이미 할당된 영역의 순차 쓰기는 node-a에서 비슷했고 node-b에서 remu가 약 1.9배 오래 걸렸다. 4 KiB 무작위 읽기와 4 KiB 동기 쓰기는 두 실행기에서 대체로 비슷했다.

새 데이터 이미지의 미할당 영역에 처음 쓰는 경우도 분리해서 봐야 한다. 8 MiB 첫 순차 쓰기는 node-a에서 QEMU 0.122초, remu 11.204초였고 node-b에서 QEMU 1.314초, remu 13.514초였다. 재쓰기 결과와 혼합해 단일 평균을 내지 않았다.

## 환경과 방법

- Ceph: node-a의 `/dev/sda2`에 있는 OSD 1개, `remu-vm` RBD 풀, 복제본 1개. 측정 시 PG는 `active+clean`이었다. 장애 허용을 위한 다중 OSD 구성의 성능을 대표하지 않는다.
- node-a: Intel Core i7-2600, Linux 7.0.0-43-generic, OSD와 VM이 같은 호스트. QEMU 8.2.2.
- node-b: AMD Ryzen 7 8845HS, WSL2 Linux 6.6.87.2, Ceph OSD는 node-a에 있음. QEMU 8.2.2. 측정 시 node-b에서 node-a까지 ping RTT는 15.9~24.0 ms, 반대 방향은 16.4~35.0 ms였다.
- 양쪽 모두 Alpine 게스트, KVM, vCPU 1개, 메모리 1024 MiB, 동일한 커널과 initramfs, VirtIO 블록 부트·데이터 디스크를 사용했다. 실행기와 노드마다 별도의 RBD 부트 clone과 1 GiB 데이터 이미지를 사용했고, 한 노드의 QEMU VM과 remu VM은 동시에 켜되 I/O 작업은 차례로 수행했다.
- QEMU 데이터·부트 드라이브: `rbd:remu-vm/<image>:id=remu:conf=/etc/ceph/ceph.conf`, `format=raw,cache=none,aio=threads`, `virtio-blk-pci`. remu는 자체 VirtIO 블록 장치와 직접 `librbd`를 사용한다. 두 실행기의 내부 캐시·비동기 처리 방식은 같지 않으므로, 이는 설정된 VM 경로 전체의 비교다. [Ceph의 QEMU RBD 사용법](https://docs.ceph.com/en/latest/rbd/qemu-rbd/), [QEMU 캐시 옵션](https://www.qemu.org/docs/master/system/qemu-manpage.html).
- 게스트의 `/dev/vdb`에 `O_DIRECT`로 접근했다. 순차 쓰기와 읽기는 1 MiB 요청 8회(8 MiB), 무작위 읽기는 4 KiB 요청 128회, 동기 쓰기는 4 KiB 쓰기 후 `fsync` 32회다. 쓰기는 0이 아닌 고정 패턴이다. 각 작업의 경과 시간은 게스트 안의 `CLOCK_MONOTONIC`으로 측정했다. [게스트 측정 코드](rbd-guest-bench-20261212.c), [모든 측정값](rbd-qemu-remu-20261212.json).
- 각 실행기에서 작업 묶음을 3회 반복하며 순서를 번갈아 실행했다. 아래 표는 **이미지가 할당된 뒤의 2·3회차 중앙값**이다. 표의 배수는 remu 시간 ÷ QEMU 시간이며, 1보다 크면 remu가 느리다.

## 반복 측정 결과

| 노드 | 작업 | QEMU | remu | remu / QEMU |
| --- | --- | ---: | ---: | ---: |
| node-a | 순차 쓰기 8 MiB | 109 ms (73.1 MiB/s) | 112 ms (71.2 MiB/s) | 1.03× |
| node-a | 순차 읽기 8 MiB | 39 ms (202.7 MiB/s) | 361 ms (22.2 MiB/s) | **9.13×** |
| node-a | 무작위 읽기 4 KiB × 128 | 91 ms | 107 ms | 1.18× |
| node-a | 동기 쓰기 4 KiB × 32 | 222 ms | 207 ms | 0.93× |
| node-b | 순차 쓰기 8 MiB | 1,008 ms (7.9 MiB/s) | 1,949 ms (4.1 MiB/s) | 1.93× |
| node-b | 순차 읽기 8 MiB | 931 ms (8.6 MiB/s) | 31,608 ms (0.25 MiB/s) | **33.96×** |
| node-b | 무작위 읽기 4 KiB × 128 | 2,204 ms | 2,197 ms | 1.00× |
| node-b | 동기 쓰기 4 KiB × 32 | 746 ms | 756 ms | 1.01× |

첫 순차 쓰기는 미할당 RBD 이미지에서 node-a QEMU 122 ms / remu 11,204 ms, node-b QEMU 1,314 ms / remu 13,514 ms였다. 별도의 64 MiB 사전 시험에서도 node-a 첫 쓰기가 QEMU 0.761초 / remu 86.237초였다. 64 MiB node-b의 remu 사전 시험은 시간이 길어 중단했으므로 그 결과를 비교에 포함하지 않았다.

## 해석과 한계

remu의 RBD 경로는 VirtIO 요청 안의 각 게스트 메모리 구간을 순회하면서 동기 `rbd_read` 또는 `rbd_write`를 호출한다([디스크 경로](../src/disk.rs), [RBD 호출](../src/rbd.rs)). 큰 순차 요청이 작은 구간 여러 개로 나뉘면 Ceph 호출이 직렬화된다. node-b에서는 각 호출에 네트워크 왕복 지연이 더해져 순차 읽기 격차가 커지는 현상과 일치한다. 이는 코드와 측정값에 근거한 원인 추정이며, 호출 크기별 추적으로 확정한 결과는 아니다.

첫 쓰기의 큰 격차는 빈 RBD 이미지에 작은 단위로 기록하며 객체를 처음 할당하는 비용과도 일치한다. 실제 장기간 사용한 이미지의 성능을 보려면 위의 2·3회차 결과를 우선 참고해야 한다. 이 결과는 단일 OSD, 한 시점의 네트워크와 저장장치 부하, 큐 깊이 1 수준의 게스트 작업에 한정된다.

## 후속 개선 후보

remu의 RBD 경로에서 한 VirtIO 블록 요청의 연속된 구간을 합쳐 가능한 한 적은 수의 `librbd` 호출로 처리하고, 순차 읽기·첫 쓰기를 다시 측정한다. 그 다음 필요하면 `librbd` 비동기 I/O와 여러 요청의 병렬 처리를 검토한다.
