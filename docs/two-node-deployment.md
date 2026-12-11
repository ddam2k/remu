# 두 노드 클러스터 설치 기록

2026-12-11에 `remu` 클러스터를 다음과 같이 설치하고 실제 VM으로 검증했다. 이 문서에는 비밀번호와 API 토큰을 기록하지 않는다.

| 노드 | 호스트 | 역할 | underlay | API |
| --- | --- | --- | --- | --- |
| `node-a` | 현재 호스트 | `combined` | `10.1.0.4` (`wgclient`) | `127.0.0.1:8080` 컨트롤러, `127.0.0.1:8081` 노드 |
| `node-b` | `10.1.0.10` | `node` | `10.1.0.10` (`wg0`) | `127.0.0.1:8081` 노드 |

두 호스트의 `/usr/local/bin/remud`, `/usr/local/bin/remu`는 동일한 릴리스 빌드다. 서비스는 `/etc/systemd/system/remud.service`로 자동 시작한다. `node-a`의 PostgreSQL 연결 문자열은 권한을 제한한 `/etc/remu/remud.env`에 저장한다. API 토큰은 `/var/lib/remu`의 각 토큰 파일에 두며, 원격 노드 토큰의 컨트롤러 측 사본은 `/etc/remu/remote-node.token`에 저장한다.

노드 API는 두 호스트 모두 루프백에 바인딩한다. `node-b`의 `remu-node-proxy.service`가 WireGuard 주소 `10.1.0.10:18081`에서 노드 API로 전달하고, `node-a`의 `remu-remote-proxy.service`가 `127.0.0.1:18081`에서 그 주소로 전달한다. 노드 등록 URL은 `http://127.0.0.1:18081`이다. 원격 프록시는 WireGuard 인터페이스에서만 듣고, 노드 API는 bearer 토큰을 요구한다. WireGuard 구간 밖으로 이 HTTP 프록시를 노출하려면 TLS를 적용해야 한다.

## MTU와 방화벽

`node-a`의 WireGuard MTU는 1420, `node-b`의 MTU는 1340이다. VXLAN의 IPv4 오버헤드 50바이트를 제외해 기본 LAN MTU를 1290으로 만들었다. 최초 클러스터 생성 시 `node-a` 서비스에 `--default-network-mtu 1290`을 지정했다. 기존 클러스터의 MTU는 이 옵션으로 변경되지 않는다.

`node-b`는 `br_netfilter`가 활성화돼 있고 Docker의 `FORWARD` 기본 정책이 `DROP`이다. ARP는 통과하지만 VM의 IP 패킷은 차단돼서, 두 호스트의 `remud.service`에 다음 시작 전 명령을 추가했다.

```ini
After=network-online.target docker.service
ExecStartPre=+/usr/local/bin/remu-bridge-forward rmd076+
```

`/usr/local/bin/remu-bridge-forward`는 저장소의 [스크립트](../scripts/remu-bridge-forward.sh)다. 현재 클러스터의 브리지, VXLAN, TAP 이름은 모두 `rmd076`으로 시작한다. 이 규칙은 해당 인터페이스 사이의 `FORWARD` 패킷만 허용하며, 서비스 재시작 시 중복 없이 다시 적용된다. 다른 클러스터에서는 실제 인터페이스 접두사를 확인해 인자를 바꿔야 한다.

클러스터 DHCP는 옵션 26으로 MTU 1290을 전달한다. Alpine virt 3.25 ISO의 기본 `/usr/share/udhcpc/default.script`는 이 옵션을 인터페이스에 적용하지 않는다. 이 게스트에서는 `ip link set eth0 mtu 1290`으로 설정해야 한다. 다른 게스트에서도 `ip link show`로 적용 여부를 확인한다.

## 검증 결과

- `remu cluster status`: 노드 2대 모두 ready, 총 24 vCPU 가용. 테스트 VM 정리 후 VM 0대.
- `remu network show default`: VNI 1, MTU 1290, 적용 세대 3, 두 노드 모두 ready, NAT 게이트웨이 `node-a`.
- 노드 조인 후 별도 VXLAN 명령 없이 두 호스트에 `rmd076b000001` 브리지, `rmd076v000001` VXLAN, `rmd076t000001` TAP이 생성됐다. VXLAN은 UDP 4789로 서로의 underlay IP를 피어로 사용한다.
- 두 호스트에서 Alpine ISO VM을 하나씩 시작했다. DHCP 주소는 `10.42.0.2`와 `10.42.0.3`; VM 간 양방향 ping, 원격 VM에서 게이트웨이와 외부 IP `1.1.1.1` ping이 성공했다.
- 두 remud 서비스를 재시작한 뒤에도 VXLAN과 방화벽 규칙이 복구되고 새 VM에서 같은 통신이 성공했다. 게스트 MTU를 1290으로 설정한 뒤 1200바이트 ICMP 페이로드가 두 방향 모두 2/2 성공했다.
- 설치 검증용 VM 6대는 정지한 뒤 클러스터 DB의 해당 기록을 제거하고 두 remud 서비스를 재시작해 정리했다.

현재 상태 조회:

```sh
remu --api-url http://127.0.0.1:8080 --token-file /var/lib/remu/api.token cluster status
remu --api-url http://127.0.0.1:8080 --token-file /var/lib/remu/api.token node list
remu --api-url http://127.0.0.1:8080 --token-file /var/lib/remu/api.token network show default
ip -d link show dev rmd076v000001
bridge fdb show dev rmd076v000001
```
