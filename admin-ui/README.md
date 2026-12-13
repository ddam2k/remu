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

Go 서버는 클러스터 컨트롤러와 같은 호스트에서 실행하고 `/var/lib/remu/api.token`을 읽을 수 있어야 한다. 첫 관리자는 비밀번호를 표준 입력으로 전달해 만든다.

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

라우터·서비스 그룹 같은 복합 설정은 JSON 편집기를 제공한다. 스토리지 화면은 노드별 RAW 이미지, 클러스터 공유 ISO, `remu-vm` 풀의 RBD 이미지, `remu-share` 파일시스템의 VM 전용 공유 폴더를 관리한다. ISO는 CephFS에 1 MiB 청크로 업로드하고 VM 생성 시 선택하거나 실행 중인 VM 상세에서 연결·분리한다. 공유 폴더는 빈 폴더만 삭제할 수 있다. VM 생성 화면에서 RAW 부트 경로와 배치 노드, RBD 부트·데이터 URI, CephFS 공유 폴더를 지정한다. 실행 중 디스크 핫플러그는 지원하지 않으며, VM 할당은 생성 시 적용한다. 상세 경로와 제한은 [스토리지 관리 API](../docs/cluster-api.md#스토리지-관리-api)를 참고한다.

VM 생성 화면에서 관리형 Ubuntu Server ISO를 선택한 뒤 **시리얼 콘솔로 부팅**을 선택하면 ISO의 casper 커널·initrd를 공유 CephFS에 준비한다. remu가 커널에 `console=ttyS0,115200n8`을 넣고 ISO를 CD-ROM에 연결해 직접 부팅한다. 이 방식의 설치는 EFI 환경 없이 진행되므로 설치 후 디스크로 부팅할 VM도 BIOS로 생성한다. 이 기능은 노드에 `isoinfo`가 설치돼 있어야 한다. 일반 ISO 부팅에서는 커널 인수 입력이 ISO 내부 GRUB에 전달되지 않는다.
VM 상세의 시리얼 콘솔은 터미널 제어 문자와 방향키 입력을 처리하므로 Ubuntu 설치기의 메뉴를 조작할 수 있다.

VM은 중지된 후 목록 또는 상세에서 삭제할 수 있다. VM 삭제는 클러스터 기록과 할당만 정리하고 연결된 디스크·ISO·스냅샷은 보존한다.

## 현재 운영 호스트 배포

`node-a`의 사용자 systemd 서비스 `remu-admin.service`로 실행한다. 수신 포트는 3400이며, 1년 유효한 자체 서명 HTTPS 인증서를 사용한다. 서비스는 로컬 컨트롤러 `127.0.0.1:8080`에 연결한다. 사용자 linger가 활성화돼 있으므로 로그인 세션이 없어도 서비스가 실행된다.

```sh
systemctl --user status remu-admin.service
systemctl --user restart remu-admin.service
```

소스 수정 후 `npm run build`와 `go build`를 다시 실행하고, 웹 산출물을 `/home/mgkim/.local/share/remu-admin/web/`, 서버 바이너리를 `/home/mgkim/.local/bin/remu-admin`에 설치한 다음 서비스를 재시작한다. 데이터베이스와 TLS 키는 `/home/mgkim/.local/state/remu-admin/`에 보관한다. 초기 비밀번호는 저장소와 서비스 설정에 기록하지 않는다.

remud 관리 API 변경은 두 노드의 root 소유 `/usr/local/bin/remud` 교체와 systemd 재시작이 필요하다. 빌드 산출물을 대기 위치에 복사한 뒤 `admin-ui/deploy-storage.sh`를 node-a의 대화형 터미널에서 실행한다. 스크립트는 활성 VM이 없는지 검사하고 node-b, node-a 순서로 remud를 적용한 다음 Go 서버와 웹 파일을 적용하며 스토리지·스냅샷 API를 조회해 확인한다. 각 노드의 이전 실행 파일은 `/usr/local/bin/remud.pre-storage`에 보관한다. 로컬과 원격 노드에서 각각 sudo 인증이 필요하다.
