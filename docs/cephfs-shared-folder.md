# CephFS 공유 폴더를 remu VM에 연결

## 구성

node-a의 기존 `/dev/sda2` BlueStore OSD를 그대로 사용한다. `remu-vm` RBD 풀과 같은 OSD에 CephFS 메타데이터 풀 `remu-share-meta`, 데이터 풀 `remu-share-data`, 파일시스템 `remu-share`를 추가했다. OSD나 파티션을 다시 만들지 않는다. MON/MGR/OSD 및 MDS는 node-a에 있고, node-b는 WireGuard `10.1.0.0/24`를 통해 접근한다. 현재 복제 수는 1이므로 node-a 또는 디스크 장애 시 공유 폴더도 사용할 수 없다.

각 KVM 호스트는 CephFS를 `/var/lib/remu/cephfs/remu-share`에 마운트한다. 호스트의 `diod`가 그 안의 `/vm-shared` 디렉터리만 Unix 소켓으로 내보낸다. remu는 VM에 **VirtIO 9P 공유 폴더 장치**를 붙이고 9P 요청을 해당 소켓으로 전달한다. VM에는 Ceph 설정, CephX 키, Ceph 네트워크 권한이 필요하지 않다. VM마다 `boot.shared_folder: "remu-share"` 또는 `--shared-folder remu-share`를 명시해야 장치가 생긴다.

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

## 각 호스트의 마운트와 9P 서버

두 노드에 `ceph-common`과 `diod`를 설치한다. node-a의 서비스 사용자는 `mgkim`, node-b는 `mkkim`이며 둘 다 UID/GID 1000이다. CephFS 안의 `/vm-shared`는 UID/GID 1000, 모드 `0700`이다. 두 호스트의 `/var/lib/remu/cephfs` 부모 디렉터리는 root 소유 `0711`로 설정했다.

각 노드의 `/etc/fstab`에는 해당 항목 하나를 추가한다.

```fstab
# node-a
remu_share_a@.remu-share=/ /var/lib/remu/cephfs/remu-share ceph noatime,_netdev,nofail,x-systemd.after=wg-quick@wgclient.service 0 0
# node-b
remu_share_b@.remu-share=/ /var/lib/remu/cephfs/remu-share ceph noatime,_netdev,nofail,x-systemd.after=wg-quick@wgclient.service 0 0
```

`/etc/systemd/system/remu-diod.service`는 두 노드에 동일하게 두되 `User`, `Group`, `-U`의 사용자 이름만 바꾼다. `-S -U`는 모든 VM 요청을 해당 호스트 사용자로 매핑한다. `-e`는 내보낼 경로를 하나로 제한한다. 소켓의 부모 디렉터리는 `0700`이며 TCP 포트를 열지 않는다.

```ini
[Unit]
Description=remu CephFS shared folder 9P server
RequiresMountsFor=/var/lib/remu/cephfs/remu-share/vm-shared
After=network-online.target

[Service]
Type=simple
User=mgkim
Group=mgkim
RuntimeDirectory=remu-diod
RuntimeDirectoryMode=0700
ExecStart=/usr/sbin/diod -f -n -S -U mgkim -l /run/remu-diod/9p.sock -e /var/lib/remu/cephfs/remu-share/vm-shared
Restart=on-failure
RestartSec=2
NoNewPrivileges=true
ProtectSystem=strict
ReadWritePaths=/var/lib/remu/cephfs/remu-share/vm-shared
PrivateTmp=true

[Install]
WantedBy=multi-user.target
```

```sh
systemctl daemon-reload
systemctl enable --now remu-diod.service
findmnt /var/lib/remu/cephfs/remu-share
systemctl is-active remu-diod.service
```

## VM 연결과 게스트 마운트

RAW 또는 RBD 부트 디스크 모두 공유 폴더와 함께 쓸 수 있다. 클러스터 요청의 `boot.shared_folder`에 `remu-share`를 넣거나 CLI에서 다음과 같이 시작한다. `--node`를 생략하면 클러스터 스케줄러가 공유 폴더가 준비된 노드를 선택한다.

```sh
remu --token-file /var/lib/remu/api.token vm start --name app-a --node node-a \
  --boot-disk rbd:remu-vm/app-a-root --shared-folder remu-share
remu --token-file /var/lib/remu/api.token vm start --name app-b --node node-b \
  --boot-disk rbd:remu-vm/app-b-root --shared-folder remu-share
```

Linux VM에서 9P 및 VirtIO 9P 드라이버를 로드하고 마운트한다. `aname`은 9P 서버의 고정된 export 경로이며, CephFS 직접 마운트 경로가 아니다. `cache=none`은 두 VM에서 파일 변경을 바로 확인하기 위해 사용한다.

```sh
modprobe 9pnet_virtio
modprobe 9p
mkdir -p /mnt/remu-share
mount -t 9p -o trans=virtio,version=9p2000.L,cache=none,access=any,aname=/var/lib/remu/cephfs/remu-share/vm-shared \
  remu-share /mnt/remu-share
```

공유 폴더를 단 VM은 동일한 파일을 볼 수 있다. 별도의 VM별 ACL이나 용량 제한은 현재 제공하지 않으며, 공유 폴더의 파일 권한은 호스트 UID 1000으로 매핑된다. VM 스냅샷에는 외부 CephFS의 파일과 9P 세션이 포함되지 않으므로 공유 폴더가 달린 VM의 remu 스냅샷은 비활성화했다. CephFS 데이터는 별도로 백업해야 한다.

VM 실행 중 `remu-diod` 또는 CephFS 연결이 끊기면 해당 VM의 9P 세션은 복구되지 않는다. 서비스를 정상화한 뒤 VM을 재시작한다.

## 실제 검증 기록 — 2026-12-12

node-a와 node-b에서 CephFS 마운트 상태, `remu-diod.service` 실행 상태를 확인했다. Alpine Linux 3.25 테스트 VM을 두 노드에 각각 RAW 디스크로 부팅하고 `remu-share` 장치를 붙였다. 각 게스트는 위 옵션으로 마운트했고 부팅 로그에 `Mounting remu shared folder ... [ ok ]`가 출력됐다.

node-a VM은 `share-20261212-1025-a`에 `a-share-20261212-1025`, node-b VM은 `share-20261212-1025-b`에 `b-share-20261212-1025`를 기록했다. 각 VM이 상대 파일의 내용을 읽고 일치 여부를 확인한 뒤 각각 `a-read-b`, `b-read-a` 확인 파일을 썼다. 두 게스트의 테스트 로그에도 `WRITE_OK` 및 `READ_PEER_OK`가 기록됐다. 테스트 후 VM은 정지하고 임시 RAW 이미지와 테스트 파일은 삭제했다. 두 노드 모두 fstab 항목으로 CephFS를 재마운트하고 9P 서비스를 다시 시작해 정상 상태를 확인했다.

관련 문서: [Ceph OSD·RBD 설치](ceph-rbd-install.md), [remu RBD 연결](ceph-rbd-remu.md), [클러스터 API](cluster-api.md), [9P 비동기 처리 성능 측정](../benchmarks/cephfs-9p-async-20261212.md), [QEMU와 remu의 CephFS 공유 폴더 비교](../benchmarks/cephfs-qemu-remu-20261212.md).
