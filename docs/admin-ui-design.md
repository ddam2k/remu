# remu 관리 UI 기능 목록과 설계

상태: 관리 UI·스토리지·스냅샷·ISO 관리 API 구현 완료 · 기준: 현재 저장소의 `README.md`, `src/bin/remu.rs`, `src/bin/remud.rs`, `src/api.rs`, `src/server.rs`, `src/cluster/routes.rs`, `docs/cluster-api.md`

## 목표와 범위

별도 `admin-ui/` 디렉터리에 Vue 3 프런트엔드와 Go 백엔드를 둔다. 관리자는 브라우저에서 로그인하여 remu의 현재 기능을 조회하고 조작한다. Go 서버가 브라우저 세션, 사용자 권한, 감사 기록, remud API 호출을 맡는다. 기존 Rust VMM과 CLI는 그대로 유지한다.

Go 서버는 `combined` 또는 `controller` 역할의 **클러스터 관리 API**에 연결한다. 1노드 `combined`도 같은 API와 화면을 사용하며 별도 운영 모드로 분기하지 않는다. 노드 API는 컨트롤러가 내부적으로 사용하고 브라우저에는 직접 노출하지 않는다. 클러스터 상태와 자원 데이터는 1노드부터 여러 노드까지 동일한 모델로 다룬다.

이 문서의 “전체 기능”은 **클러스터 관리 API에서 제공하는 remu 기능**을 뜻한다. 아직 remu에 없는 UDP 서비스 그룹, 외부 브리지망의 클러스터 관리, RAM 상태를 포함한 노드 간 스냅샷 복원은 UI 기능으로 표시하지 않는다. Ceph 설치, 호스트 방화벽, KVM 권한, 부팅 프로필 생성 스크립트는 호스트 운영 절차이며 remu API 관리 대상은 아니다.

## 현재 기능과 UI 대응

표의 API 경로는 현재 소스에 구현된 경로다. 기존 기능과 운영 제약을 함께 표시한다.

| 영역 | 화면과 사용자 작업 | 기존 API 또는 구현 | 남은 접점과 제약 |
| --- | --- | --- | --- |
| 대시보드 | 클러스터명, 노드·VM 수, 가용 CPU/RAM/디스크, 장애 요약 | `GET /v1/cluster/status`, `/v1/nodes`, `/v1/vms` | 1노드에서도 같은 집계 사용. 시계열 통계는 현재 없음 |
| 노드 | 목록에서 CPU·메모리·호스트 디스크의 사용·예약량/배치 가용량과 VM·비정상 VM 수 확인, 상세·도달성, 등록·해제, 수신 IP 수정 | `GET/POST /v1/nodes`, `GET/PUT/DELETE /v1/nodes/{node}`, `GET /v1/vms` | VM 수에는 중지된 기록 포함. 비정상은 실패 또는 활성 상태에서 노드 연결 끊김. 등록 토큰은 입력 시만 취급. 노드가 활성 VM을 가지면 제거 불가 |
| VM | 목록·검색·상태, 상세·리소스·LAN·트래픽, 중지 후 CPU·메모리 변경과 시작·일시 정지·재개·중지 | `GET/POST /v1/vms`, `GET /v1/vms/{vm}`, `PUT /v1/vms/{vm}/compute`, `POST /v1/vms/{vm}/{start,pause,resume,stop}` | 일시 정지의 재개와 중지 후 시작을 구분. CPU·메모리 변경은 다음 시작에 적용하며 기존 노드의 가용 자원을 확인 |
| VM 생성 | RAW/RBD 부트·데이터 디스크, CephFS 공유 폴더, ISO/seed, BIOS/UEFI, 직접 커널 부팅, CPU/RAM, NIC, 빠른 부팅, 페이지 회수, 메모리 통계, 네트워크 선택 | `POST /v1/vms`; `Request`·`Boot` | 대상/원본 노드, 멱등 키, 스냅샷 디스크 템플릿 지원. NAT와 외부 수신 포트는 클러스터 네트워크에서 관리 |
| 콘솔 | 부팅 화면·전체 화면 보기·키보드·마우스, 시리얼 출력 읽기·입력, 로그 저장 | `GET /api/remu/vms/{vm}/screen/ws`, `GET /v1/vms/{vm}/screen/ws`, `GET/POST /v1/vms/{vm}/console` | 브라우저↔Go 관리 서버↔컨트롤러↔remud를 지속 WebSocket으로 연결한다. remud가 약 33ms 간격으로 KVM 비디오 메모리 더티 페이지와 화면 모드 변경을 확인해 변화가 없으면 캡처를 생략하고, 변화가 있으면 이전 프레임과 픽셀 행을 비교하고 바뀐 행의 64픽셀 구간을 확인해 변경된 64×64 타일을 이진 `RSD1` 메시지로 전송하고, 키·마우스 입력은 같은 연결의 JSON 텍스트 메시지로 즉시 전달한다. 연결 해제 시 노드가 눌린 키·버튼을 해제한다. 시리얼 출력은 offset 기반 폴링이며 최근 256 KiB만 유지 |

Bochs VBE 그래픽 장치는 게스트가 비디오 메모리에 직접 쓰며 변경 사각형을 장치 이벤트로 알려주지 않는다. 화면 WebSocket 연결이 있을 때만 KVM 비디오 메모리 슬롯 10의 더티 페이지 기록을 켠다. 보이는 VRAM 페이지의 쓰기나 화면 모드 변경이 없으면 프레임 캡처와 타일 비교를 건너뛴다. 더티 페이지가 있으면 캡처한 프레임의 각 픽셀 행을 이전 프레임과 바이트 슬라이스로 비교하고, 바뀐 행에서만 타일별 바이트 슬라이스를 비교한다. 연결이 없으면 더티 기록을 끄며, KVM 조회가 실패하면 기존 전체 캡처 방식으로 전환한다. 기존 HTTP delta API는 클라이언트가 보관하는 타일 해시를 사용한다.

VM 생성 화면에서 VRAM 16·32·64 MiB와 최대 해상도를 선택한다. 기본값은 16 MiB·1920×1080이다. 선택 가능한 해상도는 VRAM 단계에 맞춰 제한하고, VM 상세 화면에 저장된 값을 표시한다. 중지·실패한 그래픽 VM은 상세 화면에서 이 값을 바꾸고 다음 시작에 적용한다. 최대 해상도는 가상 모니터 EDID의 권장 해상도로도 전달되지만 실제 출력 크기는 게스트가 결정한다. 실행 중 하드웨어 설정 변경은 지원하지 않는다.
| 스냅샷 | 전체·증분 생성, 클러스터 전체·VM별 목록, 상세·상태 조회, 안전한 삭제, 디스크 템플릿 또는 CUDA 실행 상태로 새 VM 생성 | `POST /v1/vms/{vm}/snapshots`, `GET/DELETE /v1/snapshots[/{id}]`, `POST /v1/vms`의 `snapshot_template_id`, `snapshot_memory_clone` | CUDA 실행 상태 복제는 지원되는 전체 스냅샷에서 동일 노드·네트워크 없음 조건으로 선택한다. 일반 템플릿은 디스크 콜드 부팅을 수행한다. |
| 클러스터 네트워크 | LAN 목록·상세·생성, CIDR/MTU/NAT 게이트웨이, 노드별 적용 상태 | `GET/POST /v1/networks`, `GET /v1/networks/{network}` | 수정·삭제 API 없음. `default` LAN은 자동 생성 |
| 포트 포워딩 | TCP/UDP 규칙 목록·상세·생성·대상 수정·삭제, 노드별 적용 상태 | `GET/POST /v1/network-forwards`, `GET/PUT/DELETE /v1/network-forwards/{name}` | UDP는 고정 LAN IP 대상만 지원. 프로토콜·포트·대상 LAN 변경은 삭제 후 재생성 필요 |
| 가상 라우터 | 인터페이스, 경로 광고, 방화벽 규칙, 소유 노드, 적용 상태 관리 | `GET/POST /v1/routers`, `GET/PUT/DELETE /v1/routers/{name}`, `GET /v1/routers/{name}/nodes` | NAT가 꺼진 클러스터 LAN에 연결 |
| 서비스 그룹 | TCP 그룹 생성·조회·삭제, 준비 상태·멤버·확장 정책·오류 | `GET/POST /v1/service-groups`, `GET/DELETE /v1/service-groups/{name}` | 수정 API 없음. 스냅샷 또는 `Boot` 원본을 사용. 1노드에도 동일하게 적용 |
| 스토리지 | 노드별 RAW 이미지와 RBD 이미지 목록·생성·확장·삭제, CephFS 공유 폴더 목록·생성·삭제, VM 생성 시 할당 | `GET/POST /v1/storage/raw/{node}`, `GET/PUT/DELETE /v1/storage/raw/{node}/{name}`, 대응하는 `/v1/storage/rbd`, `/v1/storage/cephfs`, `POST /v1/vms` | RAW는 remud 관리 디렉터리의 희소 이미지. RBD는 `remu-vm` 풀. CephFS는 기존 `remu-share`의 `/vm-shared` 하위 폴더. 축소·핫플러그는 지원하지 않음 |
| ISO 미디어 | 클러스터 공유 업로드·목록·삭제, VM 생성 시 선택, 실행·일시 정지 중 연결·분리, 중지·실패 상태에서 다음 시작용 미디어 변경 | `GET /v1/storage/iso`, `GET/DELETE /v1/storage/iso/{name}`, `PUT .../chunks/{offset}`, `POST .../complete`, `PUT/DELETE /v1/vms/{vm}/cdrom` | ISO는 CephFS의 ISO 전용 볼륨. 업로드는 ISO 9660 및 2048바이트 정렬 검사. VM에 할당된 ISO는 중지 상태에서도 삭제 불가 |
| 아티팩트 전송 | 원본 노드의 부팅 파일을 다른 노드로 복사 | `POST /v1/vms`의 `source_node`; 내부 노드 `/v1/node/artifacts/*` | 내부 전송 API를 UI에 공개하지 않음 |
| 서버·인증 | 사용자, 세션, 권한, 감사 기록 | remud는 단일 bearer 토큰만 제공 | Go 관리 서버가 새로 구현. remud 토큰은 서버에만 저장 |

`remu ovmf-license`는 라이선스 텍스트 출력 명령이므로 도움말의 고지 링크로 제공한다. VM 생성 화면은 CLI의 기본값(UEFI, 빠른 부팅, VirtIO 블록/네트워크)과 REST의 생략 기본값(BIOS, IDE, RTL8139)이 다르므로 **모든 부팅 기본값을 요청 본문에 명시**한다. 직접 부팅과 스냅샷 복원 선택 시 허용 필드도 별도로 검증한다.

## 화면 구조와 주요 흐름

운영 동선 개선 이후 화면 구조와 사용자 작업 흐름은 [관리자 UI 사용성 및 작업 동선](admin-ui-usability.md)을 따른다.

| 경로 | 화면 | 핵심 동작 |
| --- | --- | --- |
| `/login` | 로그인 | 아이디·비밀번호, 오류 표시 |
| `/` | 대시보드 | 상태 카드, 실패·적용 지연 목록, 상세로 이동 |
| `/operations` | 작업 센터 | 작업 상태, 오류, 정산 재시도 및 최근 감사 기록 |
| `/vms`, `/vms/new`, `/vms/:id` | VM | 필터, 생성 마법사, 상태·자원·네트워크·스냅샷·콘솔 탭 |
| `/snapshots` | 스냅샷 | 클러스터 전체 목록·상세·검색·삭제, VM 필터와 템플릿 VM 생성 |
| `/nodes`, `/nodes/:name` | 노드 | 등록·해제, 수신 IP 수정, 자원과 VM 표시 |
| `/networks`, `/networks/:name` | LAN | 생성, NAT·노드별 적용 상태 |
| `/forwards`, `/forwards/:name` | 포워딩 | 생성·대상 수정·삭제, 적용 상태 |
| `/routers`, `/routers/:name` | 라우터 | 인터페이스·방화벽 규칙 편집, 적용 상태 |
| `/service-groups`, `/service-groups/:name` | 서비스 그룹 | 생성·삭제, 멤버 및 자동 확장 상태 |
| `/storage` | 스토리지 | 노드별 RAW, 공유 ISO, RBD, CephFS 공유 폴더 관리와 VM 할당 흐름 |
| `/settings/users`, `/settings/audit` | 사용자·감사 | 관리자 전용 사용자 관리, 작업 이력 |

VM 생성은 ① 원본(기존 디스크/새 RAW/RBD/스냅샷 템플릿) ② CPU·RAM·부팅 장치 ③ LAN 선택 ④ 검토·생성 순서로 만든다. 배치 노드를 자동/고정으로 고르고 원본 노드를 지정할 수 있게 한다. 외부 포트는 VM 생성 후 클러스터 포워딩 화면에서 설정한다. 생성 시 고유 멱등 키를 붙여 네트워크 재시도에서 중복 기동을 막는다. 수 분 걸리는 복사는 진행률 API가 없으므로 요청 중 상태와 최종 결과만 보여준다.

VM·노드·네트워크·포워딩의 상태는 일정 간격으로 다시 읽는다. `202 Accepted`를 완료로 표시하지 않고 `ready`, `state`, `deleting`, `error`, `applied_generation`을 기준으로 완료·실패·진행 중을 구분한다. 콘솔은 offset을 Go가 중계하고, 연결이 끊긴 뒤 마지막 offset부터 재개한다. 브라우저에서 보낸 콘솔 입력은 명령 실행 권한과 동일하게 취급한다.

## 구성과 데이터 흐름

```text
브라우저 (Vue 3 + JavaScript)
    │ 같은 출처 HTTPS, 세션 쿠키
    ▼
Go 관리 서버 (admin-ui/server)
    ├─ 사용자·세션·감사 DB
    ├─ 권한 검사와 입력 검증
    ├─ 정적 Vue 산출물 제공
    └─ remud API 클라이언트 ── Bearer 토큰 ──► remud 클러스터 컨트롤러
                                                  │
                                                  └─ PostgreSQL·1개 이상 노드
```

현재 소스 구조:

```text
admin-ui/
  README.md
  web/                  # Vue 3, JavaScript, Vite, Vue Router
    src/pages/
    src/api.js
  server/               # Go HTTP 서버, remud 클라이언트, 인증, SQLite
```

Go 서버는 정적 산출물과 `/api/*`를 같은 출처로 제공한다. 브라우저는 remud 주소와 토큰을 받지 않는다. 시작 시 Go 서버는 컨트롤러 API URL, 클러스터 토큰 파일, UI DB 경로, 수신 주소를 설정으로 받는다. `GET /v1/cluster/status`로 관리 API 연결을 확인한다. 1노드 `combined`와 여러 노드 구성에 같은 UI를 제공한다. remud 관리 API는 루프백 수신이 강제되므로 Go 서버를 같은 호스트에 두거나, 원격이면 관리망의 인증된 HTTPS 프록시를 사용한다. 임의 URL을 사용자 입력으로 받아 프록시하지 않는다. 운영 호스트에서는 Go 서버가 자체 서명 인증서로 HTTPS를 제공한다.

UI 전용 저장소는 1노드 설치에도 동작하도록 SQLite를 기본으로 한다. 사용자·세션·감사 이벤트만 저장하고 VM·노드·LAN의 진실 상태는 remud API에서 읽는다. 기존 remu PostgreSQL 테이블을 직접 수정하지 않는다. 1차 구현의 Go API는 허용 경로·HTTP 메서드·역할·요청 크기·JSON 형식을 검사한 뒤 remud로 전달한다. 세부 필드 검증은 remud가 수행한다. 오류 상태는 원래 HTTP 코드와 remud의 `error`를 전달하되, 토큰·비밀번호·내부 접속 문자열은 기록과 응답에서 제거한다. VM 생성 요청의 화면별 DTO와 서버 측 필드 검증은 후속 보강 항목이다.

### Go API 초안

| UI API | 용도 |
| --- | --- |
| `POST /api/auth/login`, `POST /api/auth/logout`, `GET /api/auth/me` | 로그인·로그아웃·현재 사용자 |
| `GET/POST /api/users`, `PATCH /api/users/{id}`, `POST /api/users/{id}/password`, `POST /api/users/{id}/revoke-sessions` | 사용자 관리; 관리자 전용 |
| `GET /api/capabilities` | 연결된 클러스터 모드와 사용자 역할 |
| `GET /api/remu/cluster/status` | 대시보드 집계; 화면은 노드·VM 목록도 병합 조회 |
| `GET/POST /api/remu/vms`, `GET /api/remu/vms/{id}`, `POST /api/remu/vms/{id}/{start,pause,resume,stop}`, `PUT /api/remu/vms/{id}/{compute,display}` | VM 조회·생성·조작, 중지 후 CPU·메모리·그래픽 설정 변경 |
| `GET/POST /api/remu/vms/{id}/console`, `POST /api/remu/vms/{id}/snapshots`, `GET /api/remu/vms/{id}/snapshots/{snapshot}` | 콘솔·스냅샷 중계 |
| `GET /api/remu/snapshots`, `GET/DELETE /api/remu/snapshots/{id}` | 저장된 스냅샷 목록·상세·삭제 |
| `/api/remu/nodes`, `/api/remu/networks`, `/api/remu/network-forwards`, `/api/remu/routers`, `/api/remu/service-groups` | 각 리소스에 허용된 메서드와 경로만 중계 |
| `/api/remu/storage/raw/{node}[/{name}]`, `/api/remu/storage/rbd[/{name}]`, `/api/remu/storage/cephfs[/{name}]` | 관리형 스토리지 조회·생성·확장·삭제. 쓰기는 operator 이상 |
| `/api/remu/storage/iso[/{name}]`, `/api/remu/storage/iso/{name}/chunks/{offset}`, `/api/remu/storage/iso/{name}/complete` | 공유 ISO 조회·업로드·완료·삭제 |
| `PUT/DELETE /api/remu/vms/{id}/cdrom` | 실행 중 ISO 연결·분리, 중지 중 다음 시작용 ISO 지정 |
| `GET /api/audit` | 관리자 전용 감사 조회 |

위 Go 경로 중 `/api/remu/*`는 **허용 목록에 등록된 경로만** 중계한다. 쓰기 요청은 Go에서 역할을 확인한 뒤 정확히 대응하는 remud API만 호출한다. 노드 내부 `/v1/node/*` 적용·아티팩트 API는 UI API에 노출하지 않는다.

## 사용자·로그인·권한 설계

- 공개 회원 가입을 두지 않는다. 첫 관리자는 Go 서버의 로컬 `create-admin` 명령으로 생성한다. 이후 관리자가 UI에서 사용자를 만들고 초기 비밀번호를 전달한다.
- 계정은 고유 로그인 ID, 표시 이름, 역할, 활성 상태, 생성·마지막 로그인 시각을 가진다. 비밀번호는 Argon2id 해시로 저장한다. 비밀번호 재설정과 계정 비활성화 때 기존 세션을 폐기한다. 마지막 활성 관리자는 강등·비활성화·삭제할 수 없다.
- 로그인은 서버 측 무작위 세션을 사용한다. 브라우저에는 `HttpOnly`, `Secure`, `SameSite=Lax` 쿠키를 준다. DB에는 세션 토큰 원문 대신 해시와 만료·폐기 시각을 저장한다. 쿠키는 HTTPS에서만 사용한다. 쓰기 요청에는 CSRF 토큰과 `Origin` 검사를 적용한다. 로그인 시도 제한과 실패 기록을 둔다.
- 역할은 `admin`(모든 관리 작업·사용자 관리), `operator`(remu 자원 조회·생성·변경·중지·콘솔 입력), `viewer`(조회·콘솔 읽기)로 시작한다. `viewer`는 스냅샷 생성·콘솔 입력·디스크 생성 불가. `operator`는 사용자·세션·감사 설정 변경 불가. 노드 등록 토큰·remud 토큰은 어느 역할에도 다시 표시하지 않는다.
- 모든 변경 작업에 사용자 ID, 시간, 자원 종류·ID, 동작, 결과, 요청 ID를 감사 기록으로 남긴다. 비밀번호, bearer 토큰, 콘솔 입력 내용, 부팅 비밀값은 남기지 않는다. 서버는 DB와 토큰 파일을 해당 계정만 읽을 수 있게 보호한다.

## 구현 격차와 순서

1. **기반:** `admin-ui/` 골격, Go 세션·사용자 DB·권한·감사, Vue 레이아웃·로그인, 컨트롤러 API 클라이언트. 1노드 `combined`와 여러 노드 클러스터에서 같은 동작을 확인.
2. **기존 API 화면:** 대시보드, VM 목록·생성·상태 조작·콘솔·스냅샷 작업 상태, 노드·LAN·포워딩·라우터·서비스 그룹.
3. **스토리지와 스냅샷 API:** remud에 관리형 RAW·RBD·CephFS·ISO API와 스냅샷 목록·상세·삭제 API를 구현한다. RAW는 스냅샷 루트, ISO는 모든 노드에서 같은 경로로 마운트한 CephFS, RBD는 `remu-vm` 풀, CephFS 공유 폴더는 `/vm-shared` 하위로 제한한다. 사용 중 디스크·ISO 삭제와 축소, 의존 관계가 있는 스냅샷 삭제를 거부한다. VM 시작 요청 조회는 후속 범위다.
4. **완결성 검증:** 1노드와 여러 노드 구성의 화면별 권한, 401/403/409/503, 노드 단절, 비동기 작업, 중복 제출, 세션 만료, 마지막 관리자 보호를 검증한다. 문서와 UI의 기능 목록을 실제 remud 버전에 맞춰 갱신한다.

### 수용 기준

- 새 관리자는 로컬 초기화 후 로그인·로그아웃하고 사용자를 생성·비활성화·비밀번호 재설정할 수 있다. 세 역할의 허용 동작이 서버에서도 제한된다.
- 1노드 `combined`와 여러 노드 구성에서 현재 클러스터 API가 지원하는 모든 관리 리소스를 화면에서 조회하고, 지원되는 생성·수정·삭제·VM 조작을 실행할 수 있다.
- VM 생성 화면이 REST 기본값과 CLI 기본값의 차이를 숨기지 않고 명시한 설정으로 요청한다. 비동기 작업은 실제 최종 상태가 확인될 때까지 진행 중으로 표시한다.
- 토큰은 브라우저 응답·개발자 도구의 네트워크 요청·감사 로그에 나타나지 않는다. remud API 오류와 연결 장애가 해당 자원의 화면에 표시된다.
- 현재 API가 없는 기능은 사용 가능한 기능인 것처럼 표시하지 않는다.

## 설계 결정이 필요한 항목

- 첫 배포에서 UI를 제공할 HTTPS 종료 지점과 호스트 이름.
- Seed 이미지 업로드를 허용할 서버 경로. 관리형 ISO는 `--iso-root`로 지정한 CephFS 마운트에 저장한다.
- 사용자 수와 감사 로그 보존 기간. 기본 구현은 소규모 운영자를 위한 단일 Go 인스턴스와 로컬 SQLite를 전제로 한다.
