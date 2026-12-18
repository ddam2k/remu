# remu

`remu`는 x86-64 Linux 호스트에서 Alpine 같은 x86-64 게스트를 실행하는 Rust VMM입니다. `remud`가 `/dev/kvm`을 직접 열어 vCPU와 메모리를 관리하고, Rust로 구현된 PC 장치와 REST API를 제공합니다. `remu` CLI는 REST로 서버에 연결하거나 로컬에 빈 RAW 디스크를 만듭니다.

Vue 3·Go 관리 UI의 실행 방법은 [관리 UI README](admin-ui/README.md), 기능 목록과 설계는 [관리 UI 설계](docs/admin-ui-design.md)에 있습니다.

사용자 그룹, 리소스 쿼터, 공개 범위의 도입 계획은 [그룹과 리소스 쿼터 기획](docs/group-resource-plan.md)에 있습니다.

Ceph RBD 서버 구성은 [Ceph RBD 설치 문서](docs/ceph-rbd-install.md), 모든 KVM 노드에서 RBD 부트·데이터 디스크를 사용하는 방법은 [remu–Ceph 연결 문서](docs/ceph-rbd-remu.md)에 있습니다.
VM에서 CephFS 공유 폴더를 선택하면 `remud`의 전용 스레드가 `libcephfs`로 파일을 처리하고 VirtIO-fs 장치로 제공합니다. VM별 설정과 게스트 마운트는 [CephFS 공유 폴더 문서](docs/cephfs-shared-folder.md)에 있습니다.

## 빌드 및 실행

VM 실행에는 Linux x86-64와 KVM 접근 권한이 필요합니다. Linux ARM64에서는 `networkonly` 역할로 클러스터 네트워크에 참여할 수 있습니다. 소스 빌드에는 Rust 1.88 이상이 필요합니다. SeaBIOS 부팅에는 배포판의 독립 SeaBIOS ROM을 설치하거나 `--bios`를 지정합니다. 직접 부팅에는 펌웨어 파일이 필요 없으며, UEFI 부팅에는 바이너리에 포함된 OVMF를 사용합니다.

소스 빌드에는 내장 Docker 이미지 레이어 적용기를 위한 Go 1.24 이상과 컨테이너 실행기를 정적으로 링크할 수 있는 C 컴파일러가 필요합니다. 바이너리를 배포할 때는 [내장 OCI 적용기 라이선스 고지](licenses/oci-unpack-third-party-notices.txt)를 함께 제공합니다.

```sh
cargo build --release --locked
target/release/remud --role standalone --listen 127.0.0.1:8080 --snapshots remu-snapshots
```

단독 서버는 루프백에서 수신하고 첫 실행 시 스냅샷 디렉터리에 `api.token`을 만듭니다. CLI는 `REMU_API_URL`, `REMU_TOKEN_FILE` 또는 각 전역 플래그를 읽습니다. VM 미디어 경로는 서버가 실행된 디렉터리를 기준으로 해석합니다. `disk create`의 경로는 CLI 기준입니다.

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

기본 실행 모드 `combined`는 클러스터 관리 API와 로컬 KVM 노드를 함께 구동합니다. `REMU_DATABASE_URL`에 PostgreSQL 연결 정보를 설정하세요. 최초 실행 시 해당 DB에 클러스터 테이블을 생성하므로 DB 계정에 대상 스키마의 테이블 생성 권한이 필요합니다. 1차 PostgreSQL 연결은 TLS 없이 이루어지므로 신뢰된 사설망에서 사용합니다. 기존 로컬 전용 사용은 `--role standalone`으로 실행합니다.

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

컨트롤러 CLI에서 `remu node add NAME --url URL --node-token-file PATH --underlay-ip 192.168.10.22`로 노드를 등록하고 `remu node delete NAME`으로 제거합니다. CLI 등록 URL은 로컬호스트 HTTP 또는 HTTPS를 사용합니다. 여러 컨트롤러를 운영하는 경우 모든 컨트롤러에서 도달할 수 있는 노드 URL을 등록합니다. `combined`의 자동 등록 주소는 기본적으로 노드 수신 주소를 사용하며, 모든 인터페이스에서 수신할 때는 루프백 주소를 사용합니다. `--node-url`로 등록 주소를 지정할 수도 있습니다. 등록 해제는 노드에 실행 중인 VM이 없을 때만 허용하며 VM 디스크 파일은 삭제하지 않습니다.

`remud --role networkonly` 또는 `remud --networkonly`로 실행한 노드는 KVM 없이 VXLAN에 참여합니다. 위의 `remu node add` 명령으로 등록할 때 VXLAN에 사용할 사설 IPv4 주소를 지정합니다. `remu node show NAME`에는 `network_only: true`와 VM 배치 가능량 0이 표시됩니다. 클러스터 TCP·UDP 포트포워딩을 설정하면 이 노드도 외부 포트를 열고 다른 노드의 VM까지 트래픽을 중계합니다. ARM64 설치 및 클러스터 등록 절차는 [설치 가이드](release/arm64/INSTALL.ko.md)를 참고하세요.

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
| 네트워크 | `--nic virtio-net\|rtl8139`, `--no-network`, `--network lan\|bridge`, `--lan-nat` |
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

네트워크 옵션을 생략하면 `default` LAN(`10.42.0.0/24`)에 연결하고 NAT를 켭니다. 첫 게스트 주소는 `10.42.0.2`, 게이트웨이와 DNS는 `10.42.0.1`입니다. 포트 포워딩은 TCP와 UDP를 지원하며 반복 지정할 수 있습니다. 호스트 IP를 생략하면 `127.0.0.1`, 게스트 IP를 생략하면 해당 VM의 LAN 주소를 사용합니다.

```sh
remu vm start --hostfwd tcp:8081-:80 --hostfwd udp:5353-:53 alpine-install.img
remu vm start --network bridge --bridge-interface tap0 alpine-install.img
```

브리지 모드는 Linux에서 이미 만든 TAP을 사용하거나, `--bridge-link 127.0.0.1:8765 --bridge-key ./bridge.key`로 lemu LAN 브리지 프로토콜을 사용합니다. WSL에서 Windows의 브리지 서버에 연결할 때는 Windows용 `remu-bridge-relay.exe`를 `--bridge-helper`로 지정합니다. 릴레이 소스는 표준 라이브러리만 사용하므로 Windows에서 다음과 같이 별도로 컴파일할 수 있습니다.

```powershell
rustc --edition 2024 -O src/bin/remu-bridge-relay.rs -o remu-bridge-relay.exe
```

### VM 네트워크 사용량

`remu vm status <vm>`이나 `GET /v1/vms/{vm}`으로 `network_stats`를 확인할 수 있습니다. `GET /v1/vms`도 VM별로 같은 필드를 반환합니다. `rx_bytes`, `rx_packets`는 게스트 NIC로 전달된 수신량이고, `tx_bytes`, `tx_packets`는 게스트 NIC에서 백엔드가 받아들인 송신량입니다. 바이트는 Ethernet 프레임 길이를 기준으로 셉니다.

`network_stats`의 최상위 값은 VM 전체 합계이며, `interfaces`에는 가상 NIC 순서대로 LAN·브리지별 누적값이 표시됩니다. LAN 인터페이스는 `lan`에 연결된 LAN 이름도 표시합니다. 게스트 재부팅으로 카운터가 초기화되지 않으며, 새로 복원한 VM은 새 카운터로 시작합니다. 일반 VM은 종료 후 상태에서도 최종값을 확인할 수 있습니다. Alpine 검증은 `tests/alpine.py`의 기존 인수에 `--only network-metrics`를 추가해 실행합니다.

## 스냅샷

직접 부팅, VirtIO 블록, 선택적 VirtIO 네트워크 구성에서 RAM·CPU·장치·디스크를 저장합니다. 증분 스냅샷은 마지막으로 성공한 부모 이후 KVM 및 장치가 수정한 RAM 페이지와 디스크 블록을 저장합니다. 일시정지 상태에서 저장하면 그 상태를 유지합니다.

```sh
remu vm snapshot alpine
remu vm snapshot --incremental --no-wait alpine
remu vm snapshot-status alpine <snapshot-id>
remu vm stop alpine
remu vm restore --name alpine-a <snapshot-id>
remu vm restore --name alpine-b <snapshot-id>
```

서버 재시작 후에도 스냅샷으로 복원할 수 있습니다. 같은 스냅샷으로 복원한 VM은 읽기 전용 기반 이미지를 공유하고, RAM과 디스크 변경은 VM별 사본에 기록합니다. 변경을 보관하려면 복원한 VM에서 스냅샷을 만듭니다. LAN NAT 포트 포워딩은 각 복원 요청에서 지정하며 VM마다 호스트 포트를 다르게 사용합니다. 브리지 복원은 저장된 MAC을 사용합니다. 기존 외부 연결에는 다시 접속해야 합니다. 스냅샷은 같은 KVM CPU 모델에서 재개하며 Go `lemu` 스냅샷과는 파일 형식이 다릅니다.

스냅샷 복원 시 기본값인 `--clock rtc`는 가상 RTC를 호스트 UTC로 맞추고 KVM 시계는 저장된 값으로 복원합니다. `--clock snapshot`은 저장된 RTC도 그대로 사용합니다. `--clock realtime`은 가상 RTC를 맞추고 호스트에서 흐른 시간도 KVM 시계에 더합니다. 이 모드는 호스트 KVM의 `KVM_CLOCK_REALTIME` 지원과 호스트 타임스탬프가 포함된 스냅샷이 필요합니다. 게스트가 `kvm-clock`을 사용하는 경우 경과 시간과 타이머에도 영향을 줄 수 있습니다. 저장 전부터 있던 시스템 시각 오차는 이 모드에서도 남습니다. `tsc` 같은 다른 시간원을 사용하는 게스트에서 시스템 시각까지 동기화하려면 게스트의 시간 동기화 기능이 필요합니다.

### Alpine에서 KVM PTP로 복원 후 시스템 시각 동기화

호스트 KVM이 `KVM_HC_CLOCK_PAIRING`을 지원하고, Alpine 커널에 `ptp_kvm` 드라이버가 있으면 chronyd가 이 드라이버의 PHC를 통해 호스트 UTC를 읽습니다. 게스트 이미지에서 최초 한 번 설정하고, chronyd가 동작 중인 상태로 스냅샷을 만듭니다. 이후 기본 `--clock rtc`로 복원하면 기존 chronyd 프로세스가 다시 샘플을 읽어 `CLOCK_REALTIME`을 보정합니다. 이 과정은 IP 네트워크와 시리얼 콘솔 연결 없이 동작합니다. 테스트와 같이 게스트 시간원으로 `kvm-clock`을 선택하려면 직접 부팅 시 `--append clocksource=kvm-clock`을 지정합니다. [KVM clock pairing](https://docs.kernel.org/virt/kvm/x86/hypercalls.html#kvm-hc-clock-pairing) · [chrony PHC 설정](https://chrony-project.org/doc/4.9/chrony.conf.html#refclock)

1. Alpine 이미지에 `apk add chrony chrony-openrc`로 패키지를 설치합니다. 모듈 방식이면 `/etc/modules`에 `ptp_kvm`을 추가합니다. `/dev/ptp0`은 이 드라이버가 제공하는 장치를 가리켜야 합니다.
2. `/etc/chrony/chrony.conf`를 다음과 같이 구성합니다. `makestep 0.02 -1`은 chronyd가 시작한 지 오래된 뒤에도 보정량이 0.02초를 넘으면 시스템 시계를 직접 이동시킵니다. `maxsamples 1`은 주파수 추정을 끄고 새 PHC 측정값 하나로 시각을 보정할 수 있게 합니다. 아래 설정에서는 250ms마다 호스트 시각을 읽습니다.

   ```conf
   refclock PHC /dev/ptp0 poll -2 dpoll -2 refid KVM filter 1 maxsamples 1
   makestep 0.02 -1
   port 0
   cmdport 0
   ```

3. `/etc/conf.d/chronyd`에 다음을 추가하고 `rc-update add chronyd default`로 활성화합니다. Alpine 3.25의 chrony 4.9-r0에서 기본 seccomp 허용 목록은 PHC 조회 중 chronyd를 종료시켰으며, `-F 2`의 차단 목록 모드에서 PHC가 동작했습니다. [OpenRC 의존성 설정](https://github.com/OpenRC/openrc/blob/master/etc/rc.conf) · [chronyd seccomp 옵션](https://chrony-project.org/doc/4.9/chronyd.html)

   ```sh
   rc_need="!net"
   rc_use="!dns"
   command_args="-F 2"
   ```

호스트 통합 테스트는 Alpine 이미지의 `/etc/chrony/chrony.conf`에 `logdir /var/log/chrony`, `log refclocks`, `logchange 0.1`을 설정한 테스트 사본을 사용합니다. 로그 디렉터리를 `chrony` 소유로 만들고, `command_args`에 `-l /var/log/chrony/daemon.log`를 추가합니다. 스냅샷의 디스크 사본에서 읽을 수 있도록 ext4의 로그 디렉터리와 두 로그 파일(`refclocks.log`, `daemon.log`)에 `chattr +S`를 적용합니다.

```sh
sudo python3 tests/alpine_ptp.py --bin target/release --disk alpine-ptp.img \
  --profile alpine.img.boot.json --restore-after 12 35 58
```

테스트는 `sfdisk`, `losetup`, `e2fsck`, `debugfs`를 사용합니다. `kvm-clock` 시간원으로 VM을 직접 부팅해 저장하고, 지정된 보관 시간 뒤 네트워크가 없는 복제본을 복원합니다. 복원 명령은 REST API로 보내고, 게스트 시각 보정은 스냅샷 디스크의 chrony 로그로 확인합니다.

## VM 간 가상 LAN

같은 `remud`에서 같은 이름의 LAN에 연결한 VM은 하나의 IPv4 서브넷에서 DHCP로 서로 다른 주소를 받고, IP 주소로 직접 통신할 수 있습니다. 게스트 인터페이스는 DHCP를 사용하도록 설정합니다. NAT를 켤 때는 해당 LAN을 쓰는 모든 VM에 `--lan-nat`를 지정합니다.

```sh
remu vm start --name alpine-a --network lan --lan app --lan-cidr 10.42.20.0/24 alpine-a.img
remu vm start --name alpine-b --network lan --lan app alpine-b.img
remu vm status alpine-a
```

LAN 이름은 서브넷과 별개로 네트워크를 구분합니다. 서로 다른 이름의 LAN은 같은 CIDR을 사용해도 분리됩니다. 첫 VM이 서브넷을 정하며, `--lan-cidr`를 생략하면 `10.42.0.0/24`를 사용합니다. 해당 이름의 서브넷은 `remud`가 종료될 때까지 유지됩니다. 예약된 주소는 VM 상태의 `lan.address`에서 확인할 수 있습니다.

REST에서는 `POST /v1/vms`의 부팅 요청에 `"network":"lan","lan":"app","lan_cidr":"10.42.20.0/24"`를 지정합니다. LAN 스냅샷은 이름, 서브넷, 주소를 저장합니다. 복원 시 같은 주소가 이미 사용 중이면 충돌을 반환합니다. 원본과 동시에 실행할 복제본은 `remu vm restore --lan another-lan <snapshot-id>`로 같은 서브넷을 사용하는 별도 LAN에 복원할 수 있습니다.

### VM 한 대를 여러 LAN에 연결

`--lan NAME` 또는 `--lan NAME=CIDR`을 최대 8번 지정할 수 있습니다. VM에 LAN당 NIC 한 개를 연결하며 NIC별로 DHCP 주소를 할당합니다. 한 VM에 연결하는 LAN들의 IPv4 서브넷은 서로 겹치지 않아야 합니다. `--nic`은 첫 NIC의 종류를 정하며 추가 NIC는 VirtIO입니다.

```sh
remu vm start --name alpine-ab --network lan \
  --lan app=10.42.20.0/24 --lan db=10.42.30.0/24 alpine-ab.img
remu vm status alpine-ab
```

게스트에서 모든 NIC에 DHCP를 설정합니다. Alpine에서 두 NIC 이름이 `eth0`, `eth1`인 경우 `/etc/network/interfaces`에 아래 항목을 추가합니다. 기존 인터페이스 정의는 그대로 사용하면 됩니다.

```text
auto eth0
iface eth0 inet dhcp
auto eth1
iface eth1 inet dhcp
```

REST 요청은 `"network":"lan","lans":[{"name":"app","cidr":"10.42.20.0/24"},{"name":"db","cidr":"10.42.30.0/24"}]`를 사용합니다. 이미 존재하는 LAN은 `cidr`을 생략할 수 있습니다. VM 상태의 `lans`에는 요청 순서대로 LAN별 주소가 표시됩니다. 스냅샷은 각 NIC의 LAN과 주소를 보존합니다. 복제본을 다른 LAN에 붙일 때는 저장된 NIC 순서대로 모든 LAN 이름을 지정하고 각 NIC의 기존 서브넷을 사용합니다.

### LAN에서 NAT 사용

`--network lan --lan app=10.42.20.0/24 --lan-nat`를 지정하면 NIC 한 개에서 사설 LAN 통신과 인터넷 접속을 함께 사용합니다. DHCP는 `10.42.20.1`을 기본 게이트웨이와 DNS로 배포합니다. 여러 LAN을 붙이면 CLI의 `--lan-nat`는 첫 LAN에 적용됩니다.

```sh
remu vm start --name alpine-a --network lan \
  --lan app=10.42.20.0/24 --lan-nat alpine-a.img
remu vm start --name alpine-b --network lan --lan app --lan-nat alpine-b.img
remu vm status alpine-a
```

REST에서는 `"network":"lan","lans":[{"name":"app","cidr":"10.42.20.0/24","nat":true}]`를 사용합니다. `--hostfwd`는 NAT가 켜진 첫 LAN NIC에 연결합니다. 스냅샷은 LAN 주소와 NAT 설정을 저장합니다. 포트 포워딩 규칙은 복원 요청에도 지정합니다. `network=nat` 요청은 지원하지 않습니다.

### remud 가상 라우터

가상 라우터에 연결된 LAN 사이에서 허용된 IPv4 패킷을 전달합니다. 라우팅에는 remu가 각 LAN의 VM에 할당한 주소를 사용합니다. 아래 `router.json`은 `lan-a`의 VM이 `lan-b`의 `10.42.20.2`에서 TCP 80으로 실행되는 서비스에 직접 접속하도록 허용합니다.

```json
{
  "name": "office",
  "interfaces": [
    {"lan": "lan-a", "cidr": "10.42.10.0/24", "gateway": "10.42.10.1"},
    {"lan": "lan-b", "cidr": "10.42.20.0/24", "gateway": "10.42.20.1"}
  ],
  "rules": [
    {"action": "allow", "from": "lan-a", "to": "lan-b", "source": "10.42.10.0/24",
     "destination": "10.42.20.2/32", "protocol": "tcp", "port": 80}
  ]
}
```

```sh
remu router create --config router.json
remu router list
remu router status office
remu router update --config router.json
remu router delete office
```

- `interfaces`에 LAN과 게이트웨이 IP를 지정합니다. 새 LAN을 만들 때는 `cidr`이 필요합니다. 이미 있는 LAN은 `cidr`을 생략하면 기존 서브넷을 사용합니다. `gateway`를 생략하면 서브넷의 첫 사용 가능 주소를 사용합니다. 한 LAN은 하나의 라우터에 연결되며, 라우터에 연결한 LAN의 서브넷은 서로 겹치지 않아야 합니다.
- 연결된 서브넷으로 가는 경로를 DHCP 옵션 121로 배포합니다. 해당 옵션을 지원하는 게스트는 주소를 받을 때 경로도 설정합니다. 각 인터페이스에 `"advertise_routes": false`를 지정해 경로 배포를 끌 수 있습니다. NAT를 함께 사용하는 VM은 인터넷용 기본 경로를 유지합니다.
- 방화벽 규칙은 위에서부터 평가하고 첫 일치 규칙을 적용합니다. 기본 정책은 차단입니다. `source`와 `destination`을 생략하면 해당 LAN 전체에 적용되며, 단일 IP 또는 CIDR로 범위를 좁힐 수 있습니다. `protocol`은 `tcp`, `udp`, `icmp` 중 하나입니다. TCP·UDP에서 `port`를 생략하면 해당 프로토콜의 모든 목적지 포트가 일치합니다. ICMP 규칙은 echo 요청과 응답에 적용됩니다.
- 라우터는 허용된 연결의 응답을 추적해 반환합니다. IP 주소는 그대로 전달하며 IPv4 조각과 IP 옵션이 포함된 패킷은 차단합니다. 설정을 교체하면 이전 연결 추적 상태가 초기화됩니다. DHCP 경로는 게스트의 다음 주소 획득 시 배포되고 방화벽은 즉시 적용됩니다. 설정은 `remud`의 실행 기간 동안 유지되므로 재시작 시 JSON을 다시 적용합니다.

REST에서는 `POST /v1/routers`로 생성하고, `GET /v1/routers`와 `GET /v1/routers/{name}`으로 조회합니다. `PUT /v1/routers/{name}`에 전체 JSON을 보내면 LAN 연결과 규칙을 교체하며 `DELETE /v1/routers/{name}`으로 제거합니다. Alpine 통합 테스트에서 이 기능만 확인하려면 기존 인수에 `--only router`를 추가합니다.

#### 사설 LAN 서비스 자동 기동

동작 중인 서비스를 포함한 스냅샷을 저장하고 원본 VM을 종료합니다. `service.json`에 요청을 받을 LAN의 전용 IP와 TCP 포트, 대상 스냅샷과 게스트 포트를 지정합니다. 아래 예에서는 `office` 라우터의 `lan-a`에서 `10.42.10.100:80`으로 접속합니다.

```json
{
  "name": "web",
  "lan": "lan-a",
  "address": "10.42.10.100",
  "port": 80,
  "source": "10.42.10.0/24",
  "snapshot_id": "<snapshot-id>",
  "guest_port": 80,
  "idle_timeout_secs": 60,
  "request_timeout_secs": 120,
  "max_pending": 64
}
```

```sh
remu router service create office --config service.json
remu router service list office
remu router service status office web
remu router service delete office web
```

서비스 IP는 해당 LAN에서 예약되며, 그 LAN의 VM이 접속할 수 있습니다. `source`에 단일 IP 또는 CIDR을 지정하면 그 범위에서 오는 TCP 연결만 허용합니다. 생략하면 서비스 LAN 전체에 허용합니다. 이 등록이 해당 서비스 포트의 접근 정책이며, 일반 라우터 방화벽은 LAN 간 직접 라우팅에 적용됩니다. 대상 스냅샷은 NAT를 켠 단일 LAN 또는 라우터에 연결된 단일 LAN을 사용해야 합니다. 대상의 LAN IP도 서비스를 삭제할 때까지 예약됩니다.

백엔드가 0대인 상태에서 TCP 연결을 받으면 기존 연결을 대기시키고 VM 한 대를 복원합니다. 게스트 포트에서 연결을 받아들인 뒤 대기 중인 데이터를 전달합니다. 백엔드에는 중계 연결의 주소가 표시됩니다. 단일 LAN 백엔드에서는 해당 LAN의 DHCP 주소이며, NAT를 켠 LAN 백엔드에서는 해당 LAN의 게이트웨이 주소입니다. 시간 제한이나 대기 한도에 도달하면 연결을 닫습니다. 마지막 연결이 끝나고 유휴 조건을 충족하면 VM을 종료하며 다음 요청에 같은 스냅샷을 사용합니다. 서비스 설정은 `remud`의 실행 기간 동안 유지됩니다.

REST에서는 `/v1/routers/{router}/services`에 `POST` 또는 `GET`으로 생성·목록 조회를 합니다. `/v1/routers/{router}/services/{service}`에 `GET` 또는 `DELETE`로 상태를 조회하거나 제거합니다. Alpine 검증은 `tests/alpine.py`의 기존 인수에 `--only router-service`를 추가해 실행합니다.

서비스 상태와 목록은 최근 약 1초 동안 수락한 신규 TCP 연결 수(`connections_last_second`), 등록 이후 수락한 총 연결 수(`connections_total`), 전달 중인 연결 수(`active`), 백엔드 연결을 기다리는 연결 수(`queued`)를 제공합니다. 서비스가 VM을 종료하거나 새로 복원해도 `connections_total`은 유지됩니다. 호스트 TCP 오토스케일 그룹 상태에서도 같은 필드를 확인할 수 있습니다.

### Alpine 중계 VM에서 LAN 간 TCP 80 전달

VM A는 `lan1`, 중계 VM B는 `lan1`과 `lan2`, HTTP 서버 VM C는 `lan2`에 연결합니다. 실행 전 Alpine 이미지 B에 `apk add iptables`, 이미지 C에 `apk add busybox-extras`로 패키지를 설치합니다. 패키지 설치에 NAT를 사용했다면 설치가 끝난 VM을 종료한 뒤 아래 구성으로 시작합니다.

```sh
remu vm start --name A --network lan --lan lan1=10.42.10.0/24 alpine-a.img
remu vm start --name B --network lan --lan lan1 --lan lan2=10.42.20.0/24 alpine-b.img
remu vm start --name C --network lan --lan lan2 alpine-c.img
remu vm status B
remu vm status C
```

각 게스트 NIC는 DHCP를 사용합니다. 아래 예시는 B의 `eth0`이 `lan1`의 `10.42.10.3`, `eth1`이 `lan2`의 `10.42.20.2`를 받고, C가 `10.42.20.3`을 받은 경우입니다. `vm status`의 `lans`와 게스트의 `ip -4 addr`로 실제 주소와 인터페이스 이름을 확인합니다. Alpine B에서 `eth1`의 DHCP가 아직 시작되지 않았다면 `ip link set eth1 up`과 `udhcpc -n -q -i eth1`로 주소를 받을 수 있습니다.

C의 콘솔에서 `/ping` 응답을 제공하는 HTTP 서버를 실행합니다.

```sh
mkdir -p /tmp/ping-http
printf 'pong-from-C\n' > /tmp/ping-http/ping
/bin/busybox-extras httpd -f -p 10.42.20.3:80 -h /tmp/ping-http
```

새 전용 중계 VM B의 콘솔에서 다음 규칙을 한 번 적용합니다. `FORWARD`의 기본 정책은 `DROP`이며, B의 `lan1` 주소로 들어온 TCP 80 연결과 그 응답만 허용합니다.

```sh
B_LAN1=10.42.10.3
C_LAN2=10.42.20.3

iptables -P FORWARD DROP
iptables -A FORWARD -i eth0 -o eth1 -s 10.42.10.0/24 -p tcp -d "$C_LAN2" --dport 80 \
  -m conntrack --ctstate NEW,ESTABLISHED --ctorigdst "$B_LAN1" --ctorigdstport 80 -j ACCEPT
iptables -A FORWARD -i eth1 -o eth0 -s "$C_LAN2" -p tcp --sport 80 \
  -m conntrack --ctstate ESTABLISHED --ctorigdst "$B_LAN1" --ctorigdstport 80 -j ACCEPT
iptables -t nat -A PREROUTING -i eth0 -s 10.42.10.0/24 -p tcp -d "$B_LAN1" --dport 80 \
  -j DNAT --to-destination "$C_LAN2:80"
iptables -t nat -A POSTROUTING -o eth1 -p tcp -d "$C_LAN2" --dport 80 \
  -m conntrack --ctorigdst "$B_LAN1" --ctorigdstport 80 -j MASQUERADE
sysctl -w net.ipv4.ip_forward=1
```

`MASQUERADE`는 C가 응답을 B의 `lan2` 주소로 돌려보낼 수 있게 합니다. A에서 `wget -qO- http://10.42.10.3/ping`을 실행하면 `pong-from-C`가 반환됩니다. 이 예제의 포워딩 규칙 및 IP 포워딩 설정은 B의 실행 중 상태에 적용됩니다.

`tests/alpine.py`의 기존 Alpine 테스트 인수에 `--only iptables-lan`을 추가하면 이 테스트만 실행할 수 있습니다. Alpine 미러에 접속할 수 있는 NAT VM에서 패키지를 설치하고, 그 VM을 종료한 뒤 LAN 전용 VM 세 대를 실행합니다. A에서 받은 HTTP 200과 C의 요청 로그, B의 DNAT·MASQUERADE·FORWARD 카운터를 확인합니다. A에 C로 향하는 경로를 추가해도 B의 포트 포워딩을 거치지 않는 직접 접속이 차단되는지 검사합니다.

## TCP 오토스케일

서비스가 부팅 시 실행되는 Alpine RAW 이미지와 직접 부팅 프로필을 준비합니다. 아래 예시는 호스트 TCP 8081로 들어온 연결을 복제 VM의 80번 포트로 보냅니다.

```sh
remu autoscale create --name web --listen 127.0.0.1:8081 --guest-port 80 \
  --disk alpine.img --min 0 --max 4 --connections-per-second 10
remu autoscale status web
remu autoscale list
remu autoscale delete web
```

- 총 연결 수요는 최근 약 1초간 수락한 새 TCP 연결 수와, 그보다 먼저 수락했으면서 아직 대기 또는 처리 중인 연결 수의 합입니다. 각 연결은 한 번만 집계합니다. 총 수요를 VM당 기준값인 `--connections-per-second`로 나누어 올림하고 `min`과 `max` 범위를 적용합니다. 상태의 `connections_last_second`는 최근 새 연결만, `connection_demand`는 계산에 쓰인 총 수요를 표시합니다. HTTP keep-alive처럼 이미 열린 연결의 메시지는 같은 TCP 연결에 속합니다.
- 계산한 필요 대수가 현재 대수보다 적은 상태가 `--scale-in-delay-secs`(기본 30초) 동안 유지되면 VM 한 대를 줄입니다. 준비된 VM을 우선 유지하고, 종료 대상에는 새 TCP 연결을 할당하지 않습니다. 기존 연결이 끝나면 종료하고 다음 감축을 위해 유지 시간을 다시 셉니다. 연결 수요가 다시 늘면 진행 중인 드레인을 취소할 수 있습니다. 이 방식으로는 `max(min, 1)`대까지 줄입니다.
- `min=0`인 그룹은 새 연결이 `--idle-timeout-secs`(기본 60초) 동안 없고 대기·전송 중인 연결도 모두 끝났을 때만 0대로 줄입니다. 그룹에 스냅샷이 없으면 VM 한 대의 전체 스냅샷이 저장된 후 종료합니다. 이미 스냅샷이 있으면 그 이미지를 재사용합니다. 저장에 실패하면 VM을 유지하고 재시도합니다. 준비에 실패한 VM은 스냅샷 없이 종료하고 다음 요청에서 다시 부팅합니다.
- 0대일 때 새 TCP 연결을 호스트에서 수락한 후 게스트 포트의 TCP 핸드셰이크가 완료되면 바이트를 전달합니다. 대기 한도는 기본 512개이며 `--max-pending`과 `--request-timeout-secs`(기본 120초)로 조정합니다. 대기열이 꽉 차거나 시간이 만료된 연결은 닫습니다. 이미 전달을 시작한 연결은 해당 VM에 유지됩니다.
- `--disk`는 초기 부팅용 읽기 전용 템플릿입니다. LAN NAT 스냅샷을 사용하려면 `--snapshot <snapshot-id>`를 지정합니다. VM마다 쓰기 오버레이가 있으며, 기존 스냅샷으로 돌아갈 때 이후의 로컬 디스크 변경은 다음 복제본에 반영되지 않습니다.
- 그룹이 VM 수명 주기를 관리하며, 상태의 `ready`는 게스트 TCP 연결이 한 번 이상 성립했음을, `draining`은 기존 연결이 끝나기를 기다리는 중임을 나타냅니다. VM별 `active`에서 전달 중인 연결 수를 확인할 수 있습니다. 그룹은 remud가 실행되는 동안 활성화됩니다. 저장된 스냅샷 ID는 `status`에서 확인할 수 있으며, 서버 재시작 후 해당 ID로 그룹을 다시 만들 수 있습니다.

CPU와 게스트 메모리도 증설·감축 기준으로 설정할 수 있습니다.

```sh
remu autoscale create --name web --listen 127.0.0.1:8081 --guest-port 80 \
  --disk alpine.img --min 1 --max 8 --cpu-target-percent 65 --memory-target-percent 75
```

- CPU는 1초 동안 VM의 vCPU 스레드가 사용한 CPU 시간을 설정된 vCPU 수로 나눈 비율입니다. 메모리는 VirtIO balloon 통계로 읽은 게스트의 `(MemTotal - MemAvailable) / MemTotal`입니다.
- 지표마다 VM별 사용률을 합한 뒤 설정한 목표치로 나누어 올림합니다. TCP 연결 수요, CPU, 메모리에서 계산한 대수 중 가장 큰 값을 적용합니다. 감축은 기존 지연과 연결 드레인을 따르며, 설정한 지표의 표본이 충분해야 진행합니다. `min=0` 그룹은 TCP 유휴 조건과 함께 CPU·메모리 수요가 목표치 이내일 때 0대로 줄입니다.
- 목표를 설정한 지표만 규모 결정에 사용합니다. CPU는 기존 스냅샷에서 사용할 수 있습니다. 메모리 목표를 지정한 디스크 기반 그룹은 자동으로 통계를 활성화하며, 게스트 커널에 `virtio_balloon` 드라이버가 필요합니다. 스냅샷 기반 그룹은 `remu vm start --memory-stats` 또는 `boot.memory_stats: true`로 시작한 VM의 스냅샷을 사용합니다.
- 그룹과 VM별 `cpu_percent`, `memory_percent`를 상태에서 조회할 수 있습니다. 실행 후 3초가 지난 VM부터 집계하며, 그룹 수치는 유효한 VM 표본의 평균입니다. `resource_metrics_ready`는 설정한 모든 지표의 최신 표본을 수집했음을 나타냅니다.

REST API에서는 `POST /v1/autoscale`로 그룹을 만들고, `GET /v1/autoscale`과 `GET /v1/autoscale/{group}`으로 상태를 조회합니다. `DELETE /v1/autoscale/{group}`은 TCP 리스너를 닫고 그룹 VM을 종료합니다. 생성 요청은 `name`, `listen`, `guest_port`, `min`, `max`, `connections_per_second`, `cpu_target_percent`, `memory_target_percent`, `idle_timeout_secs`, `scale_in_delay_secs`, `request_timeout_secs`, `max_pending`과 부팅 원본인 `boot` 또는 `snapshot_id`를 받습니다. 호스트 리스너에 0번 포트를 지정하면 실제 배정된 주소를 응답으로 반환합니다.

## REST API

`Authorization: Bearer <token>` 헤더를 사용합니다. 생성과 스냅샷 요청은 작업 ID 및 상태 경로를 반환합니다.

| 메서드와 경로 | 동작 |
| --- | --- |
| `POST /v1/vms` | `boot` 또는 `snapshot_id`로 VM 시작. 복원 시 `restore_clock`에 `rtc`, `snapshot`, `realtime` 지정 가능 |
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

`python3 tests/alpine.py --help`로 필요한 Alpine RAW 및 ISO 인수를 확인할 수 있습니다. ISO는 시리얼 콘솔을 활성화하고, 설치 디스크는 테스트 로그인 정보를 제공해야 합니다. 스크립트는 설치 디스크를 복사해 테스트합니다. `--bridge` 테스트에는 기존 호스트 네트워크를 건드리지 않고 임시 Linux TAP 및 브리지를 만들 수 있는 권한과 `dnsmasq`가 필요합니다. TCP·UDP 검증용 소형 게스트 프로그램은 호스트의 `cc`로 빌드합니다.

`python3 tools/benchmark.py --help`는 같은 Alpine 이미지, 커널, initrd, vCPU와 RAM을 사용하는 Firecracker 비교 실행 방법을 보여 줍니다.


[Alpine 기능 검증 및 Firecracker 측정 결과](benchmarks/alpine-wsl2.md)

[성능 병목 분석 및 개선 전후 비교](benchmarks/performance-wsl2.md)

[Alpine 부팅 p95와 디스크 쓰기 재측정](benchmarks/tail-and-storage-wsl2.md)

[OpenRC 이전 부팅 추적 및 Firecracker p95 재비교](benchmarks/openrc-boot-wsl2.md)

[Alpine VM 20대의 CPU 및 메모리 비교](benchmarks/fleet20-wsl2.md)

[VM 20대 동시 부팅 추적, 개선 및 Firecracker 재비교](benchmarks/fleet20-boot-wsl2.md)

[Alpine VM 20대의 스냅샷 복원 비교](benchmarks/snapshot-fleet20-wsl2.md)
