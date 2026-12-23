# Ceph RBD 단일 호스트 설치

2026-12-12 기준 설치 대상은 Linux Mint 22.2(Ubuntu 24.04 기반)의 `mgkim-mint`다. `remu` VM 디스크를 나중에 RBD로 연결하기 위한 **Ceph 서버와 RBD 풀**만 구성했다. 이번 단계에서는 `remu` 코드와 실행 중인 VM을 바꾸지 않았다.

2026-12-23부터 운영 Ceph 서버는 `oracle-sumin-arm`(`10.1.0.1`)이다. 현재 클라이언트 설정은 [운영 Ceph RBD 설정](ceph-rbd-remu.md#노드-준비)을 참고한다. 아래 설치 절차는 2026-12-12의 기존 호스트 설치 기록이다.

## 디스크와 구성

| 항목 | 값 |
| --- | --- |
| Ceph 호스트 | `mgkim-mint`, WireGuard `wgclient` 주소 `10.1.0.4` |
| OSD 대상 | `/dev/sda2` (약 238 GiB), 기존 exFAT `/mnt/hdd2` |
| 반드시 보존 | 같은 물리 디스크의 `/dev/sda1` (`/boot/efi`) 및 `/dev/sdb2` (`/`) |
| Ceph 데몬 | MON 1개, MGR 1개, BlueStore OSD 1개, crash 수집 데몬 1개 |
| RBD | 풀 `remu-vm`, 사용자 `client.remu`, 복제 수 1 |
| 설치 버전 | 서버 컨테이너 19.2.7, Ubuntu 호스트 도구 19.2.3 |

`/dev/sda2`의 데이터 삭제는 사용자가 승인했다. 설치 스크립트는 장치 UUID `7FBC-7D76`, 마운트 위치, 파일시스템, EFI 파티션, WireGuard IP를 다시 확인한 뒤 **`/dev/sda2`의 exFAT 서명만** 지운다. 전체 `/dev/sda`에는 `wipefs`, `pvcreate` 같은 명령을 실행하지 않는다. `/etc/fstab`의 이전 `/mnt/hdd2` 항목은 주석으로 바꾸고 백업을 남긴다. 이번 설치의 백업 파일은 `/etc/fstab.before-remu-ceph-20261212`다. OSD는 이 파티션에 만든 LVM 논리 볼륨을 사용한다.

한 호스트와 한 OSD는 장애 복구용 복사본이 없다. 디스크 또는 호스트가 고장 나면 VM 디스크를 잃을 수 있다. `POOL_NO_REDUNDANCY` 경고는 이 구성의 예상 결과다. Ceph의 [단일 호스트 안내](https://docs.ceph.com/en/latest/start/quick-start-cephadm/)도 운영용 고가용성 구성으로 보지 않는다.

## 설치

Docker, SSH, LVM2는 호스트에 준비되어 있다. 설치 스크립트는 Ubuntu 저장소의 `cephadm`과 `ceph-common`을 설치하고, cephadm으로 클러스터를 만든다. Dashboard, Prometheus, Grafana, Alertmanager, CephFS, RGW는 배포하지 않는다. MON/MGR/OSD는 RBD를 제공하는 데 필요하다. 호스트에서도 VM을 실행하므로 Ceph의 OSD 메모리 자동 조정 비율을 0.2로 둔다. [Ceph cephadm 설치 지침](https://docs.ceph.com/en/squid/cephadm/install/) · [OSD 구성](https://docs.ceph.com/en/squid/cephadm/services/osd/)

새 호스트에서 같은 구성을 재현하려면 저장소 루트에서 다음을 실행한다. 이 스크립트는 **최초 설치용**이라 이미 만든 클러스터에는 재실행하지 않는다.

```bash
bash scripts/install-ceph-rbd.sh --check
sudo bash scripts/install-ceph-rbd.sh
```

두 번째 명령은 사용자 터미널에서 관리자 암호를 입력해야 한다. 패키지 내려받기와 Ceph 컨테이너 이미지 내려받기에 인터넷 연결이 필요하다. 첫 실행 후 설정 파일과 키는 `/etc/ceph`에 저장된다. 이 저장소에 키를 복사하지 않는다. 이미 클러스터가 있으면 스크립트는 중단한다.

스크립트의 주요 단계는 다음과 같다.

1. `apt-get install cephadm ceph-common lvm2 python3-jinja2` 후 `cephadm check-host`를 실행한다. 이 Ubuntu 버전은 `cephadm` 실행에 필요한 `python3-jinja2`를 별도로 설치해야 했다. 이번 실제 설치에서 APT는 Docker CE도 29.9.3에서 29.10.2로, containerd.io도 2.4.2에서 2.4.3으로 갱신했다.
2. `cephadm bootstrap --mon-ip 10.1.0.4 --skip-mon-network --single-host-defaults --skip-dashboard --skip-monitoring-stack --skip-firewalld`로 MON과 MGR을 만든다. `wgclient` 인터페이스는 `/32`라 자동 네트워크 범위 추론을 건너뛰고, 이후 `ceph config set global public_network 10.1.0.0/24`로 WireGuard 대역을 지정한다. Ceph systemd 유닛에는 `wg-quick@wgclient.service` 이후에 시작하는 드롭인도 설치한다. [Ceph의 CIDR 오류 안내](https://docs.ceph.com/en/latest/cephadm/troubleshooting/#failed-to-infer-cidr-network-error)
3. `/mnt/hdd2`를 언마운트하고 `/dev/sda2`의 exFAT 서명을 지운다. 이 파티션에 `remu_ceph_osd/osd0` LVM 볼륨을 만든 뒤 `ceph orch daemon add osd`로 등록한다.
4. `remu-vm` 풀을 만들고 `size=1`, `min_size=1`로 설정해 RBD용으로 초기화한다. `client.remu`에는 이 풀의 RBD 권한만 부여한다. Ceph에서 풀의 복제 수 1은 명시적으로 허용해야 하며, [풀 설정 문서](https://docs.ceph.com/en/squid/rados/operations/pools/)의 설명대로 데이터 중복 저장이 없다.

서버 이미지의 Ceph 19.2.7은 새 `aes256k` CephX 키를 기본으로 발급한다. Ubuntu 호스트의 19.2.3 `ceph-common`과 QEMU용 `librbd`는 이 키를 해석하지 못했다. 그래서 관리자 키는 새 형식으로 유지하고, **`remu-vm` 풀에만 접근하는 `client.remu`** 키를 구형 `aes` 형식으로 발급했다. MON은 기존 `aes` 키의 인증을 허용하지만 새 구형 키의 추가 발급은 금지한다. 이 때문에 `AUTH_INSECURE_CLIENT_KEY_TYPE`과 `AUTH_INSECURE_KEYS_ALLOWED` 경고가 남는다. 호스트 Ceph 클라이언트를 새 형식 지원 버전으로 올리면 이 클라이언트 키를 `aes256k`로 교체할 수 있다. [CephX 키 형식과 구형 클라이언트 안내](https://docs.ceph.com/en/squid/rados/configuration/auth-config-ref/)

중간에 실패한 경우 스크립트를 처음부터 재실행하지 않는다. 어디까지 진행됐는지 `sudo cephadm shell -- ceph -s`, `sudo cephadm shell -- ceph orch ps`, `lsblk -f /dev/sda`, `pvs`, `vgs`, `lvs`로 확인하고 그 단계부터 복구한다. 특히 OSD 생성 이후에 `wipefs`나 `pvcreate`를 반복하면 저장된 데이터가 손상된다.

## 확인

관리자 키는 호스트 19.2.3 CLI가 읽지 못하므로 관리 명령은 서버 버전의 컨테이너 CLI를 사용한다. `client.remu`의 RBD 명령은 호스트 CLI에서 동작한다.

```bash
sudo cephadm shell -- ceph -s
sudo cephadm shell -- ceph osd tree
sudo cephadm shell -- ceph orch ps
sudo cephadm shell -- ceph osd pool ls detail
sudo rbd --id remu -p remu-vm ls
lsblk -f /dev/sda
findmnt /mnt/hdd2
```

실제 검증에서 OSD 1개가 `up/in`, `remu-vm`의 PG 32개가 모두 `active+clean`, 용량은 약 238 GiB로 나왔다. 시험 RBD 이미지를 만든 뒤 호스트 QEMU의 `qemu-io`로 4 KiB를 쓰고 같은 패턴을 읽어 확인한 다음 삭제했다. `/dev/sda1`의 `/boot/efi` 마운트는 유지되고 `/mnt/hdd2` 마운트는 제거됐다. 설치 과정에서 오류 로그에 표시된 초기 관리자 키는 새 키로 교체했다.

`wg-quick@wgclient.service`와 Ceph 클러스터 타깃은 모두 자동 시작으로 설정되어 있다. Ceph 유닛의 `Requires`/`After`에 WireGuard가 들어간 것도 확인했다. 실제 재부팅 시험은 수행하지 않았다.

현재 전체 상태는 `HEALTH_WARN`이다. 한 OSD라 중복 저장이 없고 구형 형식의 제한된 클라이언트 키를 허용한다. MON은 루트 파일시스템의 여유 공간 부족도 경고한다. 설치 후 `/`의 여유 공간은 약 37 GiB(약 16%)다. `OSD count 1 < osd_pool_default_size 2` 경고도 표시되지만 실제 `remu-vm` 풀의 `size`와 `min_size`는 각각 1이며 PG는 모두 `active+clean`이다. 루트 용량이 더 줄면 MON 운영에 영향을 줄 수 있으므로 `df -h /`를 계속 확인해야 한다.

RBD 기본 동작을 시험하려면 작은 이미지를 만들고 조회한 다음 제거할 수 있다.

```bash
sudo rbd --id remu create remu-vm/install-check --size 64M
sudo rbd --id remu info remu-vm/install-check
sudo qemu-io -f raw -c 'write -P 0x5a 0 4k' 'rbd:remu-vm/install-check:id=remu:conf=/etc/ceph/ceph.conf'
sudo qemu-io -f raw -c 'read -P 0x5a 0 4k' 'rbd:remu-vm/install-check:id=remu:conf=/etc/ceph/ceph.conf'
sudo rbd --id remu rm remu-vm/install-check
```

RBD 이미지 관리 명령과 풀 초기화는 [Ceph RBD 명령 문서](https://docs.ceph.com/en/latest/rbd/rados-rbd-cmds/)를 따른다. 실제 VM 이미지는 다음 `remu` 연동 단계에서 만든다.

## 다음 단계의 `remu` 연결을 위한 정보

- MON 주소: `10.1.0.4:3300` (msgr2), 필요 시 `:6789` (msgr1)
- RBD 풀: `remu-vm`
- CephX 사용자: `client.remu` (`--id remu`)
- 클라이언트 설정: `/etc/ceph/ceph.conf`
- 클라이언트 키: `/etc/ceph/ceph.client.remu.keyring` (root만 읽기)

원격 KVM 노드가 이 풀을 사용할 때는 WireGuard에서 MON TCP 3300/6789와 OSD TCP 6800–7568에 접근할 수 있어야 한다. [Ceph 포트 지침](https://docs.ceph.com/en/latest/cephadm/ports/). 키는 각 노드에 권한을 제한해 배포해야 한다. remu 연동 방법은 [별도 문서](ceph-rbd-remu.md)에 있다. 이 문서는 Ceph 서버 설치 당시의 구성과 검증 기록이다.
