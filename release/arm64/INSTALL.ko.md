# remu ARM64 설치 및 클러스터 조인

`networkonly`는 ARM64 노드를 remu 클러스터의 VXLAN과 TCP·UDP 포트포워딩에 참여시키는 실행 모드입니다. 이 노드의 포트로 들어온 트래픽은 다른 노드에서 실행 중인 VM으로 전달됩니다. 이 노드의 VM 배치 가능량은 0이며 KVM 장치 없이 실행됩니다.

이 패키지의 소스 기준은 커밋 `ca903649dacc4edee8eae0c10e794043387e8888`입니다. ARM64 Linux에서 네이티브 KVM을 이용한 실험적인 ARM64 게스트 직접 부팅도 포함합니다.

## Jetson Nano (JetPack 4)

Jetson Nano의 Ubuntu 18.04/glibc 2.27 호스트에서는 이 바이너리에 필요한 Ubuntu 24.04 사용자 공간을 Docker로 제공할 수 있습니다. 압축을 푼 패키지 디렉터리에서 다음 명령을 실행합니다.

```sh
sudo docker build --network host -t remu-networkonly:arm64 .
sudo docker run -d --name remud-jetson --restart unless-stopped \
  --network host --device /dev/net/tun:/dev/net/tun \
  --cap-drop ALL --cap-add NET_ADMIN --cap-add NET_RAW --cap-add NET_BIND_SERVICE \
  --security-opt no-new-privileges:true \
  -v remu-jetson-state:/var/lib/remu remu-networkonly:arm64
```

ARM64 VM 실행에는 호스트의 KVM 활성화와 `/dev/kvm` 접근 권한이 필요합니다. Docker 실행 명령에 `--device /dev/kvm:/dev/kvm`을 추가하고 이미지명 뒤에 `--role node --listen 127.0.0.1:8080 --snapshots /var/lib/remu`를 지정합니다. 현재 VM 백엔드는 `architecture: aarch64`, 1–8 vCPU(GICv2), 명시적인 ARM64 Linux 커널과 선택적인 initramfs 또는 EDK II UEFI를 통한 RAW virtio 블록 디스크 부팅을 지원합니다. UEFI 변수는 `<disk>.arm64-uefi-vars.fd` 파일에 저장됩니다. 동일 버전의 클러스터 컨트롤러에서 CLI `remu vm start --architecture aarch64`를 사용합니다.

Guest Agent를 사용하려면 호스트 `/dev/vhost-vsock`이 필요하며 Docker 실행 명령에 `--device /dev/vhost-vsock:/dev/vhost-vsock`을 추가합니다. VM에 `--guest-agent` 옵션을 지정하고, 패키지의 ARM64 정적 바이너리 `remu-guest-agent`를 게스트에 복사하여 `remu-guest-agent serve`를 실행합니다. 게스트 커널의 `vmw_vsock_virtio_transport` 모듈 또는 기본 드라이버가 필요합니다.

Linux 직접 부팅, RAW virtio-blk 디스크 및 virtio-net LAN으로 구성한 ARM64 VM은 전체와 증분 메모리 스냅샷을 지원합니다. CPU 및 KVM 레지스터 형식이 호환되는 ARM64 노드에서 복원합니다. UEFI와 Guest Agent가 활성화된 VM의 메모리 스냅샷은 추가 구현 대상입니다.

동일 버전 컨트롤러는 VM의 아키텍처에 맞는 노드를 선택합니다. ARM64 노드 사이의 전체·증분 상태 복제와 격리된 원본 노드의 수동 장애 복구는 노드 artifact API를 통해 지원합니다. Jetson 한 대의 두 독립 노드에서 4 vCPU의 메모리와 디스크 상태 복구를 검증했습니다. 자동 호스트 펜싱 및 클러스터 자동 장애 전환은 추가 구현 대상입니다.

Jetson의 VXLAN underlay가 MTU 1420인 WireGuard 인터페이스이면 LAN MTU를 1370 이하로 설정합니다. Docker의 브리지 필터링 정책에 따라 remu 브리지 내부 전달을 허용해야 할 수 있습니다.

## 1. ARM64 노드에 설치

이 패키지는 Ubuntu 24.04 ARM64 기준으로 빌드했습니다. 호스트에는 systemd, Linux 브리지·VXLAN·TUN/TAP 지원과 아래 런타임 패키지가 필요합니다. ARM64 노드에서 `uname -m`은 `aarch64`를 출력해야 합니다.

```sh
tar -xzf remu-networkonly-linux-arm64.tar.gz
cd remu-networkonly-linux-arm64
sha256sum -c SHA256SUMS
sudo sh ./install.sh --install-deps
sudo systemctl status remud-networkonly.service --no-pager
```

`--install-deps` 옵션은 `apt-get`으로 `iproute2`, `kmod`, `libcephfs2`, `librados2`, `librbd1`, `libseccomp2`, `libcap-ng0`을 설치합니다. 필요한 패키지가 이미 설치된 환경에서는 `sudo sh ./install.sh`만 실행하면 됩니다. 설치 스크립트는 `/dev/net/tun`이 없으면 `modprobe tun`으로 TUN/TAP 드라이버를 활성화합니다.

설치 스크립트는 `/usr/local/bin/remud-networkonly`와 `remud-networkonly.service`를 설치하고 부팅 시 서비스가 시작되도록 등록합니다. API는 기본적으로 `127.0.0.1:8080`에서 수신합니다. 첫 실행 시 `/var/lib/remu-networkonly/api.token`을 생성합니다. 같은 설치 스크립트를 다시 실행하면 바이너리를 교체하고 기존 토큰으로 서비스를 재시작합니다.

수신 주소를 바꾸려면 `/etc/default/remud-networkonly`에 예를 들어 `REMU_NETWORKONLY_LISTEN=127.0.0.1:18080`을 설정한 뒤 `sudo systemctl restart remud-networkonly.service`를 실행합니다. HTTPS 프록시나 SSH 터널도 변경한 주소를 사용해야 합니다.

## 2. 기존 클러스터에 조인

아래 예시에서 ARM64 노드 이름은 `arm-relay`, 기존 노드와 통신할 수 있는 VXLAN 사설 IPv4 주소는 `10.10.0.30`입니다. 기존 컨트롤러는 `127.0.0.1:8080`에서 실행 중입니다. 이 패키지와 같은 변경이 포함된 컨트롤러를 사용하세요.

1. ARM64 노드에서 만든 `/var/lib/remu-networkonly/api.token`을 보안 채널로 컨트롤러에 복사합니다. 이 예시에서는 컨트롤러에서 `$HOME/arm-relay.node.token` 경로를 사용합니다. 복사본의 권한은 `chmod 600 "$HOME/arm-relay.node.token"`으로 설정합니다.
2. 컨트롤러가 ARM64 노드의 API에 접근할 주소를 준비합니다. HTTP를 사용할 때는 다음 명령을 **컨트롤러 호스트의 별도 터미널**에서 실행하고 연결을 유지합니다. `operator`는 ARM64 노드에 로그인할 SSH 계정입니다.

   ```sh
   ssh -NT -o ExitOnForwardFailure=yes \
     -L 127.0.0.1:18081:127.0.0.1:8080 operator@10.10.0.30
   ```

   여러 컨트롤러를 운영한다면 모든 컨트롤러에서 접근할 수 있는 HTTPS 주소를 사용하세요. 예를 들어 신뢰할 수 있는 TLS 인증서를 사용하는 `https://arm-relay.example.com`을 ARM64 노드의 `http://127.0.0.1:8080`으로 프록시합니다. API 주소는 컨트롤러 통신에 쓰이고, UDP 4789의 VXLAN 피어 통신에는 아래 `--underlay-ip` 주소를 사용합니다.
3. **컨트롤러 호스트**에서 노드를 등록합니다. `REMU_TOKEN_FILE`에는 기존 컨트롤러의 API 토큰 경로를 지정합니다.

   ```sh
   export REMU_API_URL=http://127.0.0.1:8080
   export REMU_TOKEN_FILE=/var/lib/remu/api.token

   remu node add arm-relay \
     --url http://127.0.0.1:18081 \
     --node-token-file "$HOME/arm-relay.node.token" \
     --underlay-ip 10.10.0.30

   remu node show arm-relay
   remu network list
   ```

몇 초 뒤 `remu node show arm-relay`에서 `state`가 `ready`, `network_only`가 `true`, `available.cpus`가 `0`인지 확인합니다. 사용할 LAN에 대해 `remu network show app`을 실행하면 `arm-relay`의 적용 상태를 볼 수 있습니다. 적용이 실패하면 노드 간 UDP 4789 통신과 ARM64 노드의 `sudo journalctl -u remud-networkonly.service -n 100` 로그를 확인합니다.

## 3. 다른 노드의 VM으로 포트포워딩 확인

다음 예시는 NAT가 활성화된 클러스터 LAN `app`에서 다른 노드의 VM이 `10.42.20.10:8080`에 HTTP 서비스를 제공하는 경우입니다. LAN 이름, VM 주소, 포트를 실제 값으로 바꾸세요. 동일한 외부 포트는 해당 LAN에 이미 적용된 노드에서도 열립니다.

```sh
remu network forward create web --protocol tcp --external-port 18080 \
  --lan app --target 10.42.20.10:8080
remu network forward show web
```

`web` 규칙의 노드 목록에서 `arm-relay`가 `ready: true`인 것을 확인한 뒤, ARM64 노드의 외부 포트에 접근할 수 있는 클라이언트에서 테스트합니다.

```sh
curl --fail --max-time 10 http://10.10.0.30:18080/
```

ARM64 노드의 특정 주소에서만 포워딩 포트를 열려면 컨트롤러에서 `remu node update arm-relay --ingress-bind-ip 10.10.0.30`을 실행하세요. UDP 서비스는 규칙에 `--protocol udp`를 지정하고 고정 LAN IP를 대상으로 사용합니다.
