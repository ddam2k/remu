# CephFS 공유 폴더를 remu VM에 연결

## 구성

node-a의 기존 `/dev/sda2` BlueStore OSD를 그대로 사용한다. `remu-vm` RBD 풀과 같은 OSD에 CephFS 메타데이터 풀 `remu-share-meta`, 데이터 풀 `remu-share-data`, 파일시스템 `remu-share`를 추가했다. OSD나 파티션을 다시 만들지 않는다. MON/MGR/OSD 및 MDS는 node-a에 있고, node-b는 WireGuard `10.1.0.0/24`를 통해 접근한다. 현재 복제 수는 1이므로 node-a 또는 디스크 장애 시 공유 폴더도 사용할 수 없다.

공유 폴더를 선택한 VM의 기본 CephFS 연결 경로는 **호스트 커널 CephFS 마운트 → VM별 `virtiofsd` → VirtIO-fs 장치**다. 각 KVM 호스트는 CephFS를 `/var/lib/remu/cephfs/remu-share`에 마운트하고, remu는 그 안의 `/vm-shared` 디렉터리만 게스트에 제공한다. VM에는 Ceph 설정, CephX 키, Ceph 네트워크 권한이 필요하지 않다. VM마다 `boot.shared_folder: "remu-share"` 또는 `--shared-folder remu-share`를 명시해야 장치가 생기며, 공유 폴더를 선택하지 않은 VM에는 장치가 추가되지 않는다. QEMU 실행 파일은 필요하지 않다.

## Ceph 서버 초기 구성

아래 명령은 node-a에서 관리자 권한으로 실행한다. 기존 OSD를 초기화하지 않는다. 이미 만들어진 풀과 파일시스템에는 재실행하지 않는다.

```sh
cephadm shell -- ceph osd pool create remu-share-meta 8
cephadm shell -- ceph osd pool create remu-share-data 16
cephadm shell -- ceph osd pool set remu-share-meta size 1
cephadm shell -- ceph osd pool set remu-share-meta min_size 1
cephadm shell -- ceph osd pool set remu-share-data size 1
cephadm shell -- ceph osd pool set remu-share-data min_size 1
cephadm shell -- ceph fs new remu-share remu-share-meta remu-share-data
cephadm shell -- ceph orch apply mds remu-share --placement='1 mgkim-mint'
cephadm shell -- ceph fs status remu-share
```

`client.remu_share_a`와 `client.remu_share_b`는 각각 CephFS `remu-share`에만 읽기·쓰기 권한을 준다. 실제 설치에서는 node-a의 Ceph 19.2.7 서버가 기본으로 발급하는 `aes256k` 키를 Ubuntu 19.2.3 `mount.ceph`가 읽지 못해, 두 클라이언트 키만 레거시 `aes` 형식으로 만들었다. 키 생성 중에만 `mon auth allow insecure key`를 켜고 즉시 다시 껐다. 기존 RBD 클라이언트와 동일한 호환 조치다. 관리자 키나 클라이언트 키를 저장소에 넣지 않는다.

```sh
cephadm shell -- ceph config set mon 'mon auth allow insecure key' true
cephadm shell -- ceph auth get-or-create --key-type=aes client.remu_share_a \
  mon 'allow r fsname=remu-share' mds 'allow rw fsname=remu-share' \
  osd 'allow rw tag cephfs data=remu-share' \
  > /etc/ceph/ceph.client.remu_share_a.keyring
cephadm shell -- ceph auth get-or-create --key-type=aes client.remu_share_b \
  mon 'allow r fsname=remu-share' mds 'allow rw fsname=remu-share' \
  osd 'allow rw tag cephfs data=remu-share' \
  > /etc/ceph/ceph.client.remu_share_b.keyring
cephadm shell -- ceph config set mon 'mon auth allow insecure key' false
chmod 0600 /etc/ceph/ceph.client.remu_share_{a,b}.keyring
```

node-b에는 `client.remu_share_b` 키만 `/etc/ceph/ceph.client.remu_share_b.keyring`으로 안전하게 복사하고 root 소유 `0600`으로 둔다. `/etc/ceph/ceph.conf`도 필요하다. 키 파일은 VM 및 remud 서비스 계정에 읽기 권한을 주지 않는다. 호스트의 커널 CephFS 마운트만 이 키를 사용한다.

## 각 호스트의 마운트와 VirtIO-fs 백엔드

두 노드에 `ceph-common`과 독립 `virtiofsd` 패키지를 설치한다. node-a의 서비스 사용자는 `mgkim`, node-b는 `mkkim`이며 둘 다 UID/GID 1000이다. CephFS 안의 `/vm-shared`는 UID/GID 1000, 모드 `0700`이다. 두 호스트의 `/var/lib/remu/cephfs` 부모 디렉터리는 root 소유 `0711`로 설정했다.

각 노드의 `/etc/fstab`에는 해당 항목 하나를 추가한다.

```fstab
# node-a
remu_share_a@.remu-share=/ /var/lib/remu/cephfs/remu-share ceph noatime,_netdev,nofail,x-systemd.after=wg-quick@wgclient.service 0 0
# node-b
remu_share_b@.remu-share=/ /var/lib/remu/cephfs/remu-share ceph noatime,_netdev,nofail,x-systemd.after=wg-quick@wgclient.service 0 0
```

```sh
apt install ceph-common virtiofsd
findmnt /var/lib/remu/cephfs/remu-share
test -x /usr/libexec/virtiofsd
```

remu는 공유 폴더 VM을 시작할 때 독립 `virtiofsd`를 해당 노드의 `remud` 사용자로 실행하고, 접근을 `/var/lib/remu/cephfs/remu-share/vm-shared`로 제한한다. 백엔드는 VM별 비공개 Unix 소켓으로 연결된다. 게스트 RAM은 `memfd` 공유 매핑이며, VM 종료 시 백엔드와 소켓을 정리한다. `virtiofsd`는 `--cache never --sandbox none`으로 실행한다. `sandbox none`은 비특권 서비스 계정에서 실행하기 위한 설정이므로 `remud` 계정과 CephFS export의 파일 권한을 제한해야 한다.

## VM 연결과 게스트 마운트

RAW 또는 RBD 부트 디스크 모두 공유 폴더와 함께 쓸 수 있다. 클러스터 요청의 `boot.shared_folder`에 `remu-share`를 넣거나 CLI에서 다음과 같이 시작한다. `--node`를 생략하면 클러스터 스케줄러가 공유 폴더가 준비된 노드를 선택한다.

```sh
remu --token-file /var/lib/remu/api.token vm start --name app-a --node node-a \
  --boot-disk rbd:remu-vm/app-a-root --shared-folder remu-share
remu --token-file /var/lib/remu/api.token vm start --name app-b --node node-b \
  --boot-disk rbd:remu-vm/app-b-root --shared-folder remu-share
```

Linux VM에서 VirtIO-fs 드라이버를 로드하고 공유 태그를 마운트한다.

```sh
modprobe virtiofs
mkdir -p /mnt/remu-share
mount -t virtiofs remu-share /mnt/remu-share
```

공유 폴더를 단 VM은 동일한 파일을 볼 수 있다. 별도의 VM별 ACL이나 용량 제한은 현재 제공하지 않는다. `virtiofsd`는 비특권 `remud` 사용자로 실행되므로 실제 호스트 파일 접근은 그 계정의 권한을 넘지 못한다. VM 스냅샷에는 외부 CephFS 파일이나 VirtIO-fs 백엔드 상태가 포함되지 않으므로 공유 폴더가 달린 VM의 remu 스냅샷은 비활성화했다. CephFS 데이터는 별도로 백업해야 한다.

VM 실행 중 `virtiofsd` 또는 호스트 CephFS 연결이 끊기면 게스트 파일 작업이 실패할 수 있다. 호스트 마운트와 VM을 복구해야 한다.

두 노드의 VirtIO-fs 읽기·쓰기, QEMU 비교, 병목 분석은 [성능 개선 측정](../benchmarks/cephfs-virtiofs-optimization-20261212.md)에 정리했다.

관련 문서: [Ceph OSD·RBD 설치](ceph-rbd-install.md), [remu RBD 연결](ceph-rbd-remu.md), [클러스터 API](cluster-api.md).
