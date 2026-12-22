# remu ARM64 설치 및 클러스터 조인

`networkonly`는 ARM64 노드를 remu 클러스터의 VXLAN과 TCP·UDP 포트포워딩에 참여시키는 실행 모드입니다. 이 노드의 포트로 들어온 트래픽은 다른 노드에서 실행 중인 VM으로 전달됩니다. 이 노드의 VM 배치 가능량은 0이며 KVM 장치 없이 실행됩니다.

이 패키지의 소스 기준은 커밋 `82b03059498f1336585a75252e5154f258ee2f7b`입니다.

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
