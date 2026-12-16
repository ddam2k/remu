# remu 관리 UI

Vue 3 웹 화면과 Go 서버로 remu의 클러스터 관리 API를 사용한다. 1노드 `combined`와 여러 노드 클러스터에 같은 화면을 제공한다. 설계와 현재 API의 범위는 [관리 UI 설계](../docs/admin-ui-design.md)에 있다.

## 빌드

```sh
cd admin-ui/web
npm ci
npm run build
cd ../server
go build -o remu-admin .
```

## 초기 계정과 실행

Go 서버에는 컨트롤러 API 접속 주소와 컨트롤러 API 토큰 파일이 필요하다. 같은 노드와 VM을 표시할 UI들은 같은 클러스터를 서비스하는 컨트롤러에 연결한다.

UI 인스턴스 사이에 계정·세션·SSH 공개키·감사 기록을 공유하려면 각 Go 서버에 컨트롤러와 같은 `REMU_DATABASE_URL`을 설정한다. UI는 해당 PostgreSQL의 `remu_admin` 스키마에 자체 테이블을 생성한다. DB 연결 문자열은 서비스의 권한 제한 환경 파일에서 제공한다. 환경 변수를 생략하면 `--db` 경로의 로컬 SQLite를 사용한다.

이미 계정이 있는 SQLite 배포를 전환하려면 기존 UI를 중지하고, 같은 환경 변수와 아래 명령으로 PostgreSQL에 가져온다. 대상 UI 저장소가 비어 있을 때 한 번 실행하며, 여러 SQLite 배포가 있었다면 계정 원본으로 사용할 DB에서 실행한다.

```sh
./remu-admin --db /path/to/remu-admin.db import-sqlite
```

새 저장소라면 비밀번호를 표준 입력으로 전달해 첫 관리자를 만든다. 아래 명령은 `REMU_DATABASE_URL`이 설정되어 있으면 PostgreSQL을 사용한다.

```sh
cd admin-ui/server
./remu-admin --db /path/to/remu-admin.db --username admin create-admin
# 비밀번호 입력 후 Enter
./remu-admin --listen 127.0.0.1:3400 \
  --remu-url http://127.0.0.1:8080 \
  --token-file /var/lib/remu/api.token \
  --db /path/to/remu-admin.db --web-dir ../web/dist
```

외부 접속에는 HTTPS를 사용한다. Go 서버에 `--tls-cert`와 `--tls-key`를 함께 지정하면 직접 HTTPS를 제공한다. HTTPS 프록시 뒤에서 실행할 때는 `--secure-cookie=true`를 유지하고 브라우저가 HTTPS로 접속하도록 한다. 로컬 HTTP 개발에서만 `--secure-cookie=false`를 사용한다. 관리자 계정은 UI의 사용자 관리에서 추가할 수 있다.

## 화면

- 대시보드, VM 목록·생성·상세·콘솔·삭제, 전체·증분 스냅샷 생성과 목록·상세·삭제, RAW·RBD·CephFS·ISO 스토리지 관리, 노드, LAN, 포트 포워딩, 라우터, 서비스 그룹
- 관리자 계정 생성·역할 변경·비활성화·암호 재설정·세션 폐기, 감사 기록
- `admin`, `operator`, `viewer` 역할. 모든 쓰기 권한은 Go 서버에서 검사한다.

**설정 → SSH 키**에서는 계정별로 OpenSSH 공개키(`.pub`)를 관리한다. 관리자와 운영자는 자신의 공개키를 이름으로 등록하고 이름을 변경하거나 삭제할 수 있다. 등록한 키는 유형과 SHA-256 지문으로 확인할 수 있으며 공개키를 복사할 수 있다.

**키 생성**은 Ed25519 공개키를 내 계정에 등록하고 OpenSSH 개인키 파일 `id_ed25519`를 다운로드한다. 개인키는 생성 응답으로 한 번 전달되며 REmu는 공개키만 저장한다.

**VM 생성 → cloud-init → 기본 계정 로그인 설정**에서 비밀번호를 입력하거나 내 계정에 등록한 SSH 공개키를 선택할 수 있다. 두 가지를 함께 설정할 수도 있다. Rocky Linux GenericCloud의 기본 계정은 `rocky`다. 비밀번호는 기본으로 게스트 콘솔에서 사용하며, **SSH 비밀번호 로그인 허용**을 선택하면 SSH에서도 사용할 수 있다. 관리 서버는 평문 비밀번호를 SHA-512 crypt 해시로 바꿔 전달한다. 노드는 부팅할 때 NoCloud 초기화 디스크를 메모리에서 생성한다. 관리 서버 바이너리를 배포할 때는 [해시 라이브러리 라이선스 고지](cloud-init-third-party-notices.txt)를 함께 제공한다. [NoCloud 초기화 디스크](https://docs.cloud-init.io/en/24.2/reference/datasources/nocloud.html)

VM 목록과 상세 화면에는 CPU 사용률, 게스트 메모리 사용량, 호스트 상주 RAM, RAW 디스크 실제 할당량을 표시한다. 측정 조건과 RBD 제한은 [VM 자원 사용량](../docs/vm-metrics.md)을 참고한다.

**포트 포워딩 → 규칙 추가**에서 프로토콜과 외부 포트를 지정한 뒤 가상 머신, 직접 입력한 LAN IP, 또는 서비스 그룹을 대상으로 선택한다. 가상 머신에 LAN이 여러 개 연결되어 있으면 전달에 사용할 주소를 함께 선택한다. 규칙 상세에서는 기존 LAN 안에서 대상을 수정하고, 노드별 수신 주소와 적용 상태를 확인할 수 있다.

라우터·서비스 그룹 같은 복합 설정은 JSON 편집기를 제공한다. 스토리지 화면은 노드별 RAW 이미지, 클러스터 공유 ISO, `remu-vm` 풀의 RBD 이미지, `remu-share` 파일시스템의 VM 전용 공유 폴더를 관리한다. ISO는 CephFS에 최대 8 MiB 청크로 업로드하고 VM 생성 시 선택하거나 실행 중인 VM 상세에서 연결·분리한다. 관리 콘솔의 다른 화면으로 이동해도 ISO 업로드와 진행률이 유지된다. `업로드 취소`를 누르면 전송 중인 청크를 마친 뒤 임시 파일을 삭제한다. 공유 폴더는 빈 폴더만 삭제할 수 있다. VM 생성 화면에서 RAW 부트 경로와 배치 노드, RBD 부트·데이터 URI, CephFS 공유 폴더를 지정한다. 실행 중 디스크 핫플러그는 지원하지 않으며, VM 할당은 생성 시 적용한다. 상세 경로와 제한은 [스토리지 관리 API](../docs/cluster-api.md#스토리지-관리-api)를 참고한다.

ISO는 VM의 CD-ROM에 연결하며, 설치 미디어로 부팅하려면 부팅 순서를 CD-ROM으로 설정한다. 커널 인수 입력은 직접 커널 부팅에만 적용되고 ISO 내부 부트로더에는 전달되지 않는다. VM 생성의 그래픽 화면 옵션은 기본으로 켜져 있다. VM 상세의 **화면·입력** 탭은 부팅 화면부터 화면을 갱신하고, 화면을 클릭하면 키보드와 마우스 입력을 전달한다. 브라우저↔Go 서버↔컨트롤러↔remud는 지속 WebSocket으로 연결된다. remud가 변경된 64×64 픽셀 타일을 사각형으로 묶어 PNG 패치로 보내고 첫 프레임이거나 해상도가 바뀌었거나 모든 타일이 바뀌었으면 전체 프레임을 보낸다. 키보드와 마우스 입력도 같은 연결을 통해 즉시 전달한다. WebSocket이 끊기면 재연결하며 노드가 누른 상태의 키와 버튼을 해제한다. VM 화면의 **전체 화면** 버튼으로 브라우저 전체 화면에 들어가고 화면 오른쪽 위의 종료 버튼이나 `Esc`로 돌아올 수 있다. 화면을 클릭해 포인터가 잠겼다면 `Esc`로 잠금을 먼저 풀고 다시 `Esc`를 눌러 전체 화면을 종료한다. 시리얼 콘솔 탭은 기존 터미널 연결에 사용한다.

스토리지 화면은 **RAW**, **RBD**, **CephFS**, **ISO** 탭으로 나뉜다. **RAW** 탭에서 노드를 선택한 뒤 **QCOW2 가져오기**로 독립형 QCOW2 파일을 새 RAW 이미지로 등록할 수 있다. 콘솔의 다른 화면으로 이동해도 업로드 진행률과 RAW 변환 상태가 상단에 표시된다. **QCOW2 내보내기**는 사용 중이지 않은 RAW 디스크를 브라우저로 다운로드한다. 두 기능은 관리자와 운영자에게 제공하며, 변환은 선택한 노드의 `remud`에서 직접 처리한다.

VM 생성에서 **영구 RAW 오버레이 만들기**를 켜고 원본 노드와 RAW 디스크를 선택하면, **가상 디스크 용량**에 원본 크기가 기본으로 표시된다. 원본 용량부터 128 GiB까지 지정할 수 있으며, 늘어난 공간에 필요한 파티션이나 파일시스템 확장은 게스트에서 처리한다. 새 디스크는 VM의 변경 블록만 저장한다. 원본 RAW는 읽기 전용으로 공유된다. 오버레이는 노드의 RAW 탭에서 원본 이름과 함께 표시되며 VM 중지·재시작 뒤에도 보존된다. 오버레이가 모두 삭제되면 원본 RAW를 다시 수정하거나 삭제할 수 있다.

이미 만든 오버레이는 연결한 VM을 중지한 뒤 **스토리지 → RAW → 확장**에서 용량을 늘릴 수 있다. 기존 데이터와 원본 RAW는 유지되며, VM을 다시 시작하면 확장된 디스크 용량이 표시된다.

VM은 중지된 후 목록 또는 상세에서 삭제할 수 있다. VM 삭제는 클러스터 기록과 할당만 정리하고 연결된 디스크·ISO·스냅샷은 보존한다.

## 현재 운영 호스트 배포

`node-a`의 사용자 systemd 서비스 `remu-admin.service`로 실행한다. 수신 포트는 3400이며, 1년 유효한 자체 서명 HTTPS 인증서를 사용한다. 서비스는 로컬 컨트롤러 `127.0.0.1:8080`에 연결한다. 사용자 linger가 활성화돼 있으므로 로그인 세션이 없어도 서비스가 실행된다.

```sh
systemctl --user status remu-admin.service
systemctl --user restart remu-admin.service
```

소스 수정 후 `npm run build`와 `go build`를 다시 실행하고, 웹 산출물을 `/home/mgkim/.local/share/remu-admin/web/`, 서버 바이너리를 `/home/mgkim/.local/bin/remu-admin`에 설치한 다음 서비스를 재시작한다. 데이터베이스와 TLS 키는 `/home/mgkim/.local/state/remu-admin/`에 보관한다. 초기 비밀번호는 저장소와 서비스 설정에 기록하지 않는다.

remud 관리 API 변경은 두 노드의 root 소유 `/usr/local/bin/remud` 교체와 systemd 재시작이 필요하다. 빌드 산출물을 대기 위치에 복사한 뒤 `admin-ui/deploy-storage.sh`를 node-a의 대화형 터미널에서 실행한다. 스크립트는 활성 VM이 없는지 검사하고 node-b, node-a 순서로 remud를 적용한 다음 Go 서버와 웹 파일을 적용하며 스토리지·스냅샷 API를 조회해 확인한다. 각 노드의 이전 실행 파일은 `/usr/local/bin/remud.pre-storage`에 보관한다. 로컬과 원격 노드에서 각각 sudo 인증이 필요하다.
