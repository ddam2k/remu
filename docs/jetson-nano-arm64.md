# Jetson Nano의 ARM64 KVM 백엔드

remu의 ARM64 실행 경로는 Linux KVM에 직접 연결하며, ARM64 Linux 커널과 장치 트리를 부팅하기 위한 가상 보드를 구현합니다. JetPack 4의 오래된 사용자 공간에서는 ARM64 remud 바이너리를 Ubuntu 24.04 기반 Docker 환경에서 실행할 수 있습니다.

## 실기기 환경

| 항목 | 확인값 |
| --- | --- |
| 장비 | NVIDIA Jetson Nano Developer Kit |
| CPU | ARM Cortex-A57 4코어, aarch64 |
| 메모리 | 3.9 GiB |
| OS | Ubuntu 18.04.6, Jetson Linux R32.7.1 |
| 기본 커널 | 4.9.253-tegra |
| 사용자 공간 | glibc 2.27, systemd 237, Docker 20.10.7 |
| 가상화 | CPU가 EL2로 시작함. NVIDIA 기본 설정에는 `CONFIG_KVM`이 비활성화됨 |
| 네트워크 | TUN/TAP, Linux bridge, VXLAN 지원 |
| Guest agent | 기본 커널의 vsock 및 vhost-vsock 비활성화 |
| GPU | Tegra 통합 Maxwell GPU, CUDA 10.2, nvhost 드라이버 |

NVIDIA R32.7.1 기반 커널 소스 및 GCC 7.3.1 크로스 컴파일러는 [NVIDIA 릴리스 페이지](https://developer.nvidia.com/embedded/linux-tegra-r3271)에서 제공합니다. 기존 장비의 `/proc/config.gz`를 사용하고 `CONFIG_KVM=y`, `CONFIG_VSOCKETS=y`, `CONFIG_VHOST_VSOCK=y`로 변경해 후보 `Image`를 빌드할 수 있습니다. 기존 부팅 이미지를 보존하여 별도의 extlinux 항목에서 후보를 검증합니다.

Tegra210의 기본 장치 트리는 GIC-400의 가상화 인터페이스와 maintenance interrupt를 생략합니다. KVM에서 VGIC를 사용하려면 장비의 정확한 보드 DTB를 확인하고 이 리소스를 추가해야 합니다. [Jetson Nano KVM 장치 트리 사례](https://forums.developer.nvidia.com/t/getting-kvm-to-work-on-nvidia-jetson-nano/183484/)를 참고하세요. 최초 실기기 부팅 시 기존 DTB를 지정한 KVM 활성화 커널이 `kvm [1]: Hyp mode initialized successfully`를 기록했습니다. 이후 nvgpu, x_tables, overlay, zram 등의 모듈에서 `disagrees about version of symbol module_layout` 오류가 발생했습니다. 기존 `/boot/Image`와 `primary` 부팅 항목은 보존했습니다.

R32.7.1 소스에서 Nano 보드별 GIC 지원 DTB 후보를 컴파일했습니다. 실제 보드의 DTS 모델을 먼저 확인하여 해당 DTB만 사용해야 합니다. 원격 연결을 복구할 때는 부팅 메뉴의 `primary` 항목을 선택하거나 SD 카드의 `/boot/extlinux/extlinux.conf`에서 기본 항목을 `primary`로 복구합니다. 원래 extlinux 설정은 `/boot/extlinux/extlinux.conf.remu-original`에도 저장했습니다.

KVM 활성화에 따른 `CONFIG_PREEMPT_NOTIFIERS` 변경은 커널 모듈의 ABI에 영향을 줍니다. 실기기에서 기존 WireGuard, nvgpu, overlay, netfilter 모듈과 후보 커널의 심볼 CRC가 일치하지 않는 것을 확인했습니다. `LOCALVERSION=-tegra-remu-kvm`으로 `Image`와 `modules`를 함께 빌드하고, 장비의 기존 WireGuard 소스도 새 커널의 `Module.symvers`에 맞추어 다시 빌드했습니다. 후보 모듈은 `/lib/modules/4.9.253-tegra-remu-kvm`에 별도로 설치하여 기본 커널 모듈을 보존합니다.

확인된 B00 보드의 DTB에 GIC-400의 CPU, 가상화 제어, 가상 CPU 인터페이스 영역과 maintenance interrupt를 추가했습니다. 초기 후보에는 수정한 정적 DTB를 지정했습니다. 다음 후보의 DTB는 부팅 중 펌웨어가 메모리 영역과 기타 노드를 보정한 `/sys/firmware/fdt`를 복사해 수정했습니다. 이전 부팅의 initramfs 주소 속성을 제거하고 새 initramfs와 함께 로드할 수 있도록 했습니다. 이 보드의 `arm,gic-400` 노드에 적용한 값은 아래와 같습니다.

```dts
reg = <0 0x50041000 0 0x1000>,
      <0 0x50042000 0 0x2000>,
      <0 0x50044000 0 0x2000>,
      <0 0x50046000 0 0x2000>;
interrupts = <1 9 0xf04>;
```

전용 커널 빌드의 WireGuard, nvgpu, overlay, br_netfilter, ip_tables, iptable_nat, zram 모듈을 `Module.symvers`와 대조한 결과 심볼 CRC 불일치는 없었습니다. 두 번째 후보를 선택한 후 반복 재부팅이 보고되었습니다. 기본 커널로 복구한 뒤 검사한 시스템 로그에는 전용 커널의 시작 기록이 없었고 `/sys/fs/pstore`도 비어 있었습니다. 이 시기에 LAN 케이블이 빠져 있었으므로 SSH 접속 실패만으로 부팅 실패의 원인을 확정할 수 없습니다.

전용 extlinux 진단 항목인 `remu-kvm-stockdtb`는 부트로더 DTB를, `remu-kvm-livedtb`는 수정된 실제 DTB를 사용합니다. 기존 커널의 `CONFIG_KEXEC` 지원을 이용한 전용 커널, 실제 DTB, initramfs의 메모리 로드와 언로드 검사도 통과했습니다. 첫 번째 `systemctl kexec` 실행은 systemd 237이 `/sbin/kexec`를 호출하는 특성 때문에 일반 재부팅으로 전환되었습니다. 해당 실행 파일을 임시 설치하여 재시도한 결과 pstore에 `kexec_core: Starting new kernel` 및 보조 CPU 종료 기록이 남았으나 이후 기본 커널로 다시 부팅했습니다.

부트로더에서 `4.9.253-tegra-remu-kvm` 커널과 NVIDIA 기본 `/boot/initrd`를 함께 지정하고 `remu-kvm-stockdtb`로 부팅한 결과 `/dev/kvm` 및 `/dev/vhost-vsock`가 생성되고 네트워크와 Docker가 정상 동작했습니다. 기존 장치 트리에서는 VM 생성 시 GICv2 장치 생성이 `ENODEV`로 실패했습니다. 동일한 커널과 기본 initramfs에 수정된 실제 DTB(`/boot/tegra210-remu-kvm-live-b00.dtb`)를 지정한 두 번째 부팅에서 `vgic-v2@50044000`, `vgic interrupt IRQ1`, `virtual timer IRQ8` 초기화까지 확인했습니다. 각 시험 부팅에서는 systemd 초기 부팅 서비스가 extlinux의 기본 항목을 `primary`로 자동 복원했습니다. 이후 실기기에서 동작한 `remu-kvm-livedtb`를 기본 항목으로 설정했으며, 호스트의 일반 재부팅 후 KVM, VGICv2, WireGuard 및 remu Docker 컨테이너의 자동 시작을 확인했습니다. 기존 `primary` 옵션과 원본 설정 파일은 복구용으로 보존되어 있습니다.

## 실행

ARM64 호스트의 `/dev/kvm`이 있는 상태에서 저장소의 `release/arm64` 디렉터리로 이동합니다.

```sh
sudo docker build --network host -t remu:arm64 .
sudo docker run -d --name remud-jetson-vm --restart unless-stopped \
  --network host --device /dev/kvm:/dev/kvm --device /dev/net/tun:/dev/net/tun \
  --device /dev/vhost-vsock:/dev/vhost-vsock \
  --cap-drop ALL --cap-add NET_ADMIN --cap-add NET_RAW --cap-add NET_BIND_SERVICE \
  --security-opt no-new-privileges:true \
  -v remu-jetson-vm-state:/var/lib/remu -v /path/to/guest-files:/fixtures:ro \
  remu:arm64 --role node --listen 127.0.0.1:8081 --snapshots /var/lib/remu
```

API 토큰은 컨테이너의 `/var/lib/remu/api.token`에 유지됩니다. 동일 버전의 컨트롤러에 노드를 등록하고 게스트 아키텍처를 명시합니다. 이전 요청 및 VM 데이터의 기본 아키텍처는 x86-64이며, 서로 다른 아키텍처의 노드는 부팅 요청을 거부합니다.

```sh
remu vm start --node jetson --name arm-linux --architecture aarch64 \
  --kernel /fixtures/vmlinuz --initrd /fixtures/initramfs.cpio.gz \
  --append 'rdinit=/init' --no-network --mem 256 --cpus 1
```

ARM64 구현은 GICv2, PSCI 0.2, ARM64 가상 타이머, 연속 RAM 주소 공간, legacy virtio-mmio 블록 및 네트워크 장치와 기존 remu RAW 디스크 및 LAN 코드를 결합합니다. GICv2의 CPU 인터페이스 수에 맞추어 1–8 vCPU를 지원합니다. 각 vCPU는 별도 호스트 스레드에서 실행하고 보조 CPU는 PSCI로 시작합니다. 일시정지 상태는 모든 vCPU가 실행을 멈춘 후에 보고합니다. 직접 부팅에서는 16550 MMIO 시리얼을, UEFI에서는 PL011 시리얼을 사용합니다. 두 부팅 방식 모두 가상 PL031 실시간 시계(RTC)를 호스트의 현재 UTC 시각으로 초기화합니다. 게스트가 부팅 중 시스템 시각을 맞추려면 커널에 PL031 드라이버와 RTC 시각을 읽는 기능이 필요합니다.

ARM64 UEFI는 내장 EDK II 펌웨어와 RAW 디스크의 EFI 시스템 파티션에서 부팅합니다. UEFI 변수는 디스크 옆의 `<disk>.arm64-uefi-vars.fd` 파일에 저장되며, Secure Boot를 등록하지 않은 기본 변수 템플릿으로 시작합니다. 폴백 부트 파일은 `EFI/BOOT/BOOTAA64.EFI`입니다.

```sh
remu vm start --node jetson --name arm-uefi --architecture aarch64 \
  --firmware uefi --disk /var/lib/remu/arm64-uefi.raw \
  --disk-controller virtio-blk --no-network --mem 512 --cpus 4
```

Guest Agent는 modern VirtIO-MMIO vsock을 통해 호스트의 `/dev/vhost-vsock`에 직접 연결합니다. VM 시작 시 `--guest-agent`를 지정하고, ARM64 배포 패키지의 정적 링크 `remu-guest-agent`를 게스트에 설치합니다. 게스트의 Linux 커널에서 VirtIO vsock 전송 모듈을 활성화한 다음 `remu-guest-agent serve`를 실행합니다. Jetson에서 4 vCPU Linux 직접 부팅과 2 vCPU UEFI 부팅 각각에 대해 ARM64 게스트 에이전트의 hello, 부팅 ID 및 VM 재부팅 후 재연결을 확인했습니다. UEFI 변수와 다중 vCPU 및 디스크 회귀 시험도 통과했습니다. PCI 디스크 핫플러그와 이에 의존하는 개발 볼륨 기능은 ARM64 MMIO 장치 버스에서 추가 구현이 필요합니다.

KVM이 꺼진 호스트에서는 [ARM64 설치 가이드](../release/arm64/INSTALL.ko.md)의 `networkonly` 역할을 사용할 수 있습니다. WireGuard underlay MTU가 1420인 경우 VXLAN LAN MTU는 1370 이하로 설정합니다. Docker의 FORWARD 정책이 DROP이고 bridge netfilter가 활성화된 호스트는 실제 사용하는 remu 브리지 내부 전달을 방화벽에서 허용해야 할 수 있습니다.

## 검증

기존 네트워크 노드에서는 Jetson 실기기에서 REST API와 자원 조회, VXLAN/bridge/TAP 생성·재적용·제거, 격리된 LAN endpoint로 TCP·UDP 전달을 검증했습니다. Linux 4.9의 TAP 장치 유형 정보를 인식하도록 보완했습니다.

네이티브 KVM 백엔드는 ARM64 크로스 빌드 및 ARM64 메모리 매핑·장치 트리·EFI zboot 로더 단위 테스트를 통과했습니다. KVM 및 VGICv2가 활성화된 Jetson에서 Alpine ARM64 Linux 게스트 부팅, 시리얼 입출력, 일시정지·재개, 재부팅, 게스트 전원 종료 및 VM 기록 정리를 실기기로 검증했습니다. RAW 디스크 연결 검증에서 Linux가 virtio-mmio 페이지 크기를 설정한 뒤 장치를 리셋하는 순서를 확인하여 페이지 크기를 유지하도록 수정했고, virtqueue 크기와 정렬을 게스트가 지정할 수 있도록 구현했습니다. 호스트 재부팅 후 VM 초기화에서 발생한 `EINTR` 문제를 보완하기 위해 vCPU 실행 타이머는 VM 초기화 완료 후 시작하고 게스트 재부팅 시 해제하도록 변경했습니다. 최종 빌드에서 RAW virtio-blk 디스크 연결, 읽기·쓰기 및 재부팅 후 데이터 유지를 포함한 VM 시험 전체를 연속 3회 통과했습니다. 게스트의 AF_PACKET 모듈을 로드한 테스트 initramfs를 사용하여 virtio-net DHCP, TCP 포트포워딩 및 테스트 LAN 정리까지 확인했습니다. x86-64 호스트의 라이브러리 테스트는 권한을 갖춘 환경에서 순차 실행하여 114개 통과, 2개 제외 결과를 확인했습니다.

다음 테스트는 새로운 KVM 노드에서 게스트 부팅, RAW 디스크 읽기·쓰기·재부팅 후 유지, 시리얼 입력, 일시정지·재개, 종료를 확인합니다.

```sh
sh tests/arm64_vm_fixture.sh /path/to/guest-files
token_dir=$(sudo docker volume inspect --format '{{.Mountpoint}}' remu-jetson-vm-state)
sudo python3 tests/arm64_vm.py --token-file "$token_dir/api.token" \
  --kernel /fixtures/vmlinuz --initrd /fixtures/initramfs.cpio.gz \
  --cpus 4 --disk /var/lib/remu/arm64-smoke.raw
```

동일한 fixture를 이용해 ARM64 virtio-net의 DHCP 주소 할당과 실제 게스트 웹 서버까지의 TCP 포트포워딩도 검사할 수 있습니다.

```sh
sudo python3 tests/arm64_network.py --token-file "$token_dir/api.token" \
  --kernel /fixtures/vmlinuz --initrd /fixtures/initramfs.cpio.gz \
  --cpus 4 --underlay-ip 10.1.0.11 --mtu 1370
```

Jetson Nano 실기기에서 1, 2, 4, 8 vCPU로 게스트를 각각 부팅했습니다. 모든 요청 CPU의 온라인 상태와 CPU별 affinity 작업 실행, 디스크 읽기·쓰기, 일시정지·재개, 재부팅 후 CPU 온라인 상태 및 디스크 데이터 유지, 전원 종료를 검증했습니다. 4 vCPU 게스트의 DHCP와 TCP 포트포워딩도 통과했습니다. 4개의 물리 코어에서 8 vCPU 구성은 호스트 스케줄러의 CPU 시간 공유를 사용합니다.

UEFI 시험은 systemd의 ARM64 EFI stub을 이용해 커널과 initramfs를 하나의 UKI로 구성한 후 GPT 디스크의 EFI 시스템 파티션에 배치합니다. UEFI 변수 시험에는 Alpine `linux-virt` APK로 만든 전체 모듈이 포함된 initramfs가 필요합니다. ARM64 장비에서 `tests/arm64_vm_fixture.sh /path/to/fixtures /path/to/linux-virt.apk`를 실행하면 커널과 모듈 버전이 일치합니다. Linux 빌드 환경의 `aarch64-linux-gnu-binutils`, `mtools`, `sfdisk`를 사용하여 다음과 같이 디스크를 생성합니다.

```sh
sh tests/arm64_uefi_fixture.sh /path/to/fixtures/vmlinuz \
  /path/to/fixtures/initramfs.cpio.gz /path/to/linuxaa64.efi.stub /path/to/uefi-smoke.raw
sudo python3 tests/arm64_vm.py --token-file "$token_dir/api.token" \
  --disk /var/lib/remu/uefi-smoke.raw --uefi --cpus 2
```

Jetson에서 EDK II 펌웨어를 통해 ARM64 Alpine Linux의 EFI 부팅, EFI 시간 서비스, EFI 변수 기록 및 게스트 재부팅 후 유지, 2 vCPU 작업 실행, 시리얼 콘솔 및 전원 종료를 검증했습니다.

## 기능별 지원 및 추가 작업

| remu 기능 | ARM64 구현 범위 |
| --- | --- |
| REST API, 클러스터 컨트롤러, VXLAN, TCP/UDP 중계 | 기존 ARM64 노드와 컨트롤러 코드 재사용 |
| ARM64 Linux VM | 네이티브 KVM 직접 부팅, 1–8 vCPU 지원 |
| RAW 디스크, LAN, 시리얼 콘솔 | 기존 장치 로직 재사용 및 ARM MMIO 연결 |
| 다중 vCPU | PSCI 보조 CPU 시작, 병렬 KVM 실행, 전체 CPU 일시정지·재개 실기기 검증 완료 |
| x86-64 Linux/Windows VM, 기존 OVMF/SeaBIOS | ARM64 KVM의 CPU 아키텍처와 호환되지 않음 |
| ARM64 UEFI | EDK II, RAW virtio-blk EFI 시스템 파티션 및 EFI 변수 저장 실기기 검증 완료 |
| OCI 이미지 기반 VM | `arm64` 선택 시 ARM64 UKI와 독립 RAW 디스크 사용. [Docker 가져오기](cluster-api.md) 참고 |
| qcow2/RBD, CephFS, 파일 전송, 그래픽, 핫플러그 | 기존 스토리지/네트워크 로직과 ARM 장치 통합 필요 |
| Guest agent | VirtIO-MMIO vsock 호스트/게스트 hello와 재부팅 후 재연결 실기기 검증 완료 |
| 메모리 스냅샷 | ARM64 Linux 직접 부팅, RAW virtio-blk 및 virtio-net LAN의 전체·증분 스냅샷 및 복구 실기기 검증 완료 |
| HA, 서비스 그룹 | ARM64 배치 필터 및 노드 간 전체·증분 실행 상태 복제, 수동 장애 복구 지원. 서비스 그룹 자동 장애 전환 및 호스트 펜싱은 추가 구현 필요 |
| CUDA GPU 프록시 | VirtIO-MMIO CUDA Driver API, VM별 로컬 Tegra 워커, CUDA 10.2 Runtime/cuBLAS/cuBLASLt bias epilogue 및 cuDNN 8.2.1 Graph/BatchNorm 호환 계층, PyTorch 1.10.0 표준 ResNet-18 및 Transformer 학습과 backend graph, in-place GEMM 및 bias GEMM 실기 검증 완료 ([CUDA 프록시](cuda-proxy.md)) |
| GPU passthrough 및 GPU-P | Tegra GPU는 nvhost 기반 SoC 플랫폼 장치이므로 기존 PCI VFIO 또는 Windows DXG 방식을 그대로 적용할 수 없음 |

### ARM64 스냅샷 검증

Linux 직접 부팅 VM에서 전체 스냅샷을 생성한 후 KVM dirty log와 virtio 장치의 메모리 쓰기 추적을 결합해 증분 스냅샷을 생성합니다. ARM64 vCPU의 코어 및 시스템 레지스터, 가상 타이머, PSCI 실행 상태, GICv2, UART, virtio-blk와 virtio-net 상태 및 LAN 임대를 저장합니다. 복원에서 저장된 메모리는 파일 기반 private 매핑을 사용하고 RAW 디스크 교체는 VM 상태 복원이 성공한 후 수행합니다. ARM64와 x86-64의 CPU 상태 형식은 아키텍처별로 검증합니다. Jetson의 Linux 4.9 VGICv2는 활성 인터럽트 우선순위 스택을 완전히 내보내지 못하므로 활성 인터럽트가 남아 있는 스냅샷 요청은 재시도할 수 있도록 실패 처리합니다. UEFI와 Guest Agent가 활성화된 VM은 현재 메모리 스냅샷 지원 범위에서 제외됩니다.

```sh
sudo python3 tests/arm64_snapshot.py --token-file "$token_dir/api.token" \
  --kernel /fixtures/vmlinuz --initrd /fixtures/initramfs.cpio.gz \
  --disk /var/lib/remu/disposable-snapshot.raw --cpus 4 --incremental
```

Jetson에서 전체 및 증분 스냅샷 복원 후 게스트 프로세스의 RAM 변수와 RAW 디스크 데이터가 해당 저장 시점으로 돌아왔고, 복원된 모든 vCPU에서 작업 실행 및 게스트 종료를 확인했습니다. 256 MiB 메모리, 4 vCPU의 테스트 VM에서 전체 스냅샷 약 62 MiB, 증분 약 2.1 MiB가 저장되었습니다. LAN VM은 `tests/arm64_network.py`의 `--snapshot-disk` 옵션으로 별도로 검증했으며, 기존 DHCP 임대와 TCP 포트포워딩이 복원 후 정상 동작했습니다. 테스트 디스크는 기존 데이터를 보존할 필요가 없는 시험 전용 RAW 파일을 지정합니다.

### ARM64 노드 간 상태 복제 및 수동 장애 복구

노드 자원 API는 `architecture`를 함께 제공하며 동일 버전의 컨트롤러는 VM과 서비스 그룹을 아키텍처가 일치하는 노드에 배치합니다. 이전 노드는 기본적으로 `x86_64`로 인식합니다.

호스트가 호환되는 ARM64 노드 사이에서는 전체 스냅샷과 후속 증분 스냅샷을 노드 API로 복제할 수 있습니다. 소스의 `POST /v1/node/artifacts/snapshot-state`에 `{"snapshot_id":"..."}`를 보내면 전체 스냅샷부터 복원 시점까지의 파일별 SHA-256 및 크기를 받습니다. 각 파일을 기존 artifact `ranges`, `chunks`, `skip`, `finalize` API로 대상 노드에 전송하고, 대상의 `POST /v1/node/artifacts/snapshot-state/import`에 체인 정보를 보내면 복원 가능한 스냅샷을 등록합니다. 노드 API 토큰이 필요합니다. 같은 체인을 재등록할 수 있으며 기존 스냅샷과 내용이 다르면 거부합니다.

복원에 사용할 대상 노드의 VM ID, 장치 설정, RAW 디스크 경로와 LAN 구성을 스냅샷과 동일하게 준비합니다. 원본 VM을 종료하고 이전 노드가 VM을 다시 실행할 수 없도록 격리한 후 대상 노드에 동일한 VM ID 및 `snapshot_id`로 VM 생성을 요청합니다. 원본 노드가 오프라인이면서 격리 여부를 확인할 수 없으면 복원 작업을 진행하면 안 됩니다. 현재는 노드 API 기반 수동 복구이며 클러스터 컨트롤러에서의 자동 소유권 이전, 지속적인 복제 일정 및 물리 호스트 펜싱은 별도로 구현해야 합니다. Jetson 한 대에서 실행한 두 노드 컨테이너의 시험은 데몬 장애 시 복구를 모사하며 물리 호스트 장애 시험에는 두 번째 ARM64 장비가 필요합니다.

`tests/arm64_ha.py`를 서로 다른 전용 Docker 볼륨을 쓰는 두 ARM64 노드에서 실행했습니다. 4 vCPU VM에서 전체·증분 스냅샷을 생성하고 복제, 역순 체인 거부, 동일 체인 재등록을 검증했습니다. 원본 노드 컨테이너를 종료하고 대상 노드에서 동일 VM ID로 복원하여 게스트 RAM 변수, RAW 디스크 기록, 4 vCPU의 CPU별 작업 실행 및 전원 종료를 확인했습니다. 이 시험은 네트워크를 끈 VM을 사용했습니다.
