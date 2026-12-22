# code-server 개발 디스크 연동 상세 설계

상태: 구현 제안  
상위 작업: [고도화 작업목록 — DEV-01~07](upgrade-backlog.md#9-code-server-개발-디스크)  
의존 기능: [RAW·RBD 디스크 핫플러그 설계](disk-hotplug-enhancement.md)

## 1. 목표

code-server와 필요한 런타임이 미리 준비된 개발 디스크를 실행 중인 VM에 연결한다. 브라우저에서 VM의 CPU, 메모리, GPU 및 네트워크를 사용해 코드 편집·빌드·디버깅을 수행하고, 작업이 끝나면 개발 디스크 및 접속 세션을 분리한다. VM의 기존 애플리케이션은 계속 실행된다.

일반 VM, 컨테이너 VM 및 GPU VM 중에서 운영체제·장치·Guest Agent 호환성 검증을 통과한 VM을 대상으로 한다. code-server는 게스트 내부의 일반 사용자로 실행하여 해당 VM의 컴파일러·Python·GPU 드라이버와 개발 도구를 사용할 수 있게 한다.

## 2. 개발 디스크 유형 및 데이터 구성

| 유형 | 위치 및 모드 | 용도 |
| --- | --- | --- |
| 도구 템플릿 | 버전 고정 RAW / RBD 스냅샷, 읽기 전용 | code-server, Node.js 런타임, 초기 실행 정보 |
| 이동형 workspace | 사용자별 RAW 오버레이 또는 RBD 클론·전용 볼륨, 읽기·쓰기 | 프로젝트, 설정, 확장 기능, 캐시 및 사용자 데이터 |
| 기존 VM workspace | 게스트의 기존 사용자 디렉터리, 읽기·쓰기 | 개발 디스크 실행 파일만 연결하여 기존 VM의 파일 작업 |

초기 연동은 도구와 workspace를 합친 **사용자 전용 개발 디스크**에서 지원한다. 운영자가 버전별 도구 템플릿에서 사용자별 RAW 오버레이 또는 RBD 클론을 준비하고 이를 연결한다. 본격적인 공유 단계에서는 도구 템플릿을 읽기 전용으로 연결하고 사용자 저장소를 별도로 연결할 수 있도록 한다.

개발 환경을 다른 VM에서 재사용하려는 경우 공유 Ceph RBD를 기본 권장 유형으로 한다. RAW는 같은 노드 VM 사이의 개발 환경 또는 Ceph 없이 운영하는 환경에 적합하다. 동일 쓰기 가능 workspace는 한 번에 한 VM에서 사용하며 공유 파일시스템을 이용한 공동 작업은 별도의 기능으로 설계한다.

### 2.1 디렉터리 및 상태 보존

예상 구조(마운트 루트의 예 `/mnt/remu-dev/<attachment-id>`):

```text
/
├── manifest.json
├── tools/
│   └── code-server/
│       ├── bin/code-server
│       └── lib/
├── workspace/
├── profile/
│   ├── user-data/
│   └── extensions/
└── cache/
```

단일 사용자 클론은 도구와 workspace 경로를 함께 제공할 수 있다. 제공자 관리 템플릿의 고정 버전과 사용자 쓰기 영역은 논리적으로 구분한다. 도구 전용 공유 볼륨 모드에서는 `tools/`를 읽기 전용 볼륨으로 마운트하고 프로젝트·프로필·캐시·로그를 별도의 쓰기 가능 볼륨 또는 해당 VM의 사용자 디렉터리에 저장한다.

code-server 설정 및 확장 프로그램 저장 위치를 실행 설정에서 명시한다. 임시 실행 정보와 인증 관련 비밀은 사용자 개발 디스크의 공용 템플릿에 저장하지 않으며 세션별 보호된 런타임 디렉터리에 둔다. [code-server 설정 및 데이터 디렉터리](https://coder.com/docs/code-server/FAQ)

### 2.2 호환 매니페스트

발행한 도구 이미지의 매니페스트에는 다음 정보를 기록한다.

```json
{
  "format_version": 1,
  "name": "code-server",
  "version": "<pinned-release>",
  "architecture": "amd64",
  "platform": "linux",
  "libc": { "family": "glibc", "minimum": "2.28" },
  "libstdcxx_minimum": "GLIBCXX_3.4.21",
  "entrypoint": "tools/code-server/bin/code-server",
  "bundle_sha256": "<published-bundle-hash>"
}
```

전체 디스크 이미지 체크섬은 발행 저장소 레코드에 별도로 보존한다. 매니페스트의 `bundle_sha256`는 code-server 실행 파일과 의존 파일의 배포 번들 체크섬으로 정의한다.

code-server 공식 독립 패키지는 Linux의 glibc 및 libstdc++ 요구 조건이 있다. Alpine처럼 musl 기반인 게스트는 별도의 호환 아티팩트를 만들고 시험한 뒤 지원 행렬에 추가한다. VM 커널의 GPU 드라이버, CUDA 런타임 및 확장 프로그램별 시스템 의존성도 이미지에서 선언할 수 있게 한다. [code-server 설치 및 호환 요구 사항](https://coder.com/docs/code-server/install)

## 3. DEV-01 — 템플릿 발행 및 개발 디스크 생성

### 3.1 발행

1. 지원할 code-server 버전 및 게스트 ABI를 선택하고 신뢰할 수 있는 버전 고정 배포물을 확보한다.
2. 관리형 RAW 또는 RBD 템플릿 파일시스템을 만들고 standalone 실행 파일, 매니페스트, 라이선스 고지 및 승인된 기본 개발 도구를 포함한다.
3. 테스트 VM에서 정상 실행·종료 및 데이터 디렉터리 분리를 검증한다. 파일시스템을 정상 언마운트하고 이미지 또는 snapshot을 불변 템플릿으로 등록한다.
4. 관리 UI에서 템플릿 버전, 지원 OS 및 아키텍처, 용량, 위치, 체크섬, 그룹 공개 범위, 준비 상태를 표시한다.

실제 템플릿 생성과 업로드는 기존 RAW 관리, 아티팩트 및 RBD 관리 작업을 활용한다. 템플릿의 설치·실행 정보는 데이터 파일로 해석하며 Guest Agent는 승인된 개발 디스크 형식과 엔트리포인트만 사용한다. 임의의 디스크 내부 설치 스크립트를 자동 실행하는 동작을 제공하지 않는다.

### 3.2 사용자 개발 디스크 생성

원본 템플릿을 선택하여 사용자 소유 그룹의 RAW 오버레이 또는 RBD 클론을 생성한다. 저장소 용량과 그룹 쿼터를 기존 예약·정산 절차에 따라 적용하고 실제 클론 및 부모 종속성을 기록한다.

클론의 이름과 저장소 식별자를 재시도 사이에 유지한다. 실행 중인 다른 VM에서 동일한 쓰기 가능 개발 디스크를 요청하면 이미 사용 중인 볼륨으로 응답한다.

선택적으로 독립 RBD workspace만 준비하고 읽기 전용 도구 템플릿을 나중에 연결하는 방식도 DEV-06에서 제공한다. 여러 개발 디스크를 사용하는 작업은 필요한 모든 슬롯과 볼륨 자원을 하나의 계획으로 확보한다.

## 4. DEV-02~03 — 연결 세션, Guest Agent 및 실행 관리

### 4.1 구성

```mermaid
flowchart LR
    B["사용자 브라우저"] <-->|HTTPS 및 WebSocket| W["REmu 개발 접속 프록시"]
    W <--> C["클러스터 관리·세션 API"]
    C --> N["remud 실행 노드"]
    N --> A["Guest Agent"]
    T["읽기 전용 도구 템플릿 또는 사용자 클론"] -->|VirtIO-blk| V
    D["선택적 RBD workspace"] -->|VirtIO-blk| V
    subgraph V["실행 중인 VM"]
        A -->|일반 사용자 실행| S["code-server"]
        S <--> F["workspace 및 사용자 설정"]
        S --> R["VM의 CPU · GPU"]
    end
    W <-->|관리된 내부 연결| S
```

code-server를 VM의 일반 개발 사용자 권한으로 실행한다. Guest Agent는 마운트·디스크 인식·서비스 실행 상태를 제어하는 제한된 인터페이스를 제공한다. 실제 UID/GID, 작업 폴더 접근 권한 및 OS 호환성을 검증하고 사용자에게 연결할 계정을 표시한다. 관리 서버의 로그인 및 API 토큰을 게스트 런타임에 전달하지 않는다.

### 4.2 세션과 상태 저장

| 모델 | 주요 필드 |
| --- | --- |
| 개발 템플릿 | template_id, version, volume/snapshot reference, manifest, checksum, os/arch, group, status |
| 개발 디스크 | dev_disk_id, template_id, workspace volume, owner, group, storage_type, status |
| 개발 세션 | session_id, vm_id, actor, guest_user, disk IDs, attachment IDs, preferred_workspace, VM instance, generation, phase, error, created_at |
| 접속 경로 | session_id, backend VM/port 또는 Agent 터널, active, authorized access |

초기에는 VM당 활성 code-server 세션 한 개와 쓰기 가능 개발 디스크당 활성 연결 한 개를 지원한다. 여러 브라우저가 동일 세션을 조회하는 것은 명시적으로 승인된 동일 사용자 범위에서만 허용한다. 공유 개발 기능은 별도 권한 모델이 마련된 뒤 제공한다.

개발 세션의 디스크 연결은 HP-03의 session 수명 주기를 사용한다. 연결 자체가 임시이고 개발 볼륨 및 소스 데이터는 보존된다. VM 재시작 후에는 새 세션을 명시적으로 다시 연결하며 자동 시작을 선택하는 옵션은 후속 범위로 둔다.

### 4.3 연결 흐름

1. VM 상태가 running이고 지원되는 노드·플랫폼·Guest Agent인지 확인한다. 템플릿 ABI, 그룹 권한, 필요한 슬롯 및 저장소 예약, 기존 세션 유무를 확인한다.
2. 개발 세션 작업을 만들고 HP-03의 연결 ID 및 작업 ID로 개발 디스크를 연결한다. 중복 호출에서 같은 작업을 조회한다.
3. Guest Agent가 안정된 장치 ID로 연결된 볼륨과 예상 파일시스템을 확인한다. 기존 파일시스템을 초기화하지 않고 지정 mount namespace 및 경로에 마운트한다.
4. 초기 개발 계정만 해당 쓰기 가능 디렉터리를 사용하도록 권한을 검증한다. 자동 실행 대상의 엔트리포인트와 번들 정보는 관리 저장소에 등록한 발행 버전에서 확인한다. 사용자가 변경한 클론의 내용을 특권 Agent 프로세스에서 실행하는 동작은 허용하지 않는다.
5. code-server를 특정 일반 사용자 세션에서 실행한다. 사용자 데이터, 확장 폴더, 작업 폴더와 임시 경로를 명시한다. stdout/stderr에서 비밀을 제외한 상태를 보고한다.
6. 서비스의 프로세스 상태와 내부 HTTP 준비 상태를 확인한다. 준비 확인 전에는 사용자 접속 URL을 활성화하지 않는다.
7. 접속 프록시가 세션 소유 권한 및 VM 접근 권한을 확인한 뒤 브라우저 URL을 제공한다.

```mermaid
stateDiagram-v2
    [*] --> attaching
    attaching --> mounting
    mounting --> starting
    starting --> ready
    ready --> disconnecting
    disconnecting --> stopping
    stopping --> unmounting
    unmounting --> detaching
    detaching --> detached
    attaching --> blocked
    mounting --> blocked
    starting --> blocked
    stopping --> blocked
    unmounting --> blocked
    detaching --> blocked
    blocked --> attaching: inspect and resume
```

이미 마운트됐거나 이미 실행 중인 서비스의 상태가 일치하면 기존 작업을 재사용한다. 막힌 작업의 재시도는 진행 단계를 검사하여 그에 맞는 복구를 수행한다.

### 4.4 종료 및 분리

브라우저 닫기와 개발 디스크 분리는 서로 다른 사용자 선택이다.

| 사용자 작업 | 처리 |
| --- | --- |
| 브라우저 닫기 | 서비스 및 디스크 연결 유지, 다시 브라우저 열기 가능 |
| 개발 서버 중지 | 접속 경로 종료, code-server 프로세스 정리. 디스크 연결 유지 |
| 개발 서버 재개 | 같은 개발 디스크로 프로세스 및 접속 경로 재생성 |
| 개발 디스크 분리 | 접속 종료, 서비스 정지, 정상 언마운트 및 블록 디스크 분리 |

분리를 요청하면 새로운 접속을 종료시키고 사용자에게 저장되지 않은 편집 내용이나 실행 중 작업을 정리하도록 사전 안내한다. Agent는 code-server와 관리 대상 자식 프로세스를 정상 종료한다. 개발 디스크를 사용 중인 독립 빌드, 터미널, 작업 프로세스가 남아 있으면 분리를 보류하고 관련 상태를 보여준다.

정상 언마운트와 장치 제거는 핫플러그의 공통 분리 작업으로 진행한다. 개발 디스크를 사용하는 작업만 정리하며 VM의 다른 서비스 및 작업을 중단하지 않는다. 분리 후 개발 볼륨의 설정, 확장 기능 및 데이터는 보존한다.

사용자가 명시적으로 설정한 유휴 정책이 있는 경우 접속 활동과 마지막 사용 시각을 제공한다. 자동 중지 또는 분리 전에 활성 세션과 디스크 사용 여부를 검사하며 기본값은 수동 분리다. 브라우저의 WebSocket 단절만으로 장치의 실제 사용 상태를 판단하지 않는다.

## 5. DEV-04 — 브라우저 접속과 접근 제어

REmu의 기존 인그레스는 HTTP/HTTPS 및 WebSocket을 지원한다. 관리용 code-server 접속에는 세션별로 접근 권한을 검사하고 연결을 회수할 수 있는 전용 게이트웨이를 추가한다. HTTP와 WebSocket을 함께 중계하며 실제 소유 VM·실행 세대·세션 식별자에 경로를 결합한다.

두 내부 연결 방식의 타당성을 비교한다.

| 방식 | 적용 |
| --- | --- |
| 관리 전용 LAN 내부 접속 | code-server 실행 VM의 관리 대상 포트가 프록시에서 접근 가능한 경우 |
| Guest Agent 기반 터널 | 게스트에서 loopback에만 바인딩하고 Agent를 통해 전용 역방향 연결이 가능한 경우 |

첫 단계에서 REmu의 게스트 내부 접근 경로와 LAN 격리 요건을 검증한다. 다른 게스트 또는 사용자에게 내부 개발 서비스가 노출되지 않도록 배포 시 접근 범위를 제한하고 code-server 인증을 활성화한다. REmu 전용 인증 프록시도 HTTPS와 사용자별·세션별 접근 제어를 제공한다. [code-server 안전한 접속 구성](https://coder.com/docs/code-server/guide).

공용 브라우저 접속 경로는 실제 VM 게스트 포트의 임의 선택을 허용하지 않고 준비된 개발 세션의 등록된 백엔드만 사용한다. 기존 인그레스 규칙의 접근 권한이 가진 사용 범위와 개발 세션의 접근 권한을 명시적으로 구분한다.

- 초기 접속에는 사용자별 만료가 설정된 세션 승인 절차를 적용한다. 실제 URL에는 영구 API 토큰이나 code-server 로그인 비밀을 넣지 않는다.
- 브라우저 HTTP 요청과 WebSocket 개설 시 로그인, 세션 소유 및 VM 접근 권한을 검사한다.
- 멤버십 제거, 사용자 비활성화, VM 접근 권한 회수, 세션 분리를 감지하여 관련 접속을 종료하고 새 연결을 거절한다. 기존 콘솔의 접근 권한 재검증 구조를 재사용할 수 있다.
- 브라우저 origin·쿠키 범위와 TLS, 경로 및 code-server의 HTTP/WebSocket 호환성을 검증한다. 첫 구현에서는 세션별 호스트 이름을 우선 검토하고 path prefix 구성은 실제 프런트엔드와 터미널 WebSocket 동작을 확인한 후 지원한다.
- 첨부 디스크와 인증 데이터, HTTP 헤더 및 로그에 포함된 비밀을 그대로 감사 로그에 기록하지 않는다.

웹 개발 앱의 포트 공개는 별도의 승인 대상이다. code-server 자체의 포트 전달 기능이 관리 프록시 정책을 충족하는지 검증하기 전에는 해당 노출을 허용하지 않는다.

## 6. DEV-05 — REST·CLI 및 관리 UI

제안 API:

| 메서드 및 경로 | 작업 |
| --- | --- |
| `GET /v1/development/templates` | 사용 가능한 버전별 이미지 및 호환 정보 |
| `POST /v1/development/disks` | 템플릿에서 개발 디스크 생성 |
| `GET /v1/development/disks` | 사용 가능한 개발 디스크와 연결 상태 |
| `GET /v1/vms/{vm}/development` | 지원 여부, 현재 개발 세션 및 오류 |
| `POST /v1/vms/{vm}/development/sessions` | 개발 디스크 연결 및 code-server 실행 |
| `GET /v1/vms/{vm}/development/sessions/{id}` | 장치/마운트/프로세스/접속 상태 |
| `POST /v1/vms/{vm}/development/sessions/{id}/access` | 승인된 브라우저 접속 경로 생성 |
| `POST /v1/vms/{vm}/development/sessions/{id}/stop` | 개발 서버 종료, 디스크 유지 |
| `POST /v1/vms/{vm}/development/sessions/{id}/start` | 개발 서버 재개 |
| `DELETE /v1/vms/{vm}/development/sessions/{id}` | 안전한 분리 작업 생성 |

개발 디스크 생성은 기존 그룹 생성 권한, VM 작업은 VM manage 및 볼륨 사용 권한을 요구한다. 코드 편집기 접근은 파일·터미널 실행이 가능한 개발 사용자 권한이라는 점을 반영하여 단순 VM 정보 조회 권한과 구분한다. 세션 생성·종료·실패 및 사용 권한 변경을 기존 감사 경로에 연결한다.

세션 생성 예시:

```json
{
  "development_disk_id": "dev-01...",
  "guest_user": "developer",
  "workspace": "workspace"
}
```

응답 예시:

```json
{
  "session_id": "dev-session-01...",
  "operation_id": "op-01...",
  "state": "attaching",
  "access_ready": false
}
```

제안 CLI:

```sh
remu dev template list
remu dev disk create workspace --template code-server --storage rbd
remu dev attach my-vm --disk workspace --user developer
remu dev status my-vm
remu dev open my-vm
remu dev detach my-vm
```

관리 UI에는 **스토리지 → 개발 디스크**와 **VM 상세 → 개발 환경**을 추가한다.

| 화면 | 주요 요소 |
| --- | --- |
| 개발 디스크 목록 | 이름, 소유 그룹, 템플릿 버전, RAW/RBD, 논리 용량, 연결된 VM, 상태 |
| VM 상세 개발 환경 | 연결 전 대상 디스크·사용자·작업 폴더 선택, 호환성과 권한 확인 |
| 접속 준비 완료 | 새 창에서 code-server 열기, 주소 만료 상태 |
| 실행 중 | VM 상태, 개발 서버 상태, 연결된 볼륨, 메모리 및 CPU 정보 |
| 분리 작업 | 미완료 작업 및 프로세스·마운트 차단 사유, 재시도 |

UI-04의 통합 작업 화면에 디스크 생성, 장치 연결, 서비스 준비 및 분리의 각 단계 진행 상태를 제공한다. 사용 가능한 슬롯이 없거나 대상 VM이 지원하지 않으면 필요한 조건을 표시한다.

## 7. DEV-06 — 개발 환경 이동 및 버전 관리

### 7.1 다른 VM으로 이동

```mermaid
sequenceDiagram
    participant A as VM A
    participant R as 공유 RBD 개발 디스크
    participant B as VM B
    A->>R: 설정·소스 변경
    A->>R: 정상 종료·flush·분리
    Note over A,R: 기존 예약과 쓰기 연결 해제 확인
    B->>R: 같은 개발 디스크 연결
    B->>B: 호환성 확인 및 마운트
    B->>B: code-server 시작·프로젝트 열기
```

이 과정은 VM 자체를 마이그레이션하지 않고 개발 볼륨만 다른 VM에서 사용한다. RBD 저장소에 접근 가능한 서로 다른 노드에서 동일 workspace와 설정을 재사용할 수 있다. RAW는 같은 노드에서 연결하며 다른 노드로 이동할 때는 백업·검증된 이미지 전송 작업이 필요하다.

게스트 운영체제와 사용자의 UID/GID가 다른 경우 소스 파일 및 실행 환경의 접근 제약을 검증한다. 프로젝트에 필요한 Python 패키지, 설치된 GPU 드라이버, 시스템 라이브러리 등의 호환성을 확인한다.

실행 중이던 프로세스의 메모리 상태와 터미널 세션 재사용은 본 이동 기능의 출시 범위에서 제외한다. 사용자 작업 내용과 code-server 설정, 확장 프로그램 목록 등을 디스크에 보존한다.

### 7.2 버전 갱신

버전별 code-server 템플릿을 발행하고 사용 중인 디스크의 기반을 변경하지 않는다.

- 합쳐진 사용자별 개발 디스크 방식은 새 버전 준비 후 필요한 사용자 데이터와 설정을 확인된 복사 작업으로 이관하거나 기존 사용자 볼륨 안에서 관리자가 승인한 도구 업데이트를 수행한다.
- 도구/사용자 저장소 분리 방식은 코드 서버를 정상 종료하고 기존 도구 볼륨을 분리한 뒤 새 도구 버전을 연결한다. 동일 workspace의 데이터 형식 호환성 검사 후 개발 서비스를 다시 시작한다.
- 이전 버전 복귀가 필요한 경우 workspace의 설정 형식 변경 여부와 백업을 검증한 후 수행한다.
- 템플릿 부모 참조와 사용자 데이터 쿼터, 새 버전의 임시 저장소 예약을 유지한다.

code-server 외의 도구 디스크를 추가하려면 신뢰 가능한 템플릿, 호환 메타데이터, 제한된 Agent 작업, 일반 사용자 실행 조건을 재사용한다. GPU 프로세스가 개발 디스크에 접근하고 있으면 정상 종료 및 사용자 동의에 따른 분리 절차를 적용한다.

## 8. DEV-07 — 운영 및 검증 계획

| 단계 | 완료 기준 |
| --- | --- |
| DEV-01 | 설치된 템플릿 이미지 생성, 검증된 버전/ABI/해시 공개, 독립 RAW 오버레이·RBD 클론 생성 |
| DEV-02 | 실행 중 VM에 개발 디스크 연결 후 정확한 장치 인식·마운트 |
| DEV-03 | 비특권 게스트 사용자로 code-server 시작·종료, 파일 저장 및 재연결, 분리 중 기존 VM 서비스 정상 |
| DEV-04 | HTTPS/WS 브라우저 편집·터미널·확장 기능 검증, REmu 권한 회수 후 기존 세션 종료, 다른 사용자 접속 거절 |
| DEV-05 | Go API 및 CLI와 Vue 화면 연동, 진행 상태·실패·재시도·안전한 분리 제공 |
| DEV-06 | 두 VM 사이의 RBD workspace 이동, RAW 동일 노드 이동, 설정·프로젝트 내용 검증, 버전 전환 및 이전 상태 복구 |
| DEV-07 | 설치·연결·시작·분리 시간, 게스트 CPU/RAM 및 I/O, 20개 세션 부하 및 장애 시험 |

초기 지원 Linux 배포판은 Ubuntu/Rocky 등 glibc 기반의 호환 버전으로 시작한다. Alpine은 호환 아티팩트 시험 후 추가하며 OCI VM의 사용자/마운트 환경도 별도 검증한다. GPU VM에서는 code-server 터미널 및 디버깅 환경에서 기존 GPU 연산이 실행되는지 확인한다.

통합 테스트에 포함할 경우:

- 코드 파일 편집과 저장, 빌드·디버깅, 확장 설치, 브라우저 종료 및 재접속.
- 분리 후 동일 VM의 다른 서비스 응답 유지, 재연결 시 데이터 및 설정 복구.
- RBD workspace를 다른 KVM 노드의 VM에서 재연결하고 파일 해시 및 사용자 설정 검증.
- 읽기 전용 공유 도구 템플릿과 개별 쓰기 workspace의 상호 격리.
- 사용 중인 볼륨 분리 거절, Guest Agent 장애, 진행 중 컨트롤러/노드 장애, 권한 변경, 접속 경로 회수.
- 종료 후 code-server 프로세스·게스트 마운트·VirtIO 슬롯·볼륨 잠금·프록시 연결 및 임시 자원 회수 확인.

초기 출시에서는 HP-01~06을 기반으로 사용자별 개발 디스크 1개와 VM별 개발 세션 1개를 지원한다. 브라우저 접속은 HTTPS 및 접근 제어 시험 완료 후 사용자에게 제공한다. 특수한 파일시스템, 범용 도구 마켓플레이스, 자동 유휴 분리 및 다중 사용자 협업은 실제 이용 패턴과 호환성 시험에 맞춰 확장한다.

### 8.1 비교 및 성능 계측

| 지표 | 비교 방식 |
| --- | --- |
| 개발 디스크 발행/복제 시간 | ISO 준비, RAW 오버레이, RBD 클론 |
| 연결 및 인식 시간 | ISO 연결, RAW/RBD 핫플러그 |
| 작업 시작 시간 | 장치 확인부터 브라우저 준비 확인까지 |
| 작업 저장량 | 공유 도구, 사용자 디렉터리, 변경 블록, 전체 할당량 |
| VM 영향 | 기존 VM의 CPU/RAM 및 애플리케이션 요청 지연, 저장소 I/O |
| 분리 시간 | 개발 프로세스 정상 종료, 언마운트, flush, 연결 회수 |

같은 게스트 버전·code-server·프로젝트·스토리지 환경에서 비교하고 실제 측정 전에는 성능 수치와 목표를 확정하지 않는다. ISO 방식은 기존 광학 미디어 연결 기능을 활용한 실행 파일 공유 대안으로 유지하며 데이터 디스크 연결/해제 및 이동형 workspace의 장점을 별도로 계측한다.

## 9. 초기 구현 및 사용 방법 (2026-12-22)

Guest Agent는 연결된 RAW/RBD의 고유 serial을 검증하고 전체 장치 ext4 파일시스템을 `/run/remu-development`에 `nodev,nosuid`로 마운트한다. 디스크의 `tools/code-server/bin/code-server`를 지정한 게스트의 기존 일반 사용자 계정으로 실행하며 `workspace/`, `profile/`에 파일 및 설정을 보존한다. 임의 명령 대신 정해진 시작·상태·종료 요청을 vsock으로 전달한다. VM당 한 세션을 지원하고 접속 암호는 세션 시작 시 난수로 생성한다.

Linux에서 공식 standalone code-server 압축 파일과 릴리스의 SHA-256을 확보한 뒤 Python 3.12 이상, `mkfs.ext4`, `debugfs`로 개발 디스크를 준비한다.

```sh
python3 tools/prepare-code-server-disk.py \
  --archive code-server-linux-amd64.tar.gz \
  --sha256 "$RELEASE_SHA256" \
  --output development.raw --size-gib 2
```

호환되는 아키텍처 및 glibc 게스트를 선택한다. 생성한 RAW 파일을 해당 노드의 관리 볼륨 디렉터리에 등록하거나, 별도 관리형 RBD에 이미지를 가져온다. VM에 Guest Agent를 설치·실행하고 Guest Agent 장치를 활성화한 뒤 VM 상세의 **디스크·개발 환경** 탭에서 볼륨을 연결한다. 게스트의 기존 비특권 사용자 이름과 1024 이상의 포트를 지정해 개발 서버를 시작한다. 접속 준비 상태를 확인하고 해당 VM/포트 대상으로 구성된 루트 경로 HTTPS 인그레스를 사용한다. 작업 종료는 개발 서버 종료·마운트 해제 버튼을 먼저 사용하고 디스크를 분리한다. 마운트가 남아 있으면 분리가 거절된다.

| 컨트롤러 API | 동작 |
| --- | --- |
| GET `/v1/vms/{vm}/development` | 세션 상태 및 HTTP 준비 상태 |
| POST `/v1/vms/{vm}/development` | `attachment_id`, `user`, `port`로 세션 시작·재조회 |
| DELETE `/v1/vms/{vm}/development` | 프로세스 종료 및 마운트 해제 |

실제 KVM에서 [공식 code-server v4.151.0](https://github.com/coder/code-server/releases/tag/v4.151.0) RAW 개발 디스크의 연결, 일반 사용자 실행, `/healthz` 응답, 중복 시작, 사용 중 분리 거절 및 정상 종료·분리를 확인했다. VM을 계속 실행한 상태에서 다시 연결하고 code-server를 시작했으며 workspace에 저장한 파일의 내용이 유지됐다. 동일 RBD의 두 노드 연결 경쟁 및 재연결 시 데이터 유지도 확인했다. 관리 UI 프로덕션 빌드 및 Go API 전달/권한 테스트를 완료했다.

초기 구현은 사전 준비된 쓰기 가능 개발 디스크와 기존 HTTPS 인그레스 규칙을 사용한다. 자동 템플릿 카탈로그/클론 발행, 개발 전용 접속 프록시와 권한 회수, 실제 브라우저 WebSocket 편집·터미널, RBD 개발 workspace 이동 및 버전 갱신 시험은 후속 단계에서 검증한다.
