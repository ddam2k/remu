# remu VM에서 Ceph RBD 사용

`remu`는 `librbd`로 RBD 이미지를 직접 연다. VM에는 VirtIO 블록 장치가 보인다. 운영 Ceph 서버는 `oracle-sumin-arm`의 WireGuard 주소 `10.1.0.1`이며 단일 OSD `remu-vm` 풀을 사용한다. Ceph 호스트 장애 시 다른 KVM 노드에서도 디스크를 읽을 수 없는 구성이다.

## 노드 준비

Ceph를 사용하는 `remud` 노드에 Ceph 클라이언트 라이브러리(`librados.so.2`, `librbd.so.1`), `/etc/ceph/ceph.conf`, `/etc/ceph/ceph.client.remu.keyring`을 설치한다. 키는 저장소에 넣지 않는다. `remud` 서비스 사용자가 읽을 수 있는 전용 그룹에 키를 주고 파일 권한은 `0640`으로 제한한다. VM 시작 전에 각 노드에서 MON `10.1.0.1:3300`(msgr2), `10.1.0.1:6789`(msgr1)과 OSD의 WireGuard 주소에 도달하는지 확인한다.

2026-12-23부터 운영 클라이언트는 다음 클러스터 설정을 사용한다. 서버의 `/etc/ceph/remu-client.conf`에서 동일한 FSID와 MON 주소를 확인할 수 있다.

```ini
[global]
fsid = 6c58201f-447d-4fc8-8591-4d9999aa4d44
mon_host = [v2:10.1.0.1:3300/0,v1:10.1.0.1:6789/0]
```

운영 `node-b`의 `remud` 서비스 사용자는 `mkkim`이다. 설정 파일과 키를 안전한 경로로 복사한 후 서비스 계정에 다음 권한을 설정한다. 다른 노드에서는 해당 서비스 계정 이름을 사용한다.

```bash
sudo groupadd --system remu-ceph 2>/dev/null || true
sudo usermod -aG remu-ceph mkkim
sudo chown root:remu-ceph /etc/ceph/ceph.client.remu.keyring
sudo chmod 0640 /etc/ceph/ceph.client.remu.keyring
sudo systemctl restart remud
```

권한 변경 후 `remud`가 새 그룹을 읽도록 서비스를 재시작한다. CLI에서 RBD 이미지를 만들 사용자는 새 로그인 세션을 열거나 `newgrp remu-ceph`를 사용한다. `rbd --id remu -p remu-vm ls`가 각 노드에서 성공해야 한다.

기본 설정은 `client.remu`, `/etc/ceph/ceph.conf`, `/etc/ceph/ceph.client.remu.keyring`이다. 다른 경로가 필요한 경우 `remud` 환경에 `REMU_CEPH_ID`, `REMU_CEPH_CONF`, `REMU_CEPH_KEYRING`을 지정한다. `remud`는 관리 권한이 없는 풀 제한 클라이언트를 사용한다.

## 이미지 만들기

Ceph 키를 읽을 수 있는 노드에서 빈 이미지를 만든다. `remu disk create`는 RBD URI를 받으면 Ceph에 이미지를 만든다. 기존 RAW 생성 명령은 그대로 동작한다.

```bash
remu disk create rbd:remu-vm/vm1-root --size 32
remu disk create rbd:remu-vm/vm1-data1 --size 16
remu disk create rbd:remu-vm/vm1-data2 --size 16
```

이미 설치된 RAW 디스크를 사용하려면 Ceph의 `rbd import`로 가져온다. QCOW2는 `qemu-img convert -O raw`로 먼저 변환한다. 이미지 이름은 영문·숫자·`-`·`_`·`.`만 허용한다. 각 이미지는 1~128 GiB이고 512바이트 배수여야 한다. 빈 이미지에 OS를 설치할 때는 ISO를 지정하고 `--boot cdrom`으로 시작한다.

## VM 시작

```bash
remu --token-file /var/lib/remu/api.token vm start --name vm1 --node node-b \
  --boot-disk rbd:remu-vm/vm1-root \
  --data-disk rbd:remu-vm/vm1-data1 \
  --data-disk rbd:remu-vm/vm1-data2 \
  --mem 2048 --cpus 2
```

REST의 `boot.disk`에는 부트 이미지 URI를, `boot.data_disks`에는 데이터 이미지 URI 배열을 넣는다. `disk_controller`는 `virtio-blk`여야 한다. CLI의 기존 위치 인수 RAW 디스크도 그대로 사용할 수 있다. RBD VM에는 부트 디스크 1개와 데이터 디스크 최대 7개를 시작할 때 연결한다. 실행 중 디스크 핫플러그와 RBD VM 스냅샷은 지원하지 않는다.

컨트롤러는 활성 VM마다 RBD 이미지 사용권을 기록하고 같은 이미지를 다른 VM에 동시에 연결하지 않는다. 노드는 Ceph의 명시적 배타 잠금을 획득해야 VM을 시작한다. 기본 `exclusive-lock` 기능은 여러 쓰기 클라이언트가 잠금을 번갈아 받을 수 있으므로 단독으로는 충분하지 않다. [Ceph RBD 잠금 문서](https://docs.ceph.com/en/squid/rbd/rbd-exclusive-locks/)

VM을 정상 종료한 뒤 같은 RBD URI를 지정해 다른 노드에서 새로 시작할 수 있다. 이전 노드가 응답하지 않으면 해당 VM을 종료하거나 격리한 것을 확인한 뒤 시작한다. 노드 간 라이브 마이그레이션은 지원하지 않는다. RBD 이미지와 UEFI 변수는 VM 종료 후에도 남는다. 이미지는 자동으로 삭제하지 않는다.

RBD는 희소 이미지다. VM에 보이는 용량보다 실제 사용량이 적을 수 있지만, 풀의 여유 용량이 부족해지면 쓰기가 실패할 수 있다. `ceph df`와 `rbd du -p remu-vm`로 사용량을 확인한다. 이 풀은 복제 수 1이라 데이터 보호를 위한 별도 백업이 필요하다.

`remu cluster status`의 `available.disk_bytes`는 기존 노드 로컬 파일시스템 용량의 합이고, `ceph.total_bytes`와 `ceph.available_bytes`는 Ceph 클러스터에서 조회한 별도 물리 용량이다. `remu disk create`는 생성하려는 RBD 이미지의 논리 크기가 현재 물리 여유 용량의 90%를 넘으면 거절한다. Ceph 이미지는 희소 방식이므로 여러 이미지의 논리 크기 합계가 실제 여유 용량보다 커지지 않도록 운영자가 함께 관리해야 한다.

## RBD Linked Clone

원본 VM을 정상 종료한 뒤 `remu-vm` 풀의 RBD 이미지를 복제할 수 있다. 원본의 지정된 크기 이상으로 클론을 만들며, 각 클론은 기존 RBD 디스크와 같은 방법으로 연결한다. 다음은 2 GiB 원본을 같은 크기의 디스크로 복제하는 예다.

```bash
remu disk clone --source rbd:remu-vm/ubuntu-base --size 2 rbd:remu-vm/vm1-root
remu --token-file /var/lib/remu/controller-api.token vm start --name vm1 \
  --boot-disk rbd:remu-vm/vm1-root --node node-b --mem 1024 --cpus 1
```

관리 UI의 **스토리지 → RBD → RBD 생성**에서 원본 RBD 이미지를 선택하면 같은 기능을 사용한다. REST의 `POST /v1/storage/rbd` 요청에는 `name`, `size_gib`와 `clone_from`(원본 RBD 이미지 이름)을 전달한다. 그룹 사용자는 원본에 대한 사용 권한이 필요하고, 클론의 논리 용량은 해당 그룹의 스토리지 할당량에 포함된다. 조회 응답의 `parent`는 클론의 원본 RBD URI다.

remu는 librbd clone format 2로 임시 스냅샷을 복제한 뒤 스냅샷을 Ceph의 내부 관리에 맡긴다. Ceph는 자식 이미지가 참조하는 데이터를 보관하며, 자식 이미지 삭제 후 필요 없는 스냅샷을 회수한다. 원본의 UEFI 변수는 자식의 독립된 객체로 복제한다. 참조하는 클론이 있는 원본 이미지의 삭제는 거부한다.

검증 스크립트 `tests/ceph_rbd_linked_clone.py`는 두 노드에서 같은 원본을 복제한 VM을 부팅하고, 각 부트 디스크의 지정된 미사용 섹터에 서로 다른 값을 기록한 뒤 원본 및 자식 이미지의 실제 데이터를 비교한다. GPT 파티션 외부 미사용 섹터가 확인된 시험용 Ubuntu 이미지로만 실행한다.

```bash
python3 tests/ceph_rbd_linked_clone.py \
  --api-url http://127.0.0.1:18080 --token-file /var/lib/remu/controller-api.token \
  --source test-base --scratch-sector 100
```

새 컨트롤러의 REST 생성 경로도 같은 시험에서 검증하려면 `--clone-via-api`를 지정한다.

## 검증 기록

전용 시험 이미지(부트 1개, 데이터 2개)를 준비한 뒤 아래 스크립트로 두 노드를 순서대로 시험한다. 데이터 이미지의 시작 부분을 덮어쓰므로 운영용 이미지를 사용하지 않는다.

```bash
python3 tests/ceph_rbd_cluster.py --token-file /var/lib/remu/api.token \
  --password-file /path/to/test-root-password \
  --boot-disk rbd:remu-vm/test-root \
  --data-disk rbd:remu-vm/test-data1 \
  --data-disk rbd:remu-vm/test-data2
```

스크립트는 `node-a`에서 UEFI 부팅 및 세 디스크 인식·읽기/쓰기를 확인하고, 중복 연결이 409로 거절되는지 확인한다. 정지 후 `node-b`에서 같은 이미지를 부팅해 부트 파일과 두 데이터 디스크에 기록한 값이 남았는지 검사한다.

2026-12-12 배포 검증: `remu-test-root-20261212`와 데이터 이미지 2개로 스크립트를 실행해 두 노드 모두 RBD에서 UEFI 부팅했다. `node-a`에서 부트 파일과 두 데이터 디스크에 쓴 값을 `node-b`에서 읽고 다시 썼다. `node-a`로 돌아와 `node-b`의 기록도 모두 읽었다. 실행 중인 이미지의 중복 연결 요청은 HTTP 409로 거절됐다. 최종 결과는 `PASS: both nodes booted from RBD and wrote boot plus two data disks; cross-node persistence and duplicate attach verified`였다. 시험 VM은 종료했다.

2026-12-22 Linked Clone 검증은 실제 `remu-vm` 풀에 Ubuntu 24.04.5 LTS의 2 GiB 시험 부트 이미지를 가져와 수행했다. 먼저 Ceph CLI로 생성한 두 클론은 생성 직후 각 0 MiB를 할당했고, 두 노드에서 서로 다른 값을 기록한 뒤에는 각 4 MiB를 할당했다. 새로 빌드한 `remu disk clone`으로 재시험하여 두 노드의 UEFI 부팅, 게스트 쓰기 격리, VM 종료 이후 클론의 데이터 보존, 원본 내용 유지도 확인했다. 별도 임시 PostgreSQL과 신규 컨트롤러를 사용한 REST 시험에서는 클론 생성과 부모 URI 조회, 원본보다 작은 크기와 중복 이름 거부, 의존 관계가 남은 부모 삭제 거부, 자식 삭제를 확인했다. 시험 후 두 노드는 ready, VM은 0대였으며 `remu-vm`에서 시험 이미지를 모두 제거했다. 운영 데몬과 관리 UI는 교체하지 않았다.
