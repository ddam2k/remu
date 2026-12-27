# remu

`remu`는 x86-64 Linux 호스트에서 Alpine 같은 x86-64 게스트를 실행하는 Rust VMM입니다. `remud`가 `/dev/kvm`을 직접 열어 vCPU와 메모리를 관리하고, Rust로 구현된 PC 장치와 REST API를 제공합니다. `remu` CLI는 REST로 서버에 연결하거나 로컬에 빈 RAW 디스크를 만듭니다.

Vue 3·Go 관리 UI의 실행 방법은 [관리 UI README](admin-ui/README.md), 기능 목록과 설계는 [관리 UI 설계](docs/admin-ui-design.md)에 있습니다. 중지된 VM의 CephFS 백업과 복원은 [VM 아카이브](docs/vm-archive.md)를 참고하세요.

다음 개발 단계의 우선순위와 기능별 작업은 [고도화 작업목록](docs/upgrade-backlog.md)에 정리되어 있습니다. [기능 및 관리 UI 개선 검토](docs/feature-ui-review.md)에서는 VM 생성·복원·삭제와 장애 대응 과정에서 발견한 문제와 개선 기준을 다룹니다. [서비스 그룹 고도화 설계](docs/service-group-enhancement.md)와 [클러스터 고가용성 설계](docs/cluster-ha-enhancement.md)에는 단계별 구현 및 검증 기준을 기술합니다.

[RAW·RBD 디스크 핫플러그 설계](docs/disk-hotplug-enhancement.md) 및 [code-server 개발 디스크 설계](docs/development-disk-design.md)에서는 실행 중인 VM에 연결할 스토리지와 브라우저 기반 개발 환경의 관리 방안을 다룹니다.

[Guest Agent](guest-agent/README.md)는 VirtIO-vsock 연동을 위한 Rust 정적 실행 파일로 개발 중입니다.

사용자 그룹, 리소스 쿼터, 공개 범위의 도입 계획은 [그룹과 리소스 쿼터 기획](docs/group-resource-plan.md)에 있습니다.

Ceph RBD 서버 구성은 [Ceph RBD 설치 문서](docs/ceph-rbd-install.md), 모든 KVM 노드에서 RBD 부트·데이터 디스크를 사용하는 방법은 [remu–Ceph 연결 문서](docs/ceph-rbd-remu.md)에 있습니다.
VM에서 CephFS 공유 폴더를 선택하면 `remud`의 전용 스레드가 `libcephfs`로 파일을 처리하고 VirtIO-fs 장치로 제공합니다. VM별 설정과 게스트 마운트는 [CephFS 공유 폴더 문서](docs/cephfs-shared-folder.md)에 있습니다.

물리 PCI GPU는 노드별로 자동 감지하며, VFIO로 준비된 GPU를 개별 VM에 전용 할당할 수 있습니다. [GPU 패스스루 설정 및 사용 방법](docs/gpu-passthrough.md)을 참고하세요.

WSL2 노드에서는 실험적인 VirtIO DXG 프록시로 Windows GPU-P를 Linux REMu 게스트에 연결할 수 있습니다. [WSL GPU-P 설정 및 CUDA 검증](docs/gpu-p-wsl.md)을 참고하세요.

기존 VirtIO 장치와 공유 메모리를 사용하는 실험적 CUDA API 프록시는 VM을 호스트의 네이티브 CUDA 드라이버에 연결합니다. [CUDA 프록시 설정 및 검증](docs/cuda-proxy.md)을 참고하세요.

## 빌드 및 실행

Linux x86-64에서는 KVM 백엔드로 VM을 실행합니다. Linux ARM64에서는 `networkonly` 역할과 실험적인 네이티브 ARM64 KVM Linux 직접 부팅 백엔드를 지원합니다. Jetson Nano의 커널, 설치 방법, 지원하는 VM 옵션 및 추가 구현 범위는 [Jetson Nano ARM64 백엔드](docs/jetson-nano-arm64.md)를 참고하세요. 소스 빌드에는 Rust 1.88 이상이 필요합니다. x86-64 SeaBIOS 부팅에는 배포판의 독립 SeaBIOS ROM을 설치하거나 `--bios`를 지정합니다. 직접 부팅에는 펌웨어 파일이 필요 없으며, x86-64 UEFI 부팅에는 바이너리에 포함된 OVMF를 사용합니다.

Docker 이미지 가져오기는 REmu에서 OCI 레이어를 직접 RAW 디스크에 기록합니다. `amd64`와 `arm64`를 지원하며 가져오기 노드에는 대상 아키텍처의 부팅 베이스가 필요합니다. 소스 빌드에는 컨테이너 실행기를 정적으로 링크할 수 있는 C 컴파일러가 필요합니다. [Docker 이미지 가져오기와 베이스 준비](docs/cluster-api.md)

```sh
cargo build --release --locked
# REMU_DATABASE_URL을 먼저 설정합니다.
# REMU_UNDERLAY_IP에 노드의 IPv4 주소를 설정합니다.
target/release/remud --role combined --listen 127.0.0.1:8080 --node-name local --underlay-ip "$REMU_UNDERLAY_IP" --snapshots remu-snapshots
```

컨트롤러 API는 기본적으로 루프백에서 수신하고 첫 실행 시 스냅샷 디렉터리에 `api.token`을 만듭니다. CLI는 `REMU_API_URL`, `REMU_TOKEN_FILE` 또는 각 전역 플래그를 읽습니다. VM 미디어 경로는 서버가 실행된 디렉터리를 기준으로 해석합니다. `disk create`의 경로는 CLI 기준입니다.

Windows 경로에서 WSL로 실행할 때는 토큰 권한과 희소 스냅샷을 지원하는 Linux 파일시스템에 상태 디렉터리를 두세요. 예를 들어 서버에 `--snapshots "$HOME/.local/state/remu"`를 지정하고 CLI에는 `REMU_TOKEN_FILE="$HOME/.local/state/remu/api.token"`을 설정합니다.

```sh
remu disk create --size 8 alpine-install.img
remu vm start --name installer --cdrom alpine.iso alpine-install.img
remu vm console installer
remu vm stop installer

remu vm start --name alpine --cpus 2 --mem 512 alpine-install.img
remu vm list
remu vm status alpine
remu vm console --log alpine
remu vm send alpine 'uname -a'
remu vm pause alpine
remu vm resume alpine
remu vm send alpine 'poweroff'
```

시리얼 콘솔은 COM1 `ttyS0`, 115200 8N1입니다. ISO 부트 메뉴의 커널 인수에 `console=ttyS0,115200n8`을 추가하면 설치 화면을 시리얼에서 볼 수 있습니다. 대화형 콘솔에서 Ctrl+]는 접속을 종료하고 Ctrl+C는 게스트에 전달됩니다. 정상적인 게스트 종료에는 `poweroff`를 사용합니다. `--exit-on-reboot`를 지정하면 게스트 리셋 시 VM을 종료합니다.

REMu로 가져온 Docker 이미지 VM에는 COM2 `ttyS1`이 자동으로 연결됩니다. 관리자 UI의 **시리얼 콘솔**에서 명령을 실행하고, **시리얼 로그**에서 Docker 프로세스의 표준 출력과 표준 오류를 읽을 수 있습니다. 일반 VM은 관리자 UI의 **추가 시리얼 로그 포트 (ttyS1)** 또는 `remu vm start --serial-log`로 COM2를 연결할 수 있습니다. `remu vm console --port 1 <VM>`은 로그를 이어서 읽고, `--log`를 추가하면 현재 출력만 읽습니다.

### 시리얼 콘솔 크기

Linux 게스트에서 웹 시리얼 콘솔 크기를 `ttyS0`에 자동 적용하려면, 새 `remud`로 부팅한 VM에서 다음 명령을 root로 한 번 실행합니다. 실행 중인 도우미는 `top` 같은 프로그램이 열린 상태에서도 크기를 갱신합니다.

```sh
modprobe qemu_fw_cfg
sh /sys/firmware/qemu_fw_cfg/by_name/opt/remu/console-resize.sh/raw &
```

이 설정은 도우미가 실행 중인 세션에 적용됩니다. 현재 화면 크기만 적용하려면 전체 화면에서 게스트 셸로 돌아와 `resize`를 실행한 뒤 `top`을 다시 시작합니다. Alpine에서는 `busybox resize`도 사용할 수 있습니다.

## 클러스터 관리

기본 실행 모드 `combined`는 클러스터 관리 API와 로컬 KVM 노드를 함께 구동합니다. `REMU_DATABASE_URL`에 PostgreSQL 연결 정보를 설정하세요. 최초 실행 시 해당 DB에 클러스터 테이블을 생성하므로 DB 계정에 대상 스키마의 테이블 생성 권한이 필요합니다. 1차 PostgreSQL 연결은 TLS 없이 이루어지므로 신뢰된 사설망에서 사용합니다.

```sh
# REMU_DATABASE_URL은 서비스를 실행하는 환경에서 설정
target/release/remud --cluster lab --node-name lab-a --underlay-ip 192.168.10.21 --snapshots remu-snapshots

# 다른 터미널
target/release/remu cluster status
target/release/remu node list
target/release/remu node show lab-a
target/release/remu network show default
target/release/remu vm start --name alpine --cdrom /path/to/alpine.iso --mem 512
target/release/remu vm list --node lab-a
```

컨트롤러는 CPU·메모리·스토리지 조건을 충족하는 노드 중 남은 vCPU, RAM, 디스크 순으로 가용량이 많은 곳을 선택합니다. `vm start --node NAME`으로 노드를 고정할 수 있습니다. 시작 요청의 응답이 끊겼다면 동일한 `--request-id ID`와 옵션으로 재시도해 기존 VM ID를 받을 수 있습니다. `--source-node NAME`을 지정하면 부팅 파일을 원본 노드에서 실행 노드로 자동 복사하고 SHA-256으로 확인합니다. `--snapshot-template ID`와 함께 사용하면 스냅샷 디스크를 복사해 새 VM으로 콜드 부팅합니다. RAM 실행 상태는 복원하지 않습니다. 디스크는 노드의 `--snapshots`와 같은 파일시스템에 둡니다.

`--role controller`와 `--role node`로 역할을 따로 실행할 수도 있습니다. 노드 API는 기본적으로 모든 IPv4 인터페이스에서 수신합니다. `node` 모드의 기본값은 `0.0.0.0:8080`이며 `--listen`으로 바꿀 수 있습니다. `combined` 모드의 노드 API는 기본값 `0.0.0.0:8081`을 사용하며 `--node-listen`으로 바꿀 수 있습니다. 예를 들어 `--node-listen 10.1.0.10:8081`은 해당 IP에서만 수신합니다. 컨트롤러 API의 기본 주소는 `127.0.0.1:8080`입니다.

컨트롤러 CLI에서 `remu node add NAME --url URL --node-token-file PATH --underlay-ip 192.168.10.22`로 노드를 등록하고 `remu node delete NAME`으로 제거합니다. CLI 등록 URL은 로컬호스트 HTTP 또는 HTTPS를 사용합니다. 여러 컨트롤러를 운영하는 경우 모든 컨트롤러에서 도달할 수 있는 노드 URL을 등록합니다. `combined`의 자동 등록 주소는 기본적으로 노드 수신 주소를 사용하며, 모든 인터페이스에서 수신할 때는 루프백 주소를 사용합니다. `--node-url`로 등록 주소를 지정할 수도 있습니다. 등록 해제 전에 VM, RAW, 스냅샷, 관리형 아티팩트와 노드 할당을 정리해야 합니다.

`remud --role networkonly` 또는 `remud --networkonly`로 실행한 노드는 KVM 없이 VXLAN에 참여합니다. 위의 `remu node add` 명령으로 등록할 때 VXLAN에 사용할 사설 IPv4 주소를 지정합니다. `remu node show NAME`에는 `network_only: true`와 VM 배치 가능량 0이 표시됩니다. 클러스터 TCP·UDP 포트포워딩을 설정하면 이 노드도 외부 포트를 열고 다른 노드의 VM까지 트래픽을 중계합니다. ARM64 설치 및 클러스터 등록 절차는 [설치 가이드](release/arm64/INSTALL.ko.md)를 참고하세요.

`remud --role combined-networkonly`는 컨트롤러와 네트워크 전용 노드를 한 프로세스에서 실행합니다. 다른 노드의 VM을 관리할 수 있으며 로컬 VM 배치 용량은 0입니다. 기존 컨트롤러와 같은 `REMU_DATABASE_URL` 및 `--cluster`를 사용하고, 각 컨트롤러에서 등록된 모든 노드 API에 접근할 수 있게 구성합니다.

```sh
remud --role combined-networkonly --cluster lab --node-name relay \
  --underlay-ip 192.168.10.22 --listen 127.0.0.1:8080 \
  --node-listen 127.0.0.1:8081 --snapshots /var/lib/remu
```

기존 `networkonly` 노드를 전환할 때는 노드 이름, 등록 URL, underlay IP와 토큰을 유지합니다. 기존 노드 토큰을 `--snapshots` 아래의 `node-api.token`에 권한 0600으로 복사하고, 별도의 컨트롤러 토큰을 `--token-file`로 지정합니다. 컨트롤러마다 루프백 프록시를 쓰는 경우 각 호스트에서 같은 URL이 같은 노드로 연결되어야 합니다.

`combined-networkonly` 컨트롤러가 ISO 업로드를 직접 처리하려면 VM 노드와 같은 CephFS ISO 볼륨을 같은 경로에 마운트하고 `--iso-root /var/lib/remu/iso` 또는 `REMU_ISO_ROOT=/var/lib/remu/iso`를 설정합니다. 서비스 계정에 해당 디렉터리의 읽기·쓰기 권한이 필요합니다. 이 설정을 생략하면 컨트롤러는 ISO 요청을 VM 노드에 전달합니다.

`remud --role combined --disable-vm`은 KVM 없이 컨트롤러, 네트워크 및 스토리지 API를 실행합니다. RAW, QCOW2, 부팅 파일, 이미지 가져오기, 공유 폴더와 스냅샷 관리를 지원합니다. 다른 노드의 VM을 관리하거나 이 노드의 부팅 파일을 다른 노드로 복사할 수 있습니다. 공유 ISO를 직접 처리하려면 위와 같이 CephFS와 `--iso-root`를 설정합니다.

이 노드의 `vm_disabled`는 `true`, `network_only`는 `false`입니다. VM 배치 가능량은 0이며 실제 스토리지 여유 공간은 노드 상태의 `storage_free_bytes`에 표시됩니다. 기존 노드를 전환할 때는 노드 이름, URL, 토큰, 상태 디렉터리를 유지합니다.

노드 등록 시 사설 `--underlay-ip`를 지정하면 기본망의 Linux 브리지와 VXLAN 장치, 피어별 전달 항목을 자동으로 설정합니다. 노드에는 `CAP_NET_ADMIN`, `ip`, `bridge`가 필요하며, 물리망에서는 피어 사이 UDP 4789가 통과해야 합니다. `remu network show default`에서 적용 세대와 오류를 확인할 수 있습니다. 적용에 실패하면 컨트롤러가 다시 시도합니다. underlay IP를 생략한 노드는 네트워크 없는 VM만 배치할 수 있습니다.

새 클러스터의 기본 LAN MTU는 `--default-network-mtu`로 지정할 수 있습니다. 기본값은 1450이며 VXLAN MTU는 두 노드 underlay 인터페이스의 MTU에서 각각 50바이트를 뺀 값 이하여야 합니다. 클러스터 DHCP는 이 MTU를 옵션 26으로 전달합니다. 일부 게스트의 DHCP 스크립트는 옵션을 무시하므로 게스트에서 MTU가 실제 적용됐는지도 확인해야 합니다. `br_netfilter`와 호스트의 `FORWARD DROP` 정책을 함께 쓰면 브리지의 IPv4 패킷이 차단될 수 있습니다. 이 경우 [remu 인터페이스 전용 방화벽 규칙](docs/two-node-deployment.md)을 적용합니다.

현재 VXLAN 자동 구성에는 커널 장치, 피어 전달 항목, remud LAN과 브리지를 잇는 TAP, 전역 IP 예약과 LAN별 공용 송신 NAT가 포함됩니다. TCP 포워딩 규칙을 만들면 모든 노드가 같은 외부 포트를 열고, 고정 LAN IP 또는 서비스 그룹의 준비된 VM으로 연결합니다. 고정 LAN IP 대상 UDP 포워딩도 지원합니다. VM에는 원본 클라이언트 IP가 보입니다. 노드별 수신 주소는 `remu node update NAME --ingress-bind-ip IP`로 바꿀 수 있습니다. 서비스 그룹은 연결 수·CPU·메모리 기준으로 확장하고, 유휴 멤버의 연결이 끝난 뒤 축소합니다. 클러스터 가상 라우터는 `owner_node`에 상태를 모으고 다른 노드에서 게이트웨이 프레임을 중계한다. `remu router create --config router.json`으로 만들고 `remu router nodes NAME`으로 노드별 적용 상태를 확인한다. UDP 서비스 그룹, 외부 브리지망과 RAM 포함 교차 노드 스냅샷 복원은 구현되지 않았습니다. [클러스터 설계](docs/cluster-design.md) · [네트워크 통합 설계](docs/cluster-network-design.md) · [클러스터 API 명세](docs/cluster-api.md) · [두 노드 설치 기록](docs/two-node-deployment.md)

```sh
remu network create app --cidr 10.42.20.0/24 --nat-gateway-node lab-a
remu service-group create web --lan app --source-node lab-a --guest-port 80 \
  --snapshot snap-0123456789abcdef0123456789abcdef --min 0 --max 4 \
  --connections-per-second 20 --scale-in-delay-secs 120
remu network forward create web-port --external-port 8080 --service-group web
remu network forward show web-port
```

PostgreSQL과 KVM 통합 동작은 `python3 tests/cluster.py --bin target/release --iso /path/to/alpine.iso`로 확인할 수 있습니다. 두 컨트롤러와 두 노드 프로세스를 현재 호스트의 루프백에서 실행합니다.

### 인그레스

관리 UI의 **인그레스** 또는 `remu ingress`에서 도메인과 수신 포트, 경로 접두사를 VM이나 서비스 그룹에 연결할 수 있습니다. 클라이언트는 컨트롤러의 인그레스 주소로 접속합니다. 도메인 DNS를 이 주소로 지정하고, 컨트롤러의 `--ingress-bind` 또는 `REMU_INGRESS_BIND`로 수신 IP를 지정할 수 있습니다. 기본값은 `0.0.0.0`입니다.

```sh
remu ingress certificate register app-tls --certificate fullchain.pem --private-key privkey.pem
remu ingress create app-api --domain app.example.com --external-port 443 --path /api \
  --certificate app-tls --service-group web --backend-protocol http
remu ingress show app-api
```

백엔드는 HTTP, HTTPS, WebSocket, TLS WebSocket, gRPC(h2c), TLS gRPC를 사용할 수 있습니다. VM 대상에는 `--vm`과 `--guest-port`를 지정합니다. 서비스 그룹은 그룹의 게스트 포트와 준비 상태를 사용합니다. [인그레스 API와 운영 설정](docs/cluster-api.md#인그레스)

## 부팅 및 장치

VM 한 대가 KVM에서 실행되는 과정은 [remu의 KVM 실행 루프](docs/kvm-run-loop.md)에 있습니다.

| 기능 | 옵션 |
| --- | --- |
| vCPU 및 RAM | `--cpus 1..16`, `--mem 256..65536` MiB |
| 디스크 | 1~128 GiB 희소 RAW 또는 Ceph RBD, VirtIO 블록 부트 디스크 1개와 RBD 데이터 디스크 최대 7개 |
| 설치 미디어 | `--cdrom`, `--seed`, `--boot disk\|cdrom`. IDE 및 ATAPI 버스 마스터 DMA |
| 펌웨어 | `--firmware bios\|uefi`, `--bios /usr/share/seabios/bios.bin`, `--debug-firmware` |
| 커널 직접 부팅 | `--kernel`, `--initrd`, `--append` |
| 빠른 부팅 | `--fast-boot`, `--no-fast-boot` |
| 네트워크 | `--nic virtio-net\|rtl8139`, `--no-network`, `--network lan`, `--lan NAME` |
| 페이지 회수 | `--free-page-reporting`과 게스트의 `virtio_balloon` 드라이버 |

CLI의 RAW 디스크 부팅 기본값은 UEFI, 빠른 부팅, VirtIO 블록, VirtIO 네트워크입니다. RBD 디스크는 UEFI 일반 부팅을 사용합니다. REST의 생략 기본값은 SeaBIOS, IDE, RTL8139, RAM 2048 MiB, vCPU 1개입니다. RAW 디스크의 OVMF 변수는 디스크 옆의 `.uefi-vars.fd`에, RBD 디스크의 변수는 같은 Ceph 풀의 객체에 유지됩니다. 라이선스는 `remu ovmf-license`에서 확인할 수 있습니다.

빠른 부팅은 `disk.img.boot.json`에서 `kernel`, `initrd`, `args`를 읽습니다. 부팅 파일 경로는 프로필 기준입니다. 프로필을 읽거나 직접 부팅하는 데 실패하면 지정한 펌웨어로 한 번 재시도합니다. 커널 패닉 또는 알려진 Alpine·Ubuntu initramfs 오류를 감지합니다.

Linux 직접 부팅에서 새 VM은 초기 vCPU 슬롯을 기다릴 수 있습니다. 대기 중인 VM은 `starting`으로 표시되며 중지 요청을 받을 수 있습니다.

```sh
sudo bash tools/prepare-fast-boot.sh alpine-install.img 2
remu vm start --name alpine --mem 512 --free-page-reporting alpine-install.img
```

이 스크립트는 정지 상태인 디스크의 ext4 루트 파티션을 읽기 전용으로 열어 `/boot`를 읽습니다. 별도 `/boot` 파티션을 쓰는 경우 프로필을 직접 작성할 수 있습니다. 커널 또는 initrd 갱신 후 프로필을 다시 만듭니다.

Ubuntu·Rocky·Alpine을 포함한 설치 후 자동 직접 부팅 방식은 [설계 문서](docs/auto-direct-boot.md)를 참고합니다.

## 네트워크

네트워크 옵션을 생략하면 클러스터의 `default` LAN을 사용합니다. NAT, TCP·UDP 포트 포워딩, 라우터와 인그레스는 컨트롤러에서 관리합니다. [클러스터 네트워크 API](docs/cluster-api.md)를 참고하세요.

### VM 네트워크 사용량

`remu vm status <vm>`이나 `GET /v1/vms/{vm}`으로 `network_stats`를 확인할 수 있습니다. `GET /v1/vms`도 VM별로 같은 필드를 반환합니다. `rx_bytes`, `rx_packets`는 게스트 NIC로 전달된 수신량이고, `tx_bytes`, `tx_packets`는 게스트 NIC에서 백엔드가 받아들인 송신량입니다. 바이트는 Ethernet 프레임 길이를 기준으로 셉니다.

`network_stats`의 최상위 값은 VM 전체 합계이며, `interfaces`에는 가상 NIC 순서대로 LAN별 누적값이 표시됩니다. LAN 인터페이스는 `lan`에 연결된 LAN 이름도 표시합니다. 게스트 재부팅으로 카운터가 초기화되지 않으며, 새로 생성한 VM은 새 카운터로 시작합니다. 일반 VM은 종료 후 상태에서도 최종값을 확인할 수 있습니다.

## 스냅샷과 서비스 그룹

전체·증분 스냅샷을 생성해 디스크 및 실행 상태를 기록합니다. 스냅샷 디스크는 새 VM의 콜드 부팅 템플릿으로 사용할 수 있습니다.

```sh
remu vm snapshot alpine
remu vm snapshot --incremental --no-wait alpine
remu vm snapshot-status alpine <snapshot-id>
remu vm start --name alpine-a --source-node lab-a --snapshot-template <snapshot-id>
```

서비스 그룹의 부트 템플릿, 최소·최대 VM 대수, 연결 수 및 CPU·메모리 확장 정책은 [클러스터 API의 서비스 그룹](docs/cluster-api.md)에 정리되어 있습니다.

## REST API

`Authorization: Bearer <token>` 헤더를 사용합니다. 생성과 스냅샷 요청은 작업 ID 및 상태 경로를 반환합니다.

| 메서드와 경로 | 동작 |
| --- | --- |
| `POST /v1/vms` | `boot` 또는 `snapshot_template_id`와 `source_node`로 VM 시작 |
| `GET /v1/vms`, `GET /v1/vms/{vm}` | 목록 및 상태 |
| `POST /v1/vms/{vm}/pause`, `/resume`, `/stop` | 수명 주기 제어 |
| `GET /v1/vms/{vm}/console?offset=0` | 시리얼 출력 및 `X-Remu-Console-Offset` 헤더 |
| `GET /v1/vms/{vm}/console?port=1&offset=0` | COM2의 읽기 전용 로그와 해당 포트의 오프셋 |
| `POST /v1/vms/{vm}/console` | 시리얼에 1~4096 바이트 입력 |
| `POST /v1/vms/{vm}/snapshots` | `{"type":"full"}` 또는 `{"type":"incremental"}` |
| `GET /v1/vms/{vm}/snapshots/{id}` | 진행 상태, 일시정지 시간, 부모, 증분 크기 |

```sh
curl -fsS http://127.0.0.1:8080/v1/vms \
  -H "Authorization: Bearer $(cat remu-snapshots/api.token)" \
  -H 'Content-Type: application/json' \
  --data '{"name":"alpine","boot":{"disk":"alpine-install.img","fast_boot":true,"firmware":"uefi","disk_controller":"virtio-blk","nic":"virtio-net","cpus":2,"memory_mib":512}}'
```

## 테스트

`python3 tests/alpine.py --help`로 필요한 Alpine RAW 및 ISO 인수를 확인할 수 있습니다. ISO는 시리얼 콘솔을 활성화하고, 설치 디스크는 테스트 로그인 정보를 제공해야 합니다. 스크립트는 설치 디스크를 복사해 테스트합니다. 테스트에는 별도 PostgreSQL DB가 필요하며 네트워크 부팅 검증에는 `--underlay-ip`를 지정합니다. 클러스터 LAN 및 NAT 검증은 `tests/cluster_lan.py`, `tests/cluster_nat.py`를 사용합니다.

`python3 tools/benchmark.py --help`는 같은 Alpine 이미지, 커널, initrd, vCPU와 RAM을 사용하는 Firecracker 비교 실행 방법을 보여 줍니다.


[Alpine 기능 검증 및 Firecracker 측정 결과](benchmarks/alpine-wsl2.md)

[성능 병목 분석 및 개선 전후 비교](benchmarks/performance-wsl2.md)

[Alpine 부팅 p95와 디스크 쓰기 재측정](benchmarks/tail-and-storage-wsl2.md)

[OpenRC 이전 부팅 추적 및 Firecracker p95 재비교](benchmarks/openrc-boot-wsl2.md)

[Alpine VM 20대의 CPU 및 메모리 비교](benchmarks/fleet20-wsl2.md)

[VM 20대 동시 부팅 추적, 개선 및 Firecracker 재비교](benchmarks/fleet20-boot-wsl2.md)
