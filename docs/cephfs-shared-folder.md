# CephFS 공유 폴더를 remu VM에 연결

## 구성

기존 `/dev/sda2` BlueStore OSD의 CephFS `remu-share`를 사용한다. `remu-vm` RBD 풀과 OSD를 공유하며 디스크를 다시 초기화하지 않는다. MON/MGR/OSD/MDS는 node-a에 있고 node-b는 WireGuard를 통해 접근한다. 복제 수가 1이므로 node-a 또는 해당 디스크가 고장 나면 공유 폴더도 사용할 수 없다.

VM의 `boot.shared_folder: "remu-share"`를 선택하면 `remud`가 `libcephfs`로 CephFS의 `/vm-shared`에 직접 접속한다. 게스트의 VirtIO-fs 요청은 **remud 내부의 VM별 전용 백엔드 스레드**에서 처리한다. 호스트 커널 CephFS 마운트와 독립 `virtiofsd` 프로세스가 필요하지 않다. VM에는 Ceph 설정, CephX 키, Ceph 네트워크 연결이 필요하지 않다. 공유 폴더가 없는 VM에는 해당 장치를 만들지 않는다.

각 VM은 백엔드 작업 스레드와 큐 알림 스레드를 갖지만 프로세스 수는 늘어나지 않는다. 백엔드는 전용 Unix 소켓으로 기존 vhost-user 장치와 연결되고, VM 종료 시 소켓과 스레드를 정리한다. 파일 작업은 VM별 백엔드에서 처리되므로 느린 CephFS 요청이 API 또는 다른 VM의 백엔드 스레드를 직접 막지 않는다.

## 서버 및 클라이언트 준비

CephFS `remu-share`와 `/vm-shared` 디렉터리가 이미 있어야 한다. `/vm-shared`는 UID/GID 1000, 모드 `0700`으로 설정되어 있다. `remud`는 모든 게스트 파일 요청을 CephFS에서 UID/GID 1000으로 실행한다. 게스트 UID를 호스트 UID로 변환하지 않는다. 그룹 모드에서는 VM별로 승인된 관리 폴더를 선택하고 폴더별 CephX 자격 증명으로 접속한다.

운영 서버 `oracle-sumin-arm`(`10.1.0.1`)은 Ceph 19.2.3을 사용하며 MDS 권한을 `/vm-shared` 경로로 제한한 전용 CephX 클라이언트가 구성되어 있다. `node-b`의 Ceph 클라이언트는 20.2.5다. [운영 Ceph 설정](ceph-rbd-remu.md#노드-준비)에서 MON과 FSID를 확인한다. 키 내용은 출력하거나 저장소에 커밋하지 않는다.

아래 패키지 및 키 발급 절차는 이전 Ceph 19.2.7 서버에서 `aes256k` 키 호환성을 검증할 때 사용한 설치 기록이다. Ubuntu 24.04의 기본 Ceph 19.2.3 클라이언트는 해당 키 형식을 읽지 못해 공식 Ceph 20.2.5 클라이언트 패키지를 설치했다.

두 노드의 클라이언트 설치 절차는 다음과 같다. Ceph 19.2.7 데몬은 그대로 두고 클라이언트 패키지만 교체한다. node-a의 `cephadm`은 기존 버전으로 고정해 패키지 갱신 시 데몬 관리 도구가 함께 바뀌지 않게 한다.

```sh
curl -fsSL https://download.ceph.com/keys/release.asc | sudo tee /usr/share/keyrings/remu-ceph-release.asc >/dev/null
gpg --show-keys --with-fingerprint /usr/share/keyrings/remu-ceph-release.asc
# Ceph 릴리스 키 지문: 08B7 3419 AC32 B4E9 66C1 A330 E84A C2C0 460F 3994
echo 'deb [signed-by=/usr/share/keyrings/remu-ceph-release.asc] https://download.ceph.com/debian-20.2.5/ noble main' | sudo tee /etc/apt/sources.list.d/remu-ceph-tentacle.list
sudo apt update
sudo apt install ceph-common libcephfs2 librados2 librbd1
# node-a에서만 실행
sudo apt-mark hold cephadm
```

```sh
umask 077
cephadm shell -- ceph auth get-or-create --key-type=aes256k client.remu_virtiofs_a \
  mon 'allow r fsname=remu-share' \
  mds 'allow rwp fsname=remu-share path=/vm-shared' \
  osd 'allow rw tag cephfs data=remu-share' \
  > /etc/ceph/ceph.client.remu_virtiofs_a.keyring
cephadm shell -- ceph auth get-or-create --key-type=aes256k client.remu_virtiofs_b \
  mon 'allow r fsname=remu-share' \
  mds 'allow rwp fsname=remu-share path=/vm-shared' \
  osd 'allow rw tag cephfs data=remu-share' \
  > /etc/ceph/ceph.client.remu_virtiofs_b.keyring
chown mgkim:mgkim /etc/ceph/ceph.client.remu_virtiofs_a.keyring
chmod 0600 /etc/ceph/ceph.client.remu_virtiofs_a.keyring
```

node-b에는 `client.remu_virtiofs_b` 키만 안전하게 전송해 `/etc/ceph/ceph.client.remu_virtiofs_b.keyring`에 `mkkim:mkkim`, `0600`으로 설치한다. 양쪽 노드에 `/etc/ceph/ceph.conf`와 `libcephfs.so.2`가 필요하다. 관리 클라이언트의 MDS 권한에 쿼터 변경을 위한 `p`가 있으면 해당 키로 쿼터를 설정한다. 기존 관리 키에 `p`가 없는 노드는 발급용 클라이언트로 해당 폴더에 한정된 임시 `rwp` 키를 발급해 쿼터를 설정하고 즉시 폐기한다. `remud` 서비스 계정이 자기 노드의 전용 키링을 읽을 수 있어야 한다. 관리자 키와 기존 호스트 마운트용 키는 서비스 계정에 공개하지 않는다.

이미 존재하는 클라이언트는 `get-or-create`로 키 형식이 바뀌지 않는다. VM을 중지하고 `ceph auth rotate --key-type=aes256k client.NAME`으로 발급용·노드별 관리 키와 폴더별 키를 순서대로 교체한다. 발급용·관리 키는 해당 노드의 키링도 함께 갱신한 뒤 다음 키를 교체한다. ISO 전용 호스트 마운트 키는 별도 커널 클라이언트 호환성을 확인하기 전까지 이 절차에 포함하지 않는다.

### 폴더별 CephX 자격 증명

모든 관리형 하위 폴더는 `client.remu_folder_NAME`를 사용한다. 폴더 생성과 VM 접속 시 관리 노드에서 `ceph auth get-or-create`로 해당 자격 증명을 확인하며, 폴더 삭제 시 자격 증명도 폐기한다. 각 노드의 관리 키는 디렉터리 생성 및 용량 제한에 사용한다. 게스트 백엔드는 폴더 자체에 한정된 MDS 권한 `allow rw fsname=remu-share path=/vm-shared/NAME`을 사용하고 쿼터 변경 권한을 갖지 않는다.

Ceph 관리자가 다음 발급용 클라이언트를 만들고 각 remud 서비스 노드에 전송한다.

```sh
umask 077
cephadm shell -- ceph auth get-or-create --key-type=aes256k client.remu_virtiofs_auth \
  mon 'allow command "auth get-or-create" with entity prefix client.remu_folder_, allow command "auth del" with entity prefix client.remu_folder_' \
  > /etc/ceph/ceph.client.remu_virtiofs_auth.keyring
chmod 0600 /etc/ceph/ceph.client.remu_virtiofs_auth.keyring
```

서비스 계정이 이 키링을 읽을 수 있도록 소유자를 설정한다. 발급용 키는 신뢰된 remud 노드에만 배치하고 게스트에는 전달하지 않는다. 각 노드에서 새 키 형식을 지원하는 `ceph` CLI와 `libcephfs2`가 필요하다. 다른 발급용 계정 또는 키링을 사용할 때는 `REMU_CEPHFS_AUTH_ID`와 `REMU_CEPHFS_AUTH_KEYRING`을 서비스 환경에 설정한다. `REMU_CEPHFS_AUTH_KEY_TYPE=aes`는 구형 클라이언트용 임시 호환 설정이며 현재 운영 노드에는 사용하지 않는다.

기존 관리형 폴더는 처음 다시 연결하는 시점에 새 자격 증명을 발급받는다. 기존 VM을 종료한 후 모든 노드의 서비스와 발급용 키링을 갱신하고 다시 시작하면 된다. 그룹 모드에서는 `remu-share` 공용 루트 연결을 사용할 수 없다.

공유 폴더 생성 API는 새 폴더를 실제 폴더별 키로 마운트해 확인한 후 성공을 반환한다. 검사가 실패하면 생성한 디렉터리와 키를 정리하고 오류를 반환한다. VM 재시작 전 검사도 노드의 CephFS 오류를 그대로 전달하므로 관리 UI에서 원인을 확인할 수 있다.

소스 빌드에는 Rust와 `libseccomp-dev`, `libcap-ng-dev`가 필요하다. 실행 시에는 `libcephfs2`, `libseccomp2`, `libcap-ng0`이 필요하다. 게스트 공유 폴더에는 외부 `virtiofsd` 실행 파일이나 호스트 마운트를 사용하지 않는다. ISO 전용 CephFS 볼륨은 호스트에 별도로 마운트한다.

## 이전 호스트 마운트 구성 제거

공유 폴더 VM을 모두 종료한 후, 각 노드의 `/etc/fstab`에서 `/var/lib/remu/cephfs/remu-share` CephFS 항목을 제거하고 기존 마운트를 해제한다. 독립 `virtiofsd` 패키지는 remu 실행에 더 이상 필요하지 않다. `client.remu_share_a/b` 키는 현재 ISO 전용 CephFS 마운트에 사용하므로 폐기하지 않는다.

```sh
findmnt /var/lib/remu/cephfs/remu-share
umount /var/lib/remu/cephfs/remu-share
```

## 공유 ISO 저장소

운영 CephFS `remu-share`는 `oracle-sumin-arm`(`10.1.0.1`)에서 제공한다. 게스트 공유 폴더 `/vm-shared`와 분리된 `remu-iso` 하위 볼륨을 사용하며, `node-b`는 이를 `/var/lib/remu/iso`에 마운트한다. `remud` 서비스는 `--iso-root /var/lib/remu/iso`로 실행한다. ISO API는 이 경로가 CephFS가 아니면 `503`을 반환해 로컬 디렉터리에 잘못 저장하지 않는다. 마운트는 `/etc/fstab`의 `_netdev,nofail` 항목과 `remud.service`의 `Wants`·`After` 설정으로 시작한다.

운영 볼륨 경로는 `ceph fs subvolume getpath remu-share remu-iso`로 확인한다. 노드에서 동일한 공유 볼륨을 마운트한다. `node-b`는 `client.remu_iso` 전용 키와 `/etc/ceph/ceph.client.remu_iso.secret`을 사용하며 `/etc/fstab`에 `mon_addr=10.1.0.1:3300,ms_mode=secure`를 설정한다. 게스트 공유 폴더용 `client.remu_virtiofs_a/b` 키와 ISO 볼륨은 분리되어 있다. 클라이언트 FSID와 MON 주소는 [운영 Ceph 설정](ceph-rbd-remu.md#노드-준비)을 참고한다.

## VM 연결과 게스트 마운트

RAW 또는 RBD 부트 디스크와 함께 사용할 수 있다. 관리 API `POST /v1/storage/cephfs`로 만든 공유는 `boot.shared_folder: "remu-share/NAME"`으로 선택한다. `"remu-share"`를 지정하면 공용 루트가 연결된다. `boot.shared_mount_path`에 게스트의 절대 디렉터리 경로를 지정하면 부팅할 때 디렉터리를 만들어 마운트한다. 관리 UI에서는 **VM 생성** 또는 중지된 VM의 **설정 → CephFS 공유**에서 지정할 수 있다.

**스토리지 → CephFS → 폴더 생성**에서 새 공유의 UID, GID와 8진수 디렉터리 모드를 지정한다. 기본값은 `1000:1000`과 `2770`이다. `2770`의 setgid 비트는 새 파일과 하위 폴더가 상위 디렉터리의 그룹을 상속하게 한다. 사용자 지정 UID/GID는 CephFS의 디렉터리 메타데이터에 적용된다. 마운트 후 게스트의 파일 작업 권한은 계속 서비스 UID/GID `1000:1000`으로 평가되므로, 다른 소유자를 지정할 때는 의도한 읽기·쓰기와 경로 탐색 권한을 함께 부여해야 한다.

```sh
remu --token-file /var/lib/remu/api.token vm start --name app-a --node node-a \
  --boot-disk rbd:remu-vm/app-a-root --shared-folder remu-share \
  --shared-mount-path /srv/shared
remu --token-file /var/lib/remu/api.token vm start --name app-b --node node-b \
  --boot-disk rbd:remu-vm/app-b-root --shared-folder remu-share
```

일반 Linux 게스트에는 VirtIO-fs와 cloud-init의 NoCloud 데이터 소스가 필요하다. 마운트 설정과 기본 계정 설정은 한 NoCloud 이미지로 전달된다. 이 경우 별도 Seed ISO를 같은 VM에 지정할 수 없다.

REmu Ubuntu OCI 및 Docker 이미지 VM은 노드가 부팅 시 준비한 initramfs에서 마운트한다. Docker 이미지의 ENTRYPOINT는 마운트가 성공한 뒤 실행되며, 실패하면 시리얼 콘솔에 `REMU_SHARE_MOUNT_FAILED`가 표시된다. 이 경로에는 VirtIO 블록 컨트롤러와 디스크 부팅 순서가 필요하다. 기존 UKI에 VirtIO-fs 모듈이 없다면 노드에 해당 게스트 커널 릴리스의 Ubuntu `linux-modules-<release>` 패키지를 준비한다. 기본 모듈 경로는 `/lib/modules`이며 `REMU_GUEST_MODULES`로 바꿀 수 있다.

자동 마운트가 성공하면 공유 디렉터리에서 실제 GID를 읽어 기본 계정의 보조 그룹에 추가한다. 일반 Linux VM에서는 cloud-init의 배포판 기본 계정에 적용한다. Docker 이미지 VM에서는 이미지의 `USER`에 적용하며, passwd 항목이 없는 숫자 UID도 워크로드 실행 시 보조 GID를 받는다. REmu Ubuntu OCI의 콘솔 기본 계정은 `root`다.

**VM 생성** 또는 중지된 VM의 **설정 → CephFS 공유 → 공유 그룹에 추가할 게스트 사용자**에 `nginx`, `deploy`처럼 게스트에 있는 계정 이름을 입력할 수 있다. 다음 콜드 부팅에서 기본 계정과 등록된 계정에 공유 GID를 추가한다. 기존 기본 GID와 보조 그룹은 유지된다. 게스트에 없는 계정은 `REMU_SHARE_GROUP_SKIPPED`를 로그에 남기고 건너뛴다. 설정에서 계정을 지워도 이미 게스트에 추가한 그룹 멤버십은 유지된다.

마운트 경로를 생략하면 VM에서 태그를 직접 마운트할 수 있다. 이 경우 사용자 그룹도 게스트에서 설정한다.

```sh
modprobe virtiofs
mkdir -p /mnt/remu-share
mount -t virtiofs remu-share /mnt/remu-share
```

같은 공유 폴더를 선택한 VM은 파일을 함께 읽고 쓸 수 있다. 서로 다른 관리형 하위 폴더는 각자의 CephX 클라이언트와 VirtIO-fs 루트로 분리된다. 그룹별 폴더에는 CephFS 백엔드 쿼터를 적용한다. 게스트 파일 접근은 제한된 CephX 키를 가진 `remud`를 통과한다. 이 구조에서는 백엔드 프로세스 격리가 없으므로 `remud`와 게스트가 공유 폴더를 신뢰 경계에 맞게 사용해야 한다. CephFS 연결이 끊기면 게스트 파일 작업은 실패할 수 있다. VM 스냅샷에 외부 CephFS 상태가 포함되지 않으므로 공유 폴더가 달린 VM의 remu 스냅샷은 비활성화되어 있다.

연결 점검: `cargo test --test cephfs_live -- --ignored`, 실제 게스트 점검: `python3 tests/cephfs_guest.py --bin target/debug --iso <Alpine ISO> --node <노드명> --api-url <컨트롤러 URL> --token-file <토큰 파일>`. 그룹 모드에서는 `--group <그룹 ID> --share <허용된 공유 export>`를 지정한다.

관련 문서: [Ceph OSD·RBD 설치](ceph-rbd-install.md), [remu RBD 연결](ceph-rbd-remu.md), [클러스터 API](cluster-api.md). 이전 호스트 마운트 방식의 성능 기록은 [2026-12-12 측정](../benchmarks/cephfs-virtiofs-optimization-20261212.md)에 보존했다.
