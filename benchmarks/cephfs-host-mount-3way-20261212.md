# CephFS 호스트 커널 마운트 공유: VirtIO-fs, remu 9P, 게스트 직접 마운트

이 문서는 VirtIO-fs 구현 전의 역사적 측정이다. 현재 remu는 9P를 제거하고 VirtIO-fs를 사용한다. [현재 구현의 QEMU 비교](cephfs-virtiofs-qemu-remu-20261212.md)를 참조한다.

시험일: 2026-12-12. node-a와 node-b의 동일한 CephFS `remu-share/vm-shared` 디렉터리를 사용했다. 회차별 값은 [JSON](cephfs-host-mount-3way-20261212.json)에 있다.

## 비교한 경로

| 이름 | 데이터 경로 | 게스트 CephX 키 | 시험한 VMM |
| --- | --- | --- | --- |
| VirtIO-fs | 호스트 커널 CephFS → `virtiofsd` → VirtIO-fs → 게스트 | 없음 | QEMU 8.2.2 참조 시험 |
| remu 9P | 호스트 커널 CephFS → `diod` → remu VirtIO 9P → 게스트 | 없음 | remu 기존 공유 폴더 기능 |
| 게스트 직접 마운트 | 게스트 커널 CephFS → remu NAT → Ceph | 필요 | remu |

**remu의 기존 9P 공유 폴더는 이미 호스트 커널 CephFS 마운트를 사용한다.** 이번 VirtIO-fs 결과는 remu의 VirtIO-fs 구현 결과가 아니다. remu에는 아직 VirtIO-fs 장치와 vhost-user 백엔드가 없으므로, 호스트 마운트를 다른 장치로 전달할 때의 성능 참고값으로 QEMU를 사용했다. QEMU의 VirtIO-fs 장치는 [QEMU vhost-user 문서](https://www.qemu.org/docs/master/interop/vhost-user.html)와 [virtiofsd 문서](https://virtio-mem.gitlab.io/qemu/tools/virtiofsd.html)에 따른 시험용 프로세스로 실행했고, remu 서비스 설정은 변경하지 않았다.

## 조건과 확인

- 각 노드에서 Alpine Linux 3.25 VM 한 대씩 사용했다. vCPU 1개, RAM 1 GiB, 동일 원본의 4 GiB RAW 부트 디스크, 같은 게스트 커널·initrd와 부트 인자, KVM 가속을 사용했다. QEMU는 공유 메모리 `memory-backend-memfd,share=on`, VirtIO-fs 장치, `virtiofsd --cache never`를 사용했다. remu 9P는 기존 `diod`와 `cache=none,msize=65536` 마운트 옵션을 사용했다.
- 각 방식에서 노드별로 32 MiB 파일 쓰기와 `fsync`, 같은 파일 읽기, 작은 파일 50개 생성과 각 파일 `sync`, 50개 읽기와 삭제를 순서대로 3회 반복했다. 표는 호스트에서 명령을 보낸 시점부터 게스트 완료 응답까지의 **중앙값(초)**이다. 낮을수록 빠르다.
- 두 노드가 상대 노드의 표시 파일을 읽어 내용을 확인했고, 두 노드에서 서로 다른 32 MiB 파일을 동시에 쓰는 시험도 완료했다. 쓰기·읽기 오류는 없었다.
- 게스트 직접 마운트에는 `/vm-shared` 경로로 권한을 제한한 임시 CephX 클라이언트를 사용했다. node-b 게스트의 기본 NIC MTU 1500에서는 Ceph MON 연결이 반복적으로 끊기며 마운트가 실패했다. MTU를 1200으로 낮추자 마운트가 성공했다. 이는 노드 간 터널 경로의 MTU 문제를 시사하지만, 어느 계층에서 패킷이 손실됐는지까지는 분리 측정하지 않았다.
- 시험 후 임시 CephX 클라이언트를 삭제했고, `mon_auth_allow_insecure_key=false`를 확인했다. 양쪽 노드의 임시 키 ISO와 RAW 시험 이미지를 삭제하고 시험 VM을 정지했다. remu의 정지된 시험 VM 이력은 남아 있다.

## 결과

| 노드 | 작업 | QEMU VirtIO-fs | remu 9P | remu 게스트 직접 |
| --- | --- | ---: | ---: | ---: |
| node-a | 32 MiB 쓰기·fsync | 0.258 | 2.288 | 2.681 |
| node-a | 32 MiB 읽기 | 0.057 | 1.788 | 0.200 |
| node-a | 파일 50개 생성·동기화 | 1.767 | 2.469 | 5.750 |
| node-a | 파일 50개 읽기·삭제 | 1.450 | 2.827 | 2.094 |
| node-b | 32 MiB 쓰기·fsync | 3.105 | 6.041 | 26.763 |
| node-b | 32 MiB 읽기 | 0.057 | 3.062 | 0.719 |
| node-b | 파일 50개 생성·동기화 | 4.087 | 4.809 | 5.834 |
| node-b | 파일 50개 읽기·삭제 | 2.137 | 5.273 | 2.155 |

두 노드의 동시 32 MiB 쓰기 1회에서는 node-a가 VirtIO-fs 0.261초, remu 9P 1.863초, 직접 마운트 1.994초였고, node-b는 각각 3.032초, 6.752초, 26.452초였다.

큰 파일 쓰기에서는 이 환경의 QEMU VirtIO-fs 경로가 가장 빨랐다. **현재 remu에서 선택할 수 있는 두 방식**을 비교하면 node-b 쓰기는 호스트 마운트 기반 9P가 게스트 직접 마운트보다 약 4.4배 빨랐다. node-a 쓰기 중앙값은 9P와 직접 마운트가 비슷했다. 게스트 직접 마운트는 CephX 키를 VM에 전달하고 Ceph 네트워크에 연결해야 하며, node-b에서는 MTU 조정도 필요했다.

## 해석 범위

이 시험은 순차적으로 VirtIO-fs → 9P → 직접 마운트 순서로 진행했고 캐시를 제거하지 않았다. 파일 읽기는 직전에 쓴 같은 파일을 읽은 **따뜻한 캐시** 결과다. 특히 VirtIO-fs 읽기의 0.057초를 Ceph 저장장치의 콜드 읽기 속도로 해석하면 안 된다. 첫 쓰기 시간도 크게 달랐다. node-a VirtIO-fs는 2.188초 뒤 0.258·0.255초, 직접 마운트는 20.958초 뒤 2.100·2.681초였다. 원시값을 함께 확인해야 한다.

QEMU VirtIO-fs와 remu 9P는 VMM, 공유 장치, 백엔드 서버, 콘솔 제어 경로가 모두 다르다. 작은 파일 수치에는 콘솔 왕복 시간도 포함된다. 따라서 표는 **현재 구성에서 경험한 종단 간 성능**이며, 순수 VirtIO-fs 대 9P 프로토콜 비용만을 뜻하지 않는다. 게스트 직접 마운트는 remu NAT를 경유하므로 그 네트워크 구현과 MTU의 비용도 포함한다.
