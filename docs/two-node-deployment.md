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

## 2026-12-12 두 노드 기능 테스트

### 사설 LAN과 NAT 게이트웨이

`test-lan-20261212`를 `10.42.60.0/24`, VNI 2, MTU 1290, NAT 게이트웨이 `node-a`로 생성했다. 두 노드 모두 적용 세대 1과 `ready=true`를 반환했다. Alpine VM을 각 노드에 하나씩 실행했고, DHCP 주소는 `node-a`의 `10.42.60.2`와 `node-b`의 `10.42.60.3`이었다. 게스트 MTU는 Alpine 기본 DHCP 스크립트가 적용하지 않으므로 1290으로 설정했다.

| 경로 | 결과 |
| --- | --- |
| `.2 → .3`, `.3 → .2` | 각각 ICMP 2/2 성공 |
| `node-b` VM → 게이트웨이 `10.42.60.1` | ICMP 2/2 성공 |
| `node-b` VM → 외부 `1.1.1.1` | ICMP 2/2 성공 |

### 라우터 설정과 노드 간 제한

NAT가 없는 `router-a-20261212` (`10.42.61.0/24`, VNI 3)와 `router-b-20261212` (`10.42.62.0/24`, VNI 4)를 만들었다. 두 노드 모두 각 LAN을 적용했다. 클러스터 컨트롤러의 `remu router list`는 **404**를 반환한다. 라우터는 클러스터 자원으로 관리되지 않으므로 각 노드의 `/v1/routers` API에 동일한 라우터를 수동 등록했고, 두 요청 모두 `201`을 반환했다. 설정은 두 LAN을 연결하고 `router-a → router-b` ICMP를 허용했다. 각 LAN 게스트는 DHCP의 경로 옵션으로 상대 LAN 경로를 받았다.

| 배치와 경로 | 결과 |
| --- | --- |
| 같은 `node-a`: `10.42.61.2 → 10.42.62.3` | ICMP 3/3 성공, TTL 63 |
| 다른 노드: `node-a`의 `10.42.61.2 → node-b`의 `10.42.62.2` | ICMP 0/3 |
| 반대 방향: `node-b`의 `10.42.62.2 → node-a`의 `10.42.61.2` | ICMP 0/3 |

다른 노드로 가는 패킷을 보낼 때 목적 LAN의 VXLAN TAP에서는 ICMP가 관찰되지 않았다. 당시 `src/net/lan/router.rs`의 `Routers::forward`는 목적지 MAC이 **같은 remud의 로컬 포트**에 등록된 경우에만 프레임을 전달했다. 따라서 이 버전에서는 노드 간 LAN 라우팅이 실패했다. 아래 수정·재시험 기록이 이 문제의 해결 결과다.

### 서비스 그룹 스케일 아웃

`test-lan-20261212`에 `scale-test-20261212` 그룹을 만들고 `min=1`, `max=2`, `connections_per_second=1`로 설정했다. Alpine ISO 템플릿은 멤버당 vCPU 8개, RAM 512 MiB를 사용했다. TCP 포워딩 `scale-forward-20261212`는 외부 포트 18180에서 그룹의 게스트 포트 8080으로 연결했다. 각 게스트에서 테스트용 TCP echo 서비스를 수동 실행해 준비 상태를 확인했다.

첫 멤버는 `node-b`의 `10.42.60.4`에 생성됐다. 처음 35회 연결은 모두 성공했지만, 별도로 실행 중이던 LAN 테스트 VM 두 대가 각각 vCPU 1개를 점유해 두 번째 8 vCPU 멤버는 자원 부족으로 배치되지 못했다. 이 VM들을 정지하고 90회 연결을 다시 보내자 90/90 성공했고, 두 번째 멤버가 `node-a`의 `10.42.60.2`에 생성됐다. 두 멤버의 TCP 준비 상태가 `ready=true`가 된 뒤, **두 노드 모두** 포워딩 대상 `10.42.60.4:8080`과 `10.42.60.2:8080`을 표시했다. 추가 50회 연결은 50/50 성공했고 두 멤버 모두 네트워크 수신·송신 패킷 계수가 증가했다. `node-b` 호스트의 `10.1.0.10:18180` 접속도 echo 응답을 받았다.

참고로 `node-a` 호스트에서 `127.0.0.1:18180`으로 시도한 한 연결은 reset됐지만 `10.1.0.4:18180` 연결은 성공했다. 루프백으로 포워딩 서비스를 호출해야 한다면 별도 원인 분석이 필요하다.

### 정리 후 상태

테스트 포워딩과 서비스 그룹, 노드별 수동 라우터를 삭제했다. VM 7대를 정지한 뒤 해당 VM과 테스트 LAN 3개의 DB 기록을 제거하고 두 remud 서비스를 재시작했다. VNI 2–4의 브리지·VXLAN·TAP도 두 호스트에서 제거했다. 최종 조회는 노드 2대 모두 ready, VM 0대, LAN은 `default`만 남았다.

## 2026-12-12 노드 간 라우터 수정·재시험

### 원인과 조치

이전 라우터는 목적지 MAC이 현재 remud의 로컬 VM 포트에 없으면 패킷을 버렸다. 다른 노드의 목적지 VM은 VXLAN 업링크 뒤에 있으므로 원격 LAN으로 가는 패킷이 TAP에 나타나지 않았다. 각 노드에 독립적인 상태 유지 라우터를 두는 방식도 응답이 다른 인스턴스를 통과할 수 있어 연결 상태를 공유하지 못한다.

라우터에 `owner_node`를 지정하고 컨트롤러가 PostgreSQL의 라우터 설정을 모든 노드에 적용하도록 변경했다. 소유 노드는 방화벽과 연결 상태를 유지하고, 다른 노드는 게이트웨이 MAC으로 온 프레임을 VXLAN으로 중계한다. 소유 노드는 목적지 VM이 로컬에 없으면 목적 LAN의 업링크로 라우팅한다. 노드 데몬이 재시작되면 컨트롤러가 현재 인스턴스를 확인하고 설정을 다시 적용한다. CLI의 `remu router nodes NAME`은 노드별 적용 세대·준비 상태·오류를 보여준다.

### 두 노드 검증

수정 바이너리를 `node-a`와 `node-b`에 설치했다. NAT가 없는 `route-a-20261212b` (`10.42.71.0/24`, VNI 2)와 `route-b-20261212b` (`10.42.72.0/24`, VNI 3)을 만들고, CLI에서 `node-a`를 소유자로 하는 라우터를 생성했다. 직접 노드 API 조회에서 `node-a`는 `gateway_owner=true`, `node-b`는 `false`였다. 각 노드 VM은 DHCP에서 상대 LAN의 경로를 받았다.

| 검증 | 결과 |
| --- | --- |
| `node-a` VM `10.42.71.2 → node-b` VM `10.42.72.2` ICMP | 수정 후 3/3 성공, TTL 63 |
| 반대 방향 최초 ICMP 요청 | 허용 규칙이 없을 때 0/2로 차단 |
| `remu router update`로 반대 방향 ICMP 허용 | `node-b → node-a` 3/3 성공 |
| `node-a → node-b` TCP 8080 | echo 문자열 `router-tcp-ok` 왕복 성공 |
| `node-a → node-b` UDP 9090 | echo 문자열 `router-udp-ok` 왕복 성공 |
| 두 remud 서비스 재시작 후 설정 재적용 | 소유자·중계자 설정과 규칙 4개 복구, 새 VM에서 양방향 ICMP 각각 3/3 성공 |
| 최종 바이너리 설치 후 `remu router nodes route-test-20261212b` | 두 노드 모두 적용 세대 2, `ready=true`, 오류 없음 |
| 최종 바이너리에서 새 VM으로 재검증 | DHCP 완료 후 `node-a → node-b` ICMP 3/3, `node-b → node-a` ICMP 2/2 성공 |

Alpine ISO 게스트는 DHCP MTU 옵션을 인터페이스에 적용하지 않아 테스트에서 `ip link set eth0 mtu 1290`을 사용했다.

검증 후 CLI에서 라우터를 삭제했고 두 노드의 노드 API에서 모두 404를 확인했다. 테스트 VM 6대와 LAN 2개를 정리하고 두 서비스를 재시작했다. 최종 상태는 노드 2대 모두 ready, VM 0대, LAN은 `default`만 남았으며 라우터 목록은 비어 있다. 두 노드의 설치 바이너리 SHA-256도 일치한다.
