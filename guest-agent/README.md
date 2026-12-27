# REmu Guest Agent

RAW/RBD 핫플러그를 위한 Linux 게스트 측 전용 에이전트다. 현재 구현은 Rust로 작성한 AF_VSOCK 서버, 제한된 PCI 블록 장치 조회·재검색·정상 제거 요청, 메시지 프레이밍 및 입력 검증이다. remud의 VirtIO-vsock 장치와 호스트 클라이언트에 연동하여 실제 KVM VM에서 RAW와 RBD의 동적 연결, 분리 및 재연결을 검증했다.

## 빌드

기존 remud의 Go/C 빌드 의존성과 독립적인 Cargo 프로젝트다. Linux에서 musl Rust target을 설치한 뒤 빌드 스크립트를 실행한다.

```sh
rustup target add x86_64-unknown-linux-musl
bash scripts/build-guest-agent.sh x86_64

# ARM64 Linux용 별도 바이너리 (교차 컴파일)
rustup target add aarch64-unknown-linux-musl
bash scripts/build-guest-agent.sh aarch64
```

산출물은 `target/guest-agent/<target>/release/remu-guest-agent`다. 스크립트는 ELF 인터프리터와 동적 라이브러리 의존성이 없는지 검사한다. 정적 링크로 게스트의 glibc/musl 설치 상태와 무관하게 실행할 수 있으며, CPU 아키텍처와 Linux 커널의 AF_VSOCK, VirtIO-vsock, VirtIO-blk 및 sysfs/procfs 지원은 여전히 필요하다.

## 통신 및 프로토콜

Agent는 현재 게스트 포트 4050에서 AF_VSOCK SOCK_STREAM을 수신하며, 호스트 CID 2의 연결만 받아들인다. 게스트 IP, TCP 포트, SSH 및 셸 실행기를 사용하지 않는다. 호스트의 로컬 remud 및 관리 소프트웨어가 신뢰되는 구성에서 사용하는 채널이다.

양쪽 메시지는 4바이트 네트워크 바이트 순서의 길이와 UTF-8 JSON 본문으로 이루어진다. 본문 최대 크기는 16 KiB이며 프로세스 목록 응답은 최대 1 MiB다. 소켓 입출력 대기는 5초다. 요청 ID는 응답에 동일하게 포함된다.

`memory`와 `processes`의 성공 응답에 `keep_alive: true`가 있으면 VMM은 같은 VM의 통계 조회에 연결을 재사용한다. 에이전트는 통계 연결을 하나만 유지하고 12초 동안 요청이 없으면 닫는다. VMM은 연결이 끊기면 통계 요청만 새 연결에서 한 번 재시도한다. 구형 에이전트와 제어 명령은 연결당 요청과 응답을 한 번씩 주고받는다.

| 명령 | 요청 정보 | 기능 |
| --- | --- | --- |
| hello | 없음 | 프로토콜 버전, 바이너리 버전, 아키텍처, 게스트 boot ID 및 기능 조회 |
| memory | 없음 | 게스트 전체 메모리와 사용량 조회 |
| processes | 없음 | 메모리 사용량과 프로세스별 CPU·RSS 조회 |
| inspect | slot | 데이터 디스크 PCI 슬롯의 장치, serial, dev 번호 조회 |
| rescan | slot, serial, boot_id | 지정 슬롯의 올바른 VirtIO 장치 인식 확인 |
| remove | slot, serial, boot_id | 사용 중인 마운트·swap·block holder 확인, 배타적 장치 확인, flush 후 게스트 PCI 제거 |
| development_start | slot, serial, boot_id, user, port | ext4 개발 디스크 확인·마운트 및 일반 사용자 code-server 실행 |
| development_status | 없음 | 개발 세션 및 HTTP 준비 상태 조회 |
| development_stop | slot, serial, boot_id | 개발 프로세스 종료 및 정상 언마운트 |

VMM과 관리 화면의 조회 주기는 각각 3초다. VMM에서 `memory` 요청이 이어지는 동안 `processes` 응답에는 VMM에 마지막으로 반환한 메모리 값을 넣는다. 메모리 요청이 5초 이상 없으면 프로세스 조회가 자체적으로 메모리를 갱신한다. 두 요청이 공유하는 `/proc/meminfo` 측정 간격은 최소 3초다.

에이전트는 커널 스레드 통계를 15초마다 수집하고 `processes` 요청에 마지막 측정값을 반환한다. 커널 스레드는 Linux의 `PF_KTHREAD` 플래그로 구분한다. 사용자 공간 프로세스는 조회가 이어지는 동안 3초마다 갱신하고 마지막 프로세스 조회로부터 5초가 지나면 주기적인 수집을 멈춘다.

요청 예시:

```json
{"id":"operation-1","command":{"type":"hello"}}
```

변경 요청은 hello에서 조회한 현재 guest boot ID를 사용한다. 슬롯 범위는 13~19, serial은 remud에서 연결별로 부여할 고유 `remu-` 접두어 식별자다. 기존 공통 serial `remu-virtio-disk`는 제어 대상에서 제외한다. 개발 디스크는 고정된 ext4 마운트 위치 및 code-server 실행 경로를 사용하며 일반 사용자로 실행한다. 준비 방법과 관리 UI 사용 흐름은 [개발 디스크 설계](../docs/development-disk-design.md)를 참조한다.

## 실행 및 시험

```sh
./remu-guest-agent --version
# vsock이 연결된 대상 게스트에서 관리자 권한으로 실행
./remu-guest-agent serve
```

VM 시작 시 `boot.guest_agent=true` 또는 `remu vm start --guest-agent`를 지정하고, 게스트에서 에이전트 프로세스를 실행한다. 초기 노드 내부 핫플러그 API와 실제 시험 결과는 [디스크 핫플러그 설계/진행 기록](../docs/disk-hotplug-enhancement.md)에 있다.

```sh
cargo test --manifest-path guest-agent/Cargo.toml \
  --locked --target x86_64-unknown-linux-musl --target-dir target/guest-agent
```

테스트는 메시지 크기 제한, 명령/슬롯 검증, 이전 부트 ID 거절, 장치 ID 불일치, 마운트 감지 및 정상 hello 응답을 확인한다. KVM 및 Ceph가 구성된 환경의 통합 시험은 [tests/hotplug.py](../tests/hotplug.py)를 사용한다.
