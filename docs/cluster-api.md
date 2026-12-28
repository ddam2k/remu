# remu 클러스터 API 명세

이 문서는 현재 구현된 클러스터 API와 LAN 제어 경로를 설명한다. 예시의 ID, 주소, 용량, 시각은 형식을 보여주는 값이다. 실제 응답의 자원 수치와 VM 상태는 실행 환경에 따라 달라진다. 나머지 네트워크 목표는 [클러스터 네트워크 통합 설계](cluster-network-design.md)에 있다. 클러스터 설계와 실행 방법은 [클러스터 설계](cluster-design.md)와 [README](../README.md#클러스터-관리)를 참고한다.

## 연결과 공통 규칙

`combined`와 `controller` 역할의 관리 API는 기본적으로 `http://127.0.0.1:8080`에서 수신한다. `combined`의 로컬 노드 API는 기본적으로 `http://127.0.0.1:8081`에서 수신한다. 모든 요청은 해당 API의 토큰을 `Authorization: Bearer <token>`으로 전달한다. 두 API의 토큰은 서로 다르다. 노드 API는 컨트롤러가 노드 자원과 VM 실행 상태를 확인할 때 사용한다.

JSON 요청에는 `Content-Type: application/json`을 사용한다. 관리 API와 노드 API의 요청 본문 한도는 각각 1 MiB + 64 KiB다. 오류 응답은 `{"error":"설명"}` 형태다. `401`은 토큰 오류, `400`은 요청 형식·값 오류, `404`는 리소스 부재, `409`는 상태·자원 충돌, `503`은 컨트롤러가 노드나 PostgreSQL 작업을 완료할 수 없는 상태를 나타낸다. JSON으로 반환하는 VM 상태는 `starting`, `running`, `pausing`, `paused`, `resuming`, `stopping`, `stopped`, `failed` 중 하나다.

아래 HTTP 예시에는 `Authorization`을 모두 표시했다. `<cluster-token>`과 `<node-token>`을 실제 토큰으로 바꿔야 한다. 노드 이름은 영숫자, `-`, `_`로 이루어진 1~48자다.

### 공통 응답 객체

VM 응답의 `cdrom`은 현재 연결된 ISO 경로다. 비어 있으면 필드가 생략된다.

`NodeStatus`의 `total`, `allocated`, `available`은 각각 `cpus`, `memory_mib`, `disk_bytes`를 담는다. `disk_bytes`는 바이트, `memory_mib`는 MiB다. `ready` 노드만 `available`에 배치 가능 자원을 표시한다. `network_ready`는 등록된 망의 VXLAN·TAP 적용 여부다. VM 배치는 요청한 LAN 각각의 노드별 적용 상태를 검사한다. NAT 게이트웨이와 외부 포워딩은 이 값에 포함되지 않는다. `ingress_bind_ip`는 외부 포워딩에서 사용할 노드별 희망 바인드 주소이며 기본값은 `0.0.0.0`이다. 마지막 보고가 15초 이상 지난 노드는 `unreachable`이 되며 배치 가능 자원은 0이다. `last_seen_unix_ms`는 마지막 관측의 Unix 밀리초다.

`Guest`의 `id`는 `vm-` 뒤에 32자리 16진수가 붙는다. `node`는 소유 노드 이름이며, 연결이 끊긴 노드의 VM에는 `unreachable: true`가 붙는다. `cpus`, `memory_mib`, `disk_bytes`는 할당량이다. 디스크가 없는 VM에서는 `disk_bytes`가 생략될 수 있다. `network_stats`는 VM별 누적 네트워크 카운터이며 `cpu_percent`, `memory_percent`는 수집 가능한 경우의 최근 표본이다. `memory_used_bytes`와 `memory_total_bytes`는 게스트 VirtIO 통계, `host_memory_resident_bytes`는 호스트의 상주 게스트 RAM, `disk_allocated_bytes`는 RAW 파일의 실제 할당량이다. 메모리 통계의 제공 조건과 수치 해석은 [VM 자원 사용량](vm-metrics.md)에 있다. 아래 VM 응답에는 대표 형태를 사용한다.

## 컨트롤러 관리 API

### 스토리지 관리 API

모든 경로는 클러스터 토큰으로 인증한다. 이름은 RAW·CephFS에서 영숫자·`-`·`_` 1~48자, RBD에서 영숫자·`-`·`_`·`.` 1~128자다. 용량은 1~128 GiB이고 확장만 지원한다.

| 리소스 | 목록·생성 | 상세·변경·삭제 | 응답/범위 |
| --- | --- | --- | --- |
| 호스트 RAW | `GET/POST /v1/storage/raw/{node}` | `GET/PUT/DELETE /v1/storage/raw/{node}/{name}` | `{name,path,size_bytes,allocated_bytes}`. 노드의 `<snapshots>/volumes/{name}.raw`에 희소 파일 생성 |
| Ceph RBD | `GET/POST /v1/storage/rbd` | `GET/PUT/DELETE /v1/storage/rbd/{name}` | `{name,uri,size_bytes}`. `remu-vm` 풀만 관리 |
| CephFS 공유 | `GET/POST /v1/storage/cephfs` | `GET/DELETE /v1/storage/cephfs/{name}` | `{name,export}`. 기존 `remu-share` 파일시스템의 `/vm-shared/{name}` 디렉터리 |
| ISO 이미지 | `GET /v1/storage/iso` | `GET/DELETE /v1/storage/iso/{name}` | `{name,path,size_bytes}`. 모든 노드가 공유하는 CephFS ISO 볼륨에 저장 |

RAW·RBD 생성 본문은 `{"name":"root-01","size_gib":8}`이다. CephFS 생성 예시는 `{"name":"team-01","uid":1000,"gid":1000,"mode":"2770"}`이다. `uid`, `gid`, `mode`는 각각 생략할 수 있으며 기본값은 `1000`, `1000`, `"2770"`이다. `mode`는 8진수 숫자 3~4자리 문자열이다. 크기 변경은 `{"size_gib":16}`을 PUT으로 전송한다. 생성은 `201`, 목록·상세·변경은 `200`, 삭제는 `204`를 반환한다. CephFS 생성은 폴더별 키로 실제 마운트를 검증하고, 실패하면 생성한 폴더와 키를 정리한다. 사용 중인 RAW 파일과 RBD 이미지는 삭제할 수 없고, RBD 사용 중에는 확장도 거부한다. RAW의 파일 잠금은 사용 중 확장·삭제를 거부한다. CephFS는 빈 공유 폴더만 삭제할 수 있으며 활성 VM이 연결한 폴더는 삭제할 수 없다. 노드에 접근할 수 없으면 호스트 RAW 작업은 `503`을 반환한다.

`POST /v1/storage/raw/{node}/{name}/qcow2`에 QCOW2 파일을 `application/octet-stream` 본문으로 전송하면 같은 이름의 새 희소 RAW 이미지가 생성되고 `201`과 RAW 메타데이터를 반환한다. 업로드는 최대 129 GiB이고, 가상 디스크 크기는 512바이트의 배수이면서 최대 128 GiB여야 한다. 독립형 비암호화 QCOW2 v2·v3의 현재 디스크 내용을 읽으며, 압축 클러스터(Deflate·Zstandard)와 확장 L2 항목을 처리한다. `GET`은 사용 중이지 않은 RAW 디스크를 희소 QCOW2 v3 첨부 파일로 반환한다. 이미 이름이 존재하거나 내보낼 디스크를 사용 중이면 `409`를 반환한다.

`GET /v1/storage/raw/{node}`는 디스크와 부팅 파일을 함께 반환한다. `kind`는 `disk`, `kernel`, `initrd` 중 하나이며 `format`에는 감지한 파일 형식이 표시된다. 기존 부팅 파일은 등록 이름으로 종류를 추정하며 판별이 어려우면 `kind`가 `boot`다.

`POST /v1/storage/raw/{node}/{name}/upload/{kind}`는 파일 하나를 `application/octet-stream` 본문으로 받는다. `Content-Length`를 지정해야 한다. `disk`는 512바이트 배수로 최대 128 GiB, `kernel`과 `initrd`는 각각 최대 512 MiB다. 성공 시 `201`과 파일 메타데이터를 반환한다. 부팅 파일은 SHA-256 해시 경로로 저장하며 같은 노드에 이미 등록한 내용이면 `409`를 반환한다.

부팅 파일은 응답의 `name`을 사용해 `GET /v1/storage/raw/{node}/{name}/boot`로 다운로드하고 `DELETE`로 등록을 삭제한다. VM이 참조 중이면 삭제 요청은 `409`다. 등록을 삭제해도 부팅 캐시에서 공유하는 해시 파일은 유지한다. VM 설정에는 파일의 `path`를 `boot.kernel` 또는 `boot.initrd`로 지정한다.

등록한 initrd는 같은 `/boot` 경로에 `GET ?initrd=list` 또는 `GET ?initrd={id}`를 보내 내부 목록과 파일을 조회한다. `PUT ?initrd=edit`는 조회한 `ETag`를 `If-Match`로 받고 아래 볼륨 파일 편집과 같은 바이너리 레코드를 사용한다. 원본이 바뀌면 `409`다. 저장 성공 시 `200`과 `name,display_name,path,kind,format,size_bytes,copy`를 반환한다. VM이나 서비스가 참조하는 파일을 변경할 때는 `copy:true`와 새 등록 이름을 반환한다. 그룹 사용 시 편집본은 같은 그룹의 편집자에게 비공개로 등록된다. 참조가 없으면 기존 등록의 경로와 크기를 갱신한다.

`GET /v1/storage/raw/{node}/qcow2/capabilities`는 노드가 QCOW2 전송을 지원하는지 `{"supported":true}` 또는 `{"supported":false}`로 반환한다. 파일을 전송하기 전에 호출할 수 있다.

`POST /v1/storage/raw/{node}/{name}/overlay`는 대상 노드의 관리형 RAW 오버레이를 생성하고 `201`과 RAW 메타데이터를 반환한다. 같은 노드의 RAW를 원본으로 쓰려면 `{"source":{"type":"raw","name":"base"}}`를 보낸다. 완료된 스냅샷을 원본으로 쓰려면 `{"source":{"type":"snapshot","id":"snap-0123456789abcdef0123456789abcdef","node":"node-a"}}`를 보낸다. 스냅샷 디스크가 대상 노드에 없으면 먼저 전송한다. `size_bytes`를 생략하면 원본과 같은 용량을 사용한다. 지정 시 원본 용량부터 128 GiB까지 512바이트 배수로 입력한다. 스냅샷 아티팩트와 볼륨은 같은 파일시스템에 있어야 한다.

`POST /v1/storage/raw/{node}/{name}/docker`는 Docker 이미지를 부팅용 RAW 디스크로 가져온다. `architecture`는 `amd64`(기본값) 또는 `arm64`다. 레지스트리에서 해당 Linux 플랫폼의 매니페스트를 선택하고 이미지 설정의 아키텍처를 검증한다. `amd64`는 `container-base` 기반 오버레이로, `arm64`는 독립 RAW 파일로 게시한다. 성공하면 `201`과 RAW 메타데이터를 반환한다. `size_bytes`는 베이스 용량 이상, 최대 128 GiB의 512바이트 배수다. `env`는 선택 사항이며 같은 이름의 이미지 환경변수를 덮어쓴다.

```json
{
  "image": "nginx:alpine",
  "architecture": "amd64",
  "size_bytes": 8589934592,
  "env": { "APP_ENV": "production" }
}
```

관리 UI에서는 **디스크 및 공유 스토리지 → RAW → Docker 이미지 가져오기**를 사용한다. 반환된 `path`를 대상 노드 VM의 `boot.disk`에 지정하고 UEFI와 `virtio-blk`로 부팅한다. 이미지의 `ENTRYPOINT` 뒤에 `CMD`가 이어지고, `ENTRYPOINT`가 비어 있으면 `CMD`를 실행한다. 이미지의 `WORKDIR`, `USER`, `ENV` 설정이 적용된다. 컨테이너 프로세스의 출력과 종료 상태는 VM 시리얼 콘솔에 기록된다. 루트 파일시스템과 환경변수 설정은 생성한 디스크에 저장된다.

`POST /v1/container-jobs/image/{node}`에는 `image`와 선택적 `architecture`를 보낸다. `POST /v1/container-jobs`의 RAW 및 VM 작업에는 `image.architecture`를 지정한다. VM 작업은 이미지와 같은 아키텍처의 VM 실행 가능 노드를 선택한다. ARM64 VM은 최대 8 vCPU, UEFI, virtio-blk, 기본 이미지 실행 명령을 사용한다. 환경변수는 `image.env`로 지정한다. ARM64에서는 CephFS 연결, 파일 전송, GPU와 VM별 실행 명령 변경이 제한된다.

이미지 설정 조회 결과의 `resolved_image`에는 요청 참조 `requested`, 정규화한 `repository`, `architecture`, 플랫폼 매니페스트의 `manifest_digest`, 확정된 `reference`가 들어 있다. 인덱스에서 선택한 경우 `index_digest`도 제공한다. 미리 본 이미지를 실행할 때는 `image.image`에 반환된 `reference`를 사용한다.

컨테이너 작업은 최초 가져오기 전에 버전을 확정해 PostgreSQL에 저장한다. 이후 같은 작업의 재시도는 태그가 바뀌어도 확정한 digest를 사용한다. `Idempotency-Key`는 32자리 16진수이며 같은 사용자가 같은 요청을 다시 보내면 기존 작업을 반환한다. 다른 요청에 같은 키를 쓰면 `409`를 반환한다. 작업과 RAW 조회에는 `image_version_id`와 `resolved_image`가, 컨테이너 VM에는 두 필드를 담은 `image_version`이 포함된다. 이전에 생성한 디스크와 VM은 이 정보가 없을 수 있다.

새 Docker RAW는 게시할 때 Linux 파일시스템의 `user.remu.image` 확장 속성에 출처를 기록한다. 볼륨 디렉터리는 사용자 확장 속성을 지원해야 한다. 이 정보는 가져온 이미지의 출처이며 부팅 후 디스크에 기록된 내용의 해시는 별도로 계산한다.

#### 이미지 버전 준비 및 재사용

`POST /v1/container-jobs`의 `kind: "raw"` 작업은 디스크 전체를 읽기 전용 부팅 원본으로 저장하고 노드에서 부팅 설정을 확인한다. `GET /v1/container-jobs/{id}`가 `complete`이면 `image_version_id`로 재배포할 수 있다. `GET /v1/container-images`와 `GET /v1/container-images/{id}`는 준비된 버전의 이미지 정보, 원본 SHA-256, 용량, 노드와 참조 수를 반환한다.

기존 버전으로 VM을 생성할 때는 `kind: "vm"`에서 `image` 대신 `image_version_id`를 지정한다. 부팅 원본을 검증한 뒤 VM 전용 디스크를 만든다. 이미지에 저장된 기본 실행 설정을 사용하고, 허용되는 경우 `env`와 `autostart`로 재정의한다. 레지스트리가 중단돼도 보존된 버전으로 새 VM을 시작할 수 있다. `DELETE /v1/container-images/{id}`는 참조 중인 VM이나 작업이 있으면 `409`를 반환한다. 삭제가 완료되면 버전과 원본 RAW를 정리한다. 내용 해시로 관리하는 노드의 아티팩트 캐시는 공유한다.

```sh
remu image prepare web-v2 registry.example.com/team/web:v2 --node node-a --size-gib 4
remu image job JOB_ID
remu image list
remu image show IMAGE_VERSION_ID
```

`POST /v1/storage/autostart/{node}`에 `{"disk":"/path/to/disk.raw"}`를 보내면 사용 중이지 않은 Docker RAW의 기본 자동 실행 설정을 반환한다. 새로 가져오는 이미지의 `ENTRYPOINT`와 `CMD`는 별도 배열로 보관한다. 이전 이미지의 실행 파일과 인수는 합쳐진 형태로 `command`에 반환한다. 일반 디스크는 비활성화된 기본 설정을 반환한다.

일반 Linux VM과 컨테이너 VM에서 `enabled`와 `restart_on_failure`를 모두 `true`로 설정하면 프로그램이 0이 아닌 종료 코드를 반환하거나 시그널로 종료될 때 같은 VM에서 5초 뒤 다시 실행한다. 정상 종료하면 재실행을 멈추고 VM은 계속 실행된다. 자동 실행을 켜고 `restart_on_failure`를 끄면 프로그램이 끝날 때 게스트가 VM 종료를 요청한다. 재실행의 기본값은 `false`다. 이미지의 기본 명령을 사용하는 컨테이너 VM에도 기본값이 적용된다.

`GET /v1/vms/{vm}/autostart`는 저장된 설정 또는 중지된 VM의 디스크 기본값을 조회한다. 실행 중인 VM에서 저장된 설정이 없는 경우 `null`을 반환한다. 중지된 개별 VM의 `PUT /v1/vms/{vm}/autostart` 및 VM 생성 요청의 `boot.autostart`는 다음 형식을 사용한다.

```json
{
  "enabled": true,
  "restart_on_failure": true,
  "container": true,
  "entrypoint": ["/docker-entrypoint.sh"],
  "command": ["nginx", "-g", "daemon off;"]
}
```

각 배열 요소는 실행 파일 또는 인수 하나다. `enabled: false`면 부팅 후 기본 OCI 프로세스 실행도 생략한다. 변경한 설정은 해당 VM에 적용되며 이미지 디스크의 기본 설정을 변경하지 않는다. 일반 Linux VM에는 `container: false`, 빈 `entrypoint`, 실행 파일과 인수를 담은 `command`를 지정한다. Linux의 자동 실행은 systemd 또는 OpenRC 게스트 서비스에서 `qemu_fw_cfg` 또는 REmu가 만든 NoCloud Seed의 실행 파일을 읽는다. cloud-init의 마지막 설정 단계에서 서비스를 설치하며, 기존 게스트의 경우 아래 명령을 자동 실행이 설정된 부팅에서 root로 한 번 실행한다.

```sh
mkdir -p /mnt/remu-seed
mount -o ro /dev/sr1 /mnt/remu-seed
sh /mnt/remu-seed/remu-install.sh
umount /mnt/remu-seed
```

별도 Seed를 지정한 VM에는 펌웨어 경로를 사용한다. 이 경우 게스트의 `qemu_fw_cfg` 드라이버가 필요하다.

```sh
modprobe qemu_fw_cfg
sh /sys/firmware/qemu_fw_cfg/by_name/opt/remu/autostart-install.sh/raw
```

CLI에서는 `remu vm autostart VM`으로 조회하고, 위 JSON 형식의 파일을 `remu vm autostart VM --config startup.json`으로 저장하거나 `remu vm start --autostart startup.json ...`으로 생성 시 지정한다.

`GET /v1/vms/{vm}/system-logs`는 VM 관리 권한으로 최근 512개 이벤트를 최신순으로 조회한다. 노드는 VM을 중지하거나 다시 시작해도 기록을 유지하며, VM을 삭제할 때 함께 삭제한다. `timestamp_ms`는 노드에서 이벤트를 기록한 Unix 시각의 밀리초 값이다. `vm_running`은 VMM 기동 완료 시각이고 `boot_complete`는 게스트 자동 실행 서비스 또는 컨테이너 초기화가 준비 완료를 알린 시각이다. `program_exit`의 `exit_code`는 셸에서 확인한 종료 코드다. 129~192는 시그널 종료로 추정한다.

```json
[
  {"timestamp_ms": 1798360678205, "event": "vm_stopped", "reason": "autostart_exit"},
  {"timestamp_ms": 1798360676099, "event": "vm_stop_requested", "reason": "autostart_exit"},
  {"timestamp_ms": 1798360676094, "event": "program_exit", "reason": "nonzero_exit", "exit_code": 7}
]
```

시리얼 콘솔 `ttyS0`는 별도의 BusyBox 루트 셸을 열고 부팅 실패 메시지를 표시한다. 기본 커널 인수 `quiet`는 일반 커널 부팅 메시지를 줄인다. 이미지에 셸이 없어도 이미지의 루트 파일시스템에서 명령을 실행할 수 있다. 콘솔 입력과 Ctrl+C는 시리얼 셸의 포그라운드 작업에 전달되고, 이미지의 실행 프로그램은 표준 입력으로 EOF를 받는다. 셸에서 `exit`하면 새 프롬프트가 열린다. 워크로드 출력은 `amd64`에서 읽기 전용 `ttyS1`, `arm64`에서 기본 시리얼 콘솔로 전달된다. 기존 Docker 이미지 VM에도 새 노드 데몬에서 콜드 부팅할 때 적용된다.

노드 서비스는 OCI 레지스트리에서 매니페스트와 레이어를 직접 내려받고 SHA-256을 확인한다. 레지스트리에는 HTTPS로 접속하며 루프백 주소에는 HTTP를 사용한다. 사설 레지스트리는 서비스 계정의 `$DOCKER_CONFIG/config.json` 또는 `~/.docker/config.json`에서 `auths`에 저장한 `auth`, `username`과 `password`, 또는 `identitytoken`을 읽는다. 외부 자격 증명 도우미는 지원하지 않는다.

`remud`는 GPT와 EFI 부팅 영역을 준비하고 RAW 디스크의 ext4에 OCI 레이어를 직접 기록한다. 일반 tar, gzip, zstd와 레이어의 파일 교체·삭제를 지원한다. 가져오기에는 Docker 데몬, QEMU, mtools, 디스크 생성 명령 또는 KVM이 필요 없다. `--role combined --disable-vm`으로 시작한 노드에서도 가져올 수 있다.

`amd64`는 `container-base.raw`를 공유하는 RAW 오버레이를 만들고 `arm64`는 `container-base-arm64.raw`를 사용해 독립 RAW 디스크를 만든다. 두 베이스를 같은 노드의 `volumes` 디렉터리에 둘 수 있다. 베이스가 없으면 `amd64`는 `ubuntu-24.04-uki-base.raw` 또는 `ubuntu-oci-24-04-uki-base.raw`, `arm64`는 `ubuntu-24.04-uki-base-arm64.raw`에서 자동으로 등록한다. 원본은 GPT의 첫 파티션에 `EFI/BOOT/BOOTX64.EFI` 또는 `EFI/BOOT/BOOTAA64.EFI` UKI, 두 번째 파티션에 Linux 루트 영역을 둔다. UKI에는 대상 커널, gzip initramfs 및 정적 BusyBox가 필요하다.

`remu disk container-base --architecture arm64 /var/lib/remu/volumes`로 미리 등록할 수 있다. 호스트와 다른 아키텍처의 원본 UKI에서 새 베이스를 만들 때는 REmu를 빌드할 때 `REMU_CROSS_CC`에 해당 아키텍처의 정적 C 크로스 컴파일러를 지정한다. 이미 등록한 베이스에는 실행기가 포함되어 있다. [새 Ubuntu 노드에서 베이스 만들기](container-base-build.md)

변환은 공개 QCOW2 명세를 바탕으로 `remud`에 구현되어 있다. 압축 해제에는 `flate2`(`MIT OR Apache-2.0`)와 `ruzstd`(MIT)를 사용한다. `remud`를 재배포할 때는 [QCOW2 압축 라이선스 고지](qcow2-third-party-notices.txt)를 함께 제공한다.

VM에 할당할 때 RAW 응답의 `path`를 `boot.disk`에 넣고 해당 노드를 `X-Remu-Target-Node`로 지정한다. RBD 응답의 `uri`는 `boot.disk` 또는 `boot.data_disks`에 넣는다. 데이터 디스크는 RBD 부트 디스크를 쓰는 VM에 최대 7개까지 연결할 수 있다. CephFS 응답의 `export`는 `boot.shared_folder`에 넣는다. 이 값은 `remu-share/{name}`이고, 게스트의 VirtIO-fs 마운트 태그는 항상 `remu-share`다. VM을 중지한 뒤 변경한 RBD 데이터 디스크와 공유 설정은 다음 시작에 적용된다.

VM을 만들면서 영구 오버레이를 생성하려면 `boot.disk`에 같은 노드의 관리형 RAW 디렉터리 안에 있는 새 `{name}.raw` 경로를, `boot.overlay_base`에 기존 관리형 RAW의 이름을 지정한다. `X-Remu-Target-Node`는 원본이 있는 노드로 지정한다. `boot.overlay_size_bytes`를 생략하면 원본 용량을 사용한다. 지정 시 원본 용량부터 128 GiB까지 512바이트의 배수로 입력한다. 원본 범위를 넘어선 영역은 VM이 처음 기록하기 전까지 0으로 읽힌다. 오버레이는 펌웨어 부팅 또는 명시한 커널로 부팅한다. RAW 목록은 오버레이의 `overlay_base`와 변경분의 실제 할당량을 반환한다. VM을 재시작하거나 삭제해도 오버레이는 RAW 목록에 남는다. 다른 VM에 연결할 때는 기존 오버레이의 `path`만 `boot.disk`에 지정한다. 오버레이가 참조하는 원본 RAW는 쓰기 연결, 확장, 삭제가 제한된다. QCOW2 내보내기는 원본과 변경분을 합친 디스크를 반환한다.

이미 생성된 영구 오버레이는 연결한 VM을 중지한 뒤 RAW 크기 변경 API로 128 GiB까지 확장할 수 있다. 새 용량은 오버레이에만 적용되며 기존 데이터와 원본 RAW는 유지된다. 확장한 공간은 VM을 다시 시작하면 사용할 수 있다.

VM 생성 시 `boot.overlay_base`에 기존 관리형 RAW 오버레이의 이름도 지정할 수 있다. 사용 중인 원본 오버레이가 있으면 연결한 VM을 먼저 중지한다. 새 디스크는 부모 오버레이를 참조하며 변경 블록을 초기 복사 없이 함께 읽는다. 새 VM의 쓰기는 자식 디스크에 저장된다. 자식 디스크가 남아 있는 동안 부모의 쓰기 연결, 확장, 삭제는 제한된다. 가상 용량의 기본값과 최솟값은 선택한 원본 오버레이의 가상 용량이다. 최하위 RAW 위에 최대 16개의 오버레이를 연결할 수 있다. 관리 UI의 **영구 RAW 오버레이 만들기**에서 Docker 이미지로 만든 RAW 오버레이도 선택할 수 있다.

다단 체인을 저장한 볼륨 디렉터리는 이 형식을 지원하는 `remud`로 관리한다. QCOW2 내보내기로 다단 디스크의 전체 내용을 독립 이미지로 보관할 수 있다.

`POST /v1/storage/rbd`에 `{"name":"vm-root","size_gib":32,"clone_from":"ubuntu-base"}`를 보내면 사용 중이지 않은 원본 RBD 이미지의 Linked Clone을 만든다. `clone_from`을 생략하면 빈 이미지를 생성한다. 클론 크기는 원본 이상이고 최대 128 GiB이며 생성 및 조회 응답에는 부모 이미지의 `parent` URI가 포함된다. 클론의 `uri`는 일반 RBD 이미지와 동일하게 VM에 연결하고, 부모 이미지에 클론이 남아 있으면 삭제를 거부한다. 그룹 사용자는 원본의 사용 권한이 필요하며 새 이미지의 논리 크기를 그룹 할당량에 반영한다.

컨트롤러는 RAW와 CephFS 요청을 인증된 노드 API에 전달하고 RBD는 librbd로 직접 처리한다. 내부 노드 API는 `/v1/node/storage/raw[/{name}]`, `/v1/node/storage/cephfs[/{name}]`이며 브라우저에 직접 노출하지 않는다.

ISO 이름은 영숫자·`-`·`_` 1~48자다. `PUT /v1/storage/iso/{name}/chunks/{offset}`에 `application/octet-stream`으로 최대 8 MiB씩 순서대로 올린다. offset은 1 MiB 배수이며 0부터 시작한다. 기존 1 MiB 청크도 사용할 수 있다. 재전송한 청크가 이미 저장된 구간과 겹치면 해당 바이트가 같은지 확인한 후 나머지를 기록한다. `combined`와 `combined-networkonly` 컨트롤러는 `--iso-root`를 지정하면 로컬 노드에서 ISO를 처리한다. 네트워크 전용 컨트롤러에도 VM 노드와 동일한 CephFS ISO 볼륨을 같은 경로에 마운트해야 한다. 완료 후 `POST /v1/storage/iso/{name}/complete`에 `{"size_bytes":65536}`을 보내 등록한다. ISO 9660 헤더, 2048바이트 정렬, 최대 16 GiB를 검사한다. 업로드만 취소하려면 `DELETE /v1/storage/iso/{name}/upload`를 호출한다. 임시 파일이 없어도 `204`를 반환하며, 등록된 ISO는 이 경로에서 삭제하지 않는다. 사용 중인 ISO는 삭제할 수 없다. `--iso-root`를 지정한 노드는 이 경로가 CephFS가 아니면 ISO 작업에 `503`을 반환한다.

ISO는 CD-ROM에 연결해 부팅한다. `boot.append`는 직접 커널 부팅에만 적용되며 ISO 내부 부트로더에는 전달되지 않는다. VM 생성 시 `boot.graphics: true`를 지정하면 그래픽 화면과 PS/2 키보드·마우스를 사용할 수 있다. 기존 시리얼 전용 VM은 `graphics: false` 기본값을 유지한다.

그래픽 VM의 `boot.vram_mib`, `boot.max_width`, `boot.max_height` 기본값은 각각 `16`, `1920`, `1080`이다. VRAM은 `16`, `32`, `64` MiB 중 선택한다. 최대 해상도는 `640×480`, `800×600`, `1024×768`, `1280×720`, `1280×1024`, `1600×900`, `1920×1080`, `1920×1200`, `2560×1440`, `2560×1600`, `3840×2160` 중 선택한다. 16 MiB는 1920×1200까지, 32 MiB는 2560×1600까지, 64 MiB는 3840×2160까지 허용한다. 제한을 넘는 조합은 거부한다. 장치는 VRAM 크기를 VBE 레지스터와 PCI BAR에 반영하고 최대 해상도를 가상 모니터 EDID의 권장 모드로 제공한다. 게스트 OS가 실제 해상도를 선택하며, BIOS 설치 화면은 EDID를 사용하지 않을 수 있다. VM 상태의 `vram_mib`, `max_width`, `max_height`는 그래픽 설정을 표시한다. 기존 스냅샷에 설정이 없으면 종전 16 MiB·1920×1200 제한으로 복원한다. 실행 중 VRAM 크기와 최대 해상도는 변경할 수 없다. 중지된 일반 VM은 `PUT /v1/vms/{vm}/display`에 `{"vram_mib":32,"max_width":2560,"max_height":1440}`을 보내 다음 시작에 적용할 수 있다.

VM 생성 시 ISO 응답의 `path`를 `boot.cdrom`에 넣는다. 모든 노드에서 동일한 경로로 읽을 수 있으므로 ISO만을 위해 대상 노드를 고정할 필요는 없다. 설치 미디어로 부팅하려면 `boot.order`를 `cdrom`으로 설정한다. `PUT /v1/vms/{vm}/cdrom` 본문 `{"name":"installer"}`로 공유 ISO를 연결하고, `DELETE /v1/vms/{vm}/cdrom`으로 분리한다. 실행 중 또는 일시 정지된 VM은 즉시 변경하고, 중지·실패 VM은 다음 시작에 적용한다. 응답은 갱신된 `Guest`다. 게스트에는 항상 빈 광학 드라이브가 노출되어 동작 중 미디어 연결을 감지할 수 있다. VM에 할당된 ISO는 중지 상태에서도 삭제할 수 없다. 서비스 그룹 소유 VM과 스냅샷 작업 중인 VM의 미디어 변경은 거부한다.

중지·실패한 일반 VM은 `POST /v1/vms/{vm}/start`로 같은 VM ID와 디스크를 사용해 다시 시작한다. 응답은 `202 Accepted`와 `starting` 상태의 `Guest`다. VM은 기존 노드에서 재시작하며, 호스트 디스크와 ISO가 존재하고 자원과 네트워크가 준비되어 있어야 한다. VM 생성 때 지정한 디스크 생성 요청은 다시 실행하지 않는다. 일시 정지 상태의 `resume`과 중지 상태의 `start`는 별개다. 서비스 그룹 VM과 디스크 템플릿 기반 VM은 이 경로로 시작할 수 없다.

`POST /v1/vms`의 `boot.cloud_init`에는 `password_hash`(SHA-512 crypt), `ssh_public_key`(OpenSSH 공개키), `ssh_password_auth`(기본값 `false`)를 지정할 수 있다. 해시와 공개키 중 하나 이상이 필요하며 SSH 비밀번호 로그인을 허용하려면 해시가 필요하다. 부트 디스크가 필요하며 이 설정은 `boot.seed`와 같은 CD-ROM 슬롯을 쓴다. NoCloud 인스턴스 ID는 VM ID를 사용한다. [NoCloud 데이터 소스](https://docs.cloud-init.io/en/24.2/reference/datasources/nocloud.html)

정지된 RAW 디스크 VM의 부팅 방식은 `GET /v1/vms/{vm}/boot`로 확인하고, `PUT /v1/vms/{vm}/boot`에 `{"action":"extract"}`를 보내 직접 부팅 프로필을 만들고 적용한다. 단일 RAW와 영구 RAW 오버레이를 지원한다. 오버레이를 사용할 경우 노드는 원본과 변경분을 합친 디스크를 읽는다. ext4 또는 XFS의 GRUB 기본 항목에서 커널, initrd, 인수를 읽으며 Rocky Linux의 GRUB2 BLS 항목도 지원한다. GRUB 설정이 없는 경우에는 FAT EFI 시스템 파티션의 `/EFI/BOOT/BOOTX64.EFI`에 있는 x86-64 UKI의 내장 커널, initramfs, 커널 인수를 사용한다. 디스크는 읽기 전용으로 열고 생성된 프로필은 호스트에 별도로 저장한다. 다음 시작에 직접 부팅이 적용된다. 추출이 실패하면 응답의 `error`에 원인이 표시되고 VM에 설정된 UEFI 또는 BIOS를 사용한다.

`{"action":"firmware"}`로 기존 펌웨어 부팅을 선택할 수 있다. 유효한 프로필이 있으면 `{"action":"direct"}`로 직접 부팅을 다시 선택한다. 현재 방식은 `direct`, 프로필 사용 가능 여부는 `profile_available`에 표시된다.

중지·실패한 일반 VM의 CPU·메모리는 `PUT /v1/vms/{vm}/compute`에 `{"cpus":4,"memory_mib":4096,"memory_stats":true}`를 보내 변경한다. `memory_stats`는 선택 필드이며 생략하면 기존 설정을 유지한다. CPU는 1–16개, 메모리는 256–65536 MiB이며 응답은 변경된 `Guest`다. 새 값은 다음 시작에 적용되고, 시작 시 기존 노드의 가용 자원을 다시 확인한다. 실행 중 VM과 서비스 그룹 VM의 CPU·메모리는 이 경로로 변경할 수 없다.

`GET /v1/vms/{vm}/settings`는 `editable`과 현재 `settings`를 반환한다. 설정을 변경하려면 응답의 `settings` 객체를 수정해서 `PUT /v1/vms/{vm}/settings`로 보낸다. 중지된 개별 VM에서 이름, CPU·메모리, 그래픽, NIC와 단일 LAN, 부팅 옵션, RBD 데이터 디스크, CephFS 공유와 게스트 마운트 경로를 저장할 수 있다. 고정 IP 포워딩으로 임대가 유지되는 경우 LAN을 변경하기 전에 포워딩을 제거한다.

### Guest Agent 설치

개별 x86-64 Linux VM의 관리 및 제어 권한이 필요하다. 컨테이너는 부팅 중 initramfs에서, 일반 Linux는 CIDATA ISO의 설치 파일로 에이전트를 준비한다. 노드 준비 방법은 [Guest Agent 문서](../guest-agent/README.md)에 있다.

| 경로 | 동작 |
| --- | --- |
| `GET /v1/vms/{vm}/agent/install` | VM과 노드의 설치 조건을 확인한다. `method`, `needs_stop`, `serial_available`을 반환한다. |
| `POST /v1/vms/{vm}/agent/install` | 정지된 VM에서 `guest_agent`와 `guest_agent_install`을 활성화하고 기존 VM ID로 시작한다. 응답 `202`는 시작 요청 접수다. |
| `POST /v1/vms/{vm}/agent/install/serial` | 설치 미디어가 연결된 일반 Linux VM의 시리얼 콘솔에 고정 설치 명령을 보낸다. root 로그인과 VM 사용 권한이 필요하다. `204`는 명령 전달을 뜻한다. |
| `GET /v1/vms/{vm}/agent` | `protocol=1`과 `boot_id`를 확인해 연결을 판정한다. |

실행 중인 VM은 사전 확인 후 `POST /v1/vms/{vm}/stop`을 요청하고 중지 상태를 확인한 뒤 설치한다. 서비스 그룹이 직접 관리하는 복제본과 별도 seed ISO를 사용하는 VM은 설치 요청을 거부한다. 설정에서 Guest Agent 장치를 해제하면 이후 부팅에서 자동 설치도 해제된다.

### 디스크 볼륨의 파일 관리

아래 경로 앞에 RAW는 `/v1/storage/raw/{node}/{name}`, RBD는 `/v1/storage/rbd/{name}`을 붙인다. 조회와 다운로드를 포함한 모든 작업에 디스크 관리 권한이 필요하다. 그룹 기능이 꺼져 있으면 관리자와 운영자가 사용할 수 있다. VM을 정상 종료하거나 디스크를 분리한 후 사용한다. 파일 전송이 끝날 때까지 디스크 잠금을 유지한다.

| 요청 | 응답과 동작 |
| --- | --- |
| `GET /volumes` | `[{number,name,size_bytes,format}]`. GPT·MBR 파티션 번호를 사용한다. 파티션 테이블이 없으면 전체 디스크 번호는 0이다. 미지원 형식은 `format: null`이다. |
| `GET /files?volume=1&path=docs` | 현재 폴더의 `[{name,directory,regular,size_bytes,modified_unix,version}]`. 폴더를 먼저 표시한다. 수정 시간은 Unix 초 단위다. |
| `GET /file?volume=1&path=docs%2Freport.txt` | 일반 파일을 `application/octet-stream` 첨부 파일로 내려받는다. |
| `PUT /file?volume=1&path=docs%2Freport.txt` | `Content-Length`와 바이너리 본문을 보내 새 파일을 만든다. 성공 시 `201`을 반환한다. 기존 항목은 덮어쓰지 않는다. |
| `GET /file?volume=1&path=docs%2Freport.txt&version={version}` | 목록에서 받은 버전을 확인한 뒤 편집할 원본과 내용의 SHA-256을 따옴표로 감싼 `ETag` 헤더를 반환한다. |
| `PUT /file?volume=1&path=docs%2Freport.txt&version={version}` | 같은 버전과 함께 원본의 `ETag`를 `If-Match` 헤더로 보내고, `Content-Length`와 수정본 전체를 바이너리로 전송한다. 파일 내용을 변경하고 `204`를 반환한다. |
| `DELETE /file?volume=1&path=docs%2Freport.txt&version={version}` | 목록에서 받은 버전과 현재 파일의 식별자·크기·수정 시간이 일치하면 파일을 삭제하고 `204`를 반환한다. |

편집할 때 원본과 수정본은 각각 512 MiB 이하여야 한다. 서버는 디스크 잠금을 획득하고 버전과 내용이 모두 일치할 때 파일시스템의 덮어쓰기 기능으로 저장한다. 새 데이터를 기록할 여유 공간이 필요하다. 버전 또는 내용이 달라지면 `409`를 반환한다. 변경된 원본을 다시 조회한 뒤 수정 내용을 검토한다. 새 파일 업로드에는 `version`과 `If-Match`를 모두 생략한다.

initrd를 편집할 때는 위의 버전이 포함된 `/file` 요청에 다음 쿼리를 추가한다. GET 응답의 `ETag`는 전체 이미지의 해시다. 압축을 푼 데이터는 총 512 MiB, 항목 수는 100,000개까지 지원한다.

| 요청 | 동작 |
| --- | --- |
| `GET &initrd=list` | 압축 구간별 형식 `formats`와 내부 파일 목록 `entries`를 반환한다. 항목은 `id,path,kind,size,mode,target,editable`을 포함한다. |
| `GET &initrd={id}` | 최대 16 MiB의 일반 파일 내용을 바이너리로 반환한다. |
| `PUT &initrd=edit` | 원본 `ETag`를 `If-Match`로 보내고 수정한 파일을 최대 1,024개, 합계 32 MiB까지 전송한다. 각 레코드는 빅 엔디언 32비트 항목 ID, 32비트 바이트 길이, 새 파일 내용 순서다. 저장 후 `204`를 반환한다. |

`path`는 선택한 볼륨의 루트를 기준으로 한 UTF-8 상대 경로를 URL 인코딩한다. 루트 목록은 `path`를 생략한다. 절대 경로, 빈 경로 조각, `.`, `..`, 역슬래시와 제어 문자는 허용하지 않는다. 심볼릭 링크를 따라가지 않으며 폴더를 삭제할 수 없다. 경로는 4,096바이트, 각 이름은 255바이트, 폴더당 5,000개 항목, 파일당 128 GiB까지 지원한다. 잘못된 쿼리는 `400`, 사용 중인 디스크, 중복 이름, 삭제 버전 불일치 등은 `409`를 반환한다.

RAW 오버레이는 원본과 변경분을 합쳐 읽는다. 다른 오버레이가 참조하는 원본에는 쓸 수 없다. 파일시스템은 ext2/3/4, XFS, FAT, NTFS를 지원한다. XFS 쓰기는 v5에서 지원하며 파일시스템 기능이나 정상 종료 여부에 따라 쓰기가 거부될 수 있다. 암호화와 LVM은 지원하지 않는다. Disk Atlas `26.2.0-a`는 사전 출시 버전이므로 변경 전 백업을 권장한다. [파일시스템 라이선스 고지](../licenses/volume-files-third-party-notices.txt)

Linux에서 `python3 tests/volume_files.py --remud target/debug/remud`로 임시 RAW 디스크를 검증한다. KVM 접근 권한과 `mkfs.ext4`, `debugfs`, `e2fsck`, `sfdisk`가 필요하다. 추가 파일시스템 도구가 설치되어 있으면 해당 형식도 검사한다. 임시 PostgreSQL 데이터베이스를 `REMU_DATABASE_URL`로 지정하고 웹 UI를 빌드한 뒤 `--combined --admin /path/to/remu-admin`을 추가하면 로그인부터 어드민 프록시, 컨트롤러, 노드까지 함께 검증한다.

격리된 테스트용 Ceph 클러스터가 있으면 `REMU_CEPH_CONF`를 해당 설정 파일로 지정하고 위 통합 테스트에 `--test-rbd`를 추가한다. `rbd` 명령으로 `remu-vm` 풀에 임시 이미지를 만들어 파일 작업을 수행하고, 내보낸 이미지를 검사한 뒤 임시 이미지를 삭제한다.

### GET /v1/cluster/status

등록된 노드와 VM 수, `ready` 노드의 배치 가능 자원을 조회한다.

```http
GET /v1/cluster/status HTTP/1.1
Host: 127.0.0.1:8080
Authorization: Bearer <cluster-token>

HTTP/1.1 200 OK
Content-Type: application/json

{
  "name": "lab",
  "nodes": 2,
  "ready_nodes": 2,
  "vms": 1,
  "active_vms": 1,
  "available": {
    "cpus": 11,
    "memory_mib": 22528,
    "disk_bytes": 85899345920
  }
}
```

### POST /v1/nodes

접속 가능한 노드 API의 주소와 노드 토큰을 등록한다. 컨트롤러는 등록 전에 해당 노드의 `GET /v1/node/resources`를 호출한다. 같은 이름·주소·토큰·underlay IP의 재등록은 기존 노드를 반환한다. 다른 값과 이름·주소·underlay IP가 겹치면 `409`를 반환한다. URL은 HTTPS origin 또는 루프백 HTTP origin을 사용한다. 사설 `underlay_ip`를 지정하면 노드와 기존 피어에 기본망의 VXLAN 설정을 자동 적용한다. 생략한 노드는 네트워크 없는 VM만 배치할 수 있다.

```http
POST /v1/nodes HTTP/1.1
Host: 127.0.0.1:8080
Authorization: Bearer <cluster-token>
Content-Type: application/json

{
  "name": "node-b",
  "url": "http://127.0.0.1:8082",
  "token": "<node-token>",
  "underlay_ip": "192.168.10.22"
}

HTTP/1.1 201 Created
Content-Type: application/json

{
  "name": "node-b",
  "url": "http://127.0.0.1:8082",
  "underlay_ip": "192.168.10.22",
  "network_ready": true,
  "state": "pending",
  "total": {"cpus": 0, "memory_mib": 0, "disk_bytes": 0},
  "allocated": {"cpus": 0, "memory_mib": 0, "disk_bytes": 0},
  "available": {"cpus": 0, "memory_mib": 0, "disk_bytes": 0},
  "active_vms": 0,
  "last_seen_unix_ms": null
}
```

등록 응답 직후에는 `pending`일 수 있다. 주기적인 노드 자원 보고가 반영되면 `ready`가 된다. `combined` 역할의 로컬 노드는 데몬 시작 시 자동 등록된다.

### GET /v1/networks, GET /v1/networks/{network}

망별 CIDR, NAT 정책, VXLAN VNI, MTU, 원하는 세대와 노드별 적용 세대·오류를 조회한다. `default` 망은 자동 생성되고 이름 있는 사설 LAN은 생성 API로 추가한다. `ready`는 Linux 브리지·VXLAN·TAP 업링크 적용 완료를 뜻한다. 두 물리 노드의 VM 통신과 NAT 기능의 검증 결과는 아니다.

```http
GET /v1/networks/default HTTP/1.1
Host: 127.0.0.1:8080
Authorization: Bearer <cluster-token>

HTTP/1.1 200 OK
Content-Type: application/json

{
  "name": "default",
  "vni": 1,
  "mtu": 1450,
  "cidr": "10.42.0.0/24",
  "kind": "overlay",
  "nat": {"enabled":true,"gateway_ip":"10.42.0.1","owner_node":"node-a"},
  "gateway_ready": true,
  "desired_generation": 3,
  "nodes": [
    {"name":"node-a","underlay_ip":"192.168.10.21","applied_generation":3,"ready":true,"error":null},
    {"name":"node-b","underlay_ip":"192.168.10.22","applied_generation":3,"ready":true,"error":null}
  ]
}
```

### GET /v1/nodes

### POST /v1/networks

이름 있는 사설 LAN을 생성하고 VNI를 할당한다. NAT를 사용하지 않으면 `nat`을 생략한다. 같은 이름은 `409`다. NAT LAN은 지정한 게이트웨이 노드의 최신 설정 적용과 생존 확인이 끝나야 VM을 시작할 수 있다. 준비되지 않았으면 `409`다.

```http
POST /v1/networks HTTP/1.1
Authorization: Bearer <cluster-token>
Content-Type: application/json

{"name":"app","cidr":"10.42.20.0/24","mtu":1450}

HTTP/1.1 201 Created
Content-Type: application/json

{"name":"app","vni":2,"mtu":1450,"desired_generation":1,
 "cidr":"10.42.20.0/24","kind":"overlay",
 "nat":{"enabled":false,"gateway_ip":null,"owner_node":null},
 "gateway_ready":false,"nodes":[]}
```

NAT를 켜려면 `nat.enabled=true`와 등록된 `nat.owner_node`를 지정한다. 현재 사용자 지정 게이트웨이 IP는 지원하지 않으며 CIDR 첫 호스트 주소를 사용한다.

### PUT /v1/nodes/{node}

모든 노드 수신 TCP 포워딩에 사용할 IPv4 바인드 주소를 저장한다. 이미 만든 포워딩 규칙은 조정기가 노드별 리스너에 새 주소를 적용한다. `GET /v1/network-forwards/{name}`의 노드별 `ready`와 `error`로 결과를 확인한다.

```http
PUT /v1/nodes/node-a HTTP/1.1
Authorization: Bearer <cluster-token>
Content-Type: application/json

{"ingress_bind_ip":"192.168.10.21"}

HTTP/1.1 200 OK
Content-Type: application/json

{"name":"node-a","url":"http://127.0.0.1:8081","underlay_ip":null,
 "ingress_bind_ip":"192.168.10.21","network_ready":false,"state":"ready",
 "total":{"cpus":8,"memory_mib":16384,"disk_bytes":107374182400},
 "allocated":{"cpus":0,"memory_mib":0,"disk_bytes":0},
 "available":{"cpus":8,"memory_mib":16384,"disk_bytes":53687091200},
 "active_vms":0,"last_seen_unix_ms":1796947200000}
```

### GET /v1/nodes

클러스터의 모든 노드 상태를 이름순으로 조회한다.

`vm_disabled`가 `true`인 노드는 VM 배치 대상에서 제외된다. `network_only`가 `false`이면 RAW와 부팅 파일 등 스토리지 API를 사용할 수 있다. `available`은 VM 배치 용량이고 `storage_free_bytes`는 노드 상태 디렉터리가 있는 파일시스템의 여유 공간이다.

```http
GET /v1/nodes HTTP/1.1
Host: 127.0.0.1:8080
Authorization: Bearer <cluster-token>

HTTP/1.1 200 OK
Content-Type: application/json

[
  {
    "name": "node-a",
    "url": "http://127.0.0.1:8081",
    "state": "ready",
    "total": {"cpus": 8, "memory_mib": 16384, "disk_bytes": 107374182400},
    "allocated": {"cpus": 2, "memory_mib": 1024, "disk_bytes": 4294967296},
    "available": {"cpus": 6, "memory_mib": 12288, "disk_bytes": 53687091200},
    "active_vms": 1,
    "last_seen_unix_ms": 1796947200000
  }
]
```

### GET /v1/nodes/{node}

이름으로 한 노드의 상태를 조회한다. 등록되지 않은 이름은 `404`를 반환한다.

```http
GET /v1/nodes/node-a HTTP/1.1
Host: 127.0.0.1:8080
Authorization: Bearer <cluster-token>

HTTP/1.1 200 OK
Content-Type: application/json

{
  "name": "node-a",
  "url": "http://127.0.0.1:8081",
  "state": "ready",
  "total": {"cpus": 8, "memory_mib": 16384, "disk_bytes": 107374182400},
  "allocated": {"cpus": 2, "memory_mib": 1024, "disk_bytes": 4294967296},
  "available": {"cpus": 6, "memory_mib": 12288, "disk_bytes": 53687091200},
  "active_vms": 1,
  "last_seen_unix_ms": 1796947200000
}
```

### DELETE /v1/nodes/{node}

노드를 등록 해제한다. 활성 VM이 있거나 마지막 보고가 끊긴 노드는 `409`를 반환한다. 등록 해제 시 해당 노드의 클러스터 VM 기록을 삭제한다. 호스트 디스크 파일은 이 API로 삭제하지 않는다.

```http
DELETE /v1/nodes/node-b HTTP/1.1
Host: 127.0.0.1:8080
Authorization: Bearer <cluster-token>

HTTP/1.1 204 No Content
```

충돌 응답 예시는 다음과 같다.

```http
HTTP/1.1 409 Conflict
Content-Type: application/json

{"error":"stop the node's active VMs before removing it"}
```

### GET /v1/vms

등록된 모든 노드의 VM을 이름과 ID 순서로 조회한다. 노드가 연결되지 않아도 마지막으로 관측한 VM 상태를 보여주며, 이때 `unreachable`을 표시한다.

```http
GET /v1/vms HTTP/1.1
Host: 127.0.0.1:8080
Authorization: Bearer <cluster-token>

HTTP/1.1 200 OK
Content-Type: application/json

[
  {
    "id": "vm-0123456789abcdef0123456789abcdef",
    "name": "alpine",
    "state": "running",
    "can_snapshot": true,
    "node": "node-a",
    "cpus": 2,
    "memory_mib": 1024,
    "disk_bytes": 4294967296,
    "network_stats": {
      "rx_bytes": 0,
      "rx_packets": 0,
      "tx_bytes": 0,
      "tx_packets": 0,
      "interfaces": []
    }
  }
]
```

### POST /v1/vms

새 VM의 부팅 설정을 요청한다. 컨트롤러가 부팅 파일과 저장 공간을 확인한 뒤, 요청한 자원을 수용할 수 있는 `ready` 노드 중 가용 vCPU·메모리·디스크 순으로 가장 여유가 많은 노드를 선택한다. 성공 시 `202`와 `starting` 상태의 VM을 반환한다. 실행 완료는 `GET /v1/vms/{vm}`으로 확인한다.

`X-Remu-Target-Node`로 노드 이름을 고정할 수 있다. `Idempotency-Key`를 사용하면 같은 본문과 같은 대상 노드로 재시도할 때 기존 VM ID를 받는다. 키는 영숫자, `-`, `_`로 이루어진 1~48자다. 같은 키를 다른 요청에 사용하면 `409`를 반환한다. `boot`의 생략 필드에는 REST 기본값이 적용되므로 예시처럼 디스크 컨트롤러와 펌웨어를 명시하는 편이 명확하다.

```http
POST /v1/vms HTTP/1.1
Host: 127.0.0.1:8080
Authorization: Bearer <cluster-token>
Content-Type: application/json
Idempotency-Key: create-alpine-001
X-Remu-Target-Node: node-a

{
  "name": "alpine",
  "network": "",
  "boot": {
    "disk": "/srv/remu/alpine.img",
    "disk_controller": "virtio-blk",
    "firmware": "uefi",
    "memory_mib": 1024,
    "cpus": 2,
    "no_network": true
  }
}

HTTP/1.1 202 Accepted
Content-Type: application/json

{
  "id": "vm-0123456789abcdef0123456789abcdef",
  "name": "alpine",
  "state": "starting",
  "can_snapshot": false,
  "node": "node-a",
  "cpus": 2,
  "memory_mib": 1024,
  "disk_bytes": 4294967296,
  "network_stats": {
    "rx_bytes": 0,
    "rx_packets": 0,
    "tx_bytes": 0,
    "tx_packets": 0,
    "interfaces": []
  }
}
```

`boot.create_disk_gib`로 새 RAW 디스크를 만들 수 있다. 기존 디스크를 사용할 때 `source_node`를 생략하면 대상 노드에서 해당 파일을 읽을 수 있어야 한다. `source_node`를 지정하면 원본 노드의 디스크·ISO·커널·initrd·seed·BIOS 파일을 콘텐츠 해시로 검증하며 배치 노드에 자동 복사한다. 여러 노드를 후보로 탐색할 때 복사 실패나 자원 부족이 있으면 다음 노드를 시도한다. `Idempotency-Key`는 복사 전 원본 요청과 비교한다. 큰 원본을 복사할 때 클라이언트의 요청 제한 시간을 충분히 늘려야 한다. 디스크는 노드의 스냅샷 디렉터리와 같은 파일시스템에 둔다. PostgreSQL이 LAN별 VM IP를 예약해 노드에 전달한다. NAT LAN의 VM은 게이트웨이 노드가 준비된 뒤 시작할 수 있다. 기본 LAN은 최초 등록된 언더레이 노드를 게이트웨이로 지정한다. 외부 수신 포트는 클러스터 포워딩 정책에서 관리한다.

VM 실행을 끈 스토리지 노드에서 `--raw-boot-target amd64=node-b --raw-boot-target arm64=node-c`를 지정하면 해당 노드의 RAW를 원본으로 사용하는 VM의 기본 배치 노드를 아키텍처별로 정할 수 있다. `GET /v1/nodes`는 이 설정을 `raw_boot_targets`의 `x86_64`, `aarch64` 키로 표시한다. 명시적인 `X-Remu-Target-Node`가 우선하며, 선택한 노드의 준비 상태와 그룹 배치 권한을 확인한다.

관리 화면에서 원본 RAW의 **VM 실행**을 선택하면 부팅 파일 원본과 배치 노드가 채워진다. API에서는 `POST /v1/vms`에 `source_node`와 `boot.disk`를 지정하고, `boot.architecture`를 이미지에 맞춰 설정한다. `boot.firmware`는 `uefi`, `boot.disk_controller`는 `virtio-blk`를 사용한다. 최초 실행 시 REmu가 원본의 내용 전체를 해시로 검증하고 배치 노드의 VM 전용 디스크에 복사한다. amd64 오버레이는 베이스와 변경 블록을 합쳐 복사한다. ARM64 컨테이너는 UKI에서 커널과 initramfs를 추출해 직접 부팅하며, 이 파일은 해당 VM의 재시작에도 사용한다.

Ceph RBD VM은 `boot.disk`에 `rbd:remu-vm/boot-image`, `boot.data_disks`에 데이터 이미지 URI 배열을 지정한다. `disk_controller`는 `virtio-blk`로 지정하며 데이터 디스크는 최대 7개다. RBD 이미지는 노드 로컬 디스크 복사나 파일시스템 검사를 거치지 않고 각 후보 노드에서 Ceph 연결과 이미지 크기를 확인한다. 같은 RBD 이미지가 활성 VM에 이미 할당돼 있으면 `409`를 반환한다. RBD VM은 스냅샷을 지원하지 않는다. 자세한 준비 절차는 [remu–Ceph 연결 문서](ceph-rbd-remu.md)에 있다.

CephFS 공유 폴더는 `boot.shared_folder: "remu-share"` 또는 관리 API에서 생성한 `"remu-share/NAME"`으로 지정한다. 선택한 VM에서는 `remud` 내부의 VM별 파일시스템 스레드가 `libcephfs`로 해당 디렉터리에 연결하고 VirtIO-fs 요청을 처리한다. 해당 노드에서 전용 CephX 키 접근을 확인하며, 공유 폴더를 선택하지 않은 VM에는 장치를 추가하지 않는다. 게스트 마운트 방법과 보안 경계는 [CephFS 공유 폴더 문서](cephfs-shared-folder.md)를 따른다. 공유 폴더를 연결한 VM은 스냅샷을 지원하지 않는다.

`boot.shared_mount_path`에 `/mnt/remu-share`와 같은 절대 게스트 경로를 지정하면 부팅 시 공유가 자동 마운트된다. 일반 Linux에서는 NoCloud를 사용하며 REmu Docker 이미지 VM에서는 ENTRYPOINT 전에 마운트한다.

선택 필드 `boot.shared_group_users`는 공유 GID의 보조 그룹에 추가할 게스트 계정 이름 배열이다. 중지된 VM의 설정에서는 같은 필드를 `share.shared_group_users`에 지정한다. 자동 마운트가 필요하며, 최대 32개 이름을 지정할 수 있다. 부팅 시 찾을 수 없는 계정은 로그에 남기고 다음 계정을 처리한다.

`snapshot_template_id`와 `source_node`를 함께 지정하면 배치 노드의 읽기 전용 스냅샷 디스크에서 VM 전용 영구 RAW 오버레이를 만든다. 같은 노드에서 같은 디스크 이미지를 재사용하고 VM별 변경 블록만 저장한다. 아티팩트와 볼륨이 서로 다른 파일시스템에 있어 하드 링크를 만들 수 없으면 VM 전용 RAW 복사본을 사용한다. RAW 목록에서 스냅샷 오버레이의 `overlay_base`는 스냅샷 ID이고 `snapshot_base`는 `true`다. VM을 다시 시작해도 같은 볼륨을 사용한다. 이 방식은 **콜드 부팅**이며 스냅샷의 RAM·CPU 실행 상태를 복원하지 않는다. 새 VM에는 대상 LAN의 새 IP를 예약한다. `boot`와 `snapshot_template_id`는 함께 지정할 수 없다. CLI에서는 `remu vm start --name clone --source-node node-a --snapshot-template snap-... --lan app`을 사용한다. CUDA 실행 상태 복제 옵션은 다음 절에서 설명한다.

CUDA 전체 스냅샷의 경우 `snapshot_memory_clone: true`를 함께 지정하면 동일 소스 노드에서 RAM·CPU·CUDA 컨텍스트와 VRAM 상태를 새 VM으로 복원한다. 소스 스냅샷의 `cuda_memory_clone_available`이 참이어야 하며, LAN을 연결하거나 다른 노드를 대상으로 지정할 수 없다. `snapshot_memory_clone`을 생략한 기존 템플릿 요청은 디스크 콜드 부팅 동작을 유지한다. [CUDA 스냅샷 복제](cuda-proxy.md#cuda-스냅샷-복제)를 참고한다.

```http
POST /v1/vms HTTP/1.1
Authorization: Bearer <cluster-token>
Content-Type: application/json
X-Remu-Target-Node: node-b

{"name":"clone","source_node":"node-a",
 "snapshot_template_id":"snap-0123456789abcdef0123456789abcdef","lan":"app"}

HTTP/1.1 202 Accepted
Content-Type: application/json

{"id":"vm-0123456789abcdef0123456789abcdef","name":"clone",
 "state":"starting","can_snapshot":false,"node":"node-b",
 "cpus":2,"memory_mib":1024,"disk_bytes":4294967296,
 "network_stats":{"rx_bytes":0,"rx_packets":0,"tx_bytes":0,"tx_packets":0,"interfaces":[]}}
```

### GET /v1/vms/{vm}

VM ID 또는 고유한 이름으로 현재 상태를 조회한다. 이름이 모호하면 `409`를 반환한다.

```http
GET /v1/vms/vm-0123456789abcdef0123456789abcdef HTTP/1.1
Host: 127.0.0.1:8080
Authorization: Bearer <cluster-token>

HTTP/1.1 200 OK
Content-Type: application/json

{
  "id": "vm-0123456789abcdef0123456789abcdef",
  "name": "alpine",
  "state": "running",
  "can_snapshot": false,
  "node": "node-a",
  "cpus": 2,
  "memory_mib": 1024,
  "disk_bytes": 4294967296,
  "network_stats": {
    "rx_bytes": 0,
    "rx_packets": 0,
    "tx_bytes": 0,
    "tx_packets": 0,
    "interfaces": []
  }
}
```

예시 VM은 UEFI 부팅이므로 `can_snapshot`이 `false`다. 커널 직접 부팅 등 스냅샷 조건을 충족하면 `true`가 될 수 있다.

### GET /v1/vms/{vm}/delete-plan

삭제 권한으로 VM의 `vm_id`, 스냅샷 ID 목록 `snapshots`, 해당 VM과 목록의 버전 `snapshot_version`을 조회한다. 조회 중이거나 실패하면 스냅샷을 함께 삭제할 수 없다.

### DELETE /v1/vms/{vm}

종료된 VM의 클러스터 기록과 디스크·네트워크 할당을 삭제한다. VM을 먼저 중지해 `stopped` 또는 `failed` 상태가 된 뒤 요청한다. 실행 중이거나 노드에 연결할 수 없으면 삭제를 거부한다. 서비스 그룹 소속 VM과 고정 IP 포워딩이 남은 VM도 먼저 해당 자원을 정리해야 한다. 일반 VM 삭제가 끝나면 `204`를 반환한다. 기본적으로 디스크, ISO, 스냅샷을 보존한다. 자동 생성된 전용 파일 전송 폴더와 그 내용은 삭제된다.

관리형 루트 볼륨 삭제는 `delete_root_volume=true`, 스냅샷 전체 삭제는 `delete_snapshots=true&snapshot_version=<확인한 버전>`을 지정한다. 스냅샷 동시 삭제 시 버전이 없거나 일치하지 않으면 `409 snapshot_set_changed`로 거절한다. 목록을 다시 조회하고 사용자 확인을 거친다. 컨테이너 생성 작업이 관리하는 VM은 `202` 이후 정리 작업에서 자동 생성 자원을 처리한다. 작업의 `retained`에는 보존한 자원과 사유가 담긴다.

```http
DELETE /v1/vms/vm-0123456789abcdef0123456789abcdef HTTP/1.1
Host: 127.0.0.1:8080
Authorization: Bearer <cluster-token>

HTTP/1.1 204 No Content
```

### POST /v1/vms/{vm}/pause

실행 중인 VM의 일시 정지를 요청한다. 응답 직후 상태는 `pausing`이며, 완료 시 `paused`가 된다.

```http
POST /v1/vms/vm-0123456789abcdef0123456789abcdef/pause HTTP/1.1
Host: 127.0.0.1:8080
Authorization: Bearer <cluster-token>
Content-Type: application/json

{}

HTTP/1.1 202 Accepted
Content-Type: application/json

{
  "id": "vm-0123456789abcdef0123456789abcdef",
  "name": "alpine",
  "state": "pausing",
  "can_snapshot": false,
  "cpus": 2,
  "memory_mib": 1024,
  "disk_bytes": 4294967296,
  "network_stats": {"rx_bytes": 0, "rx_packets": 0, "tx_bytes": 0, "tx_packets": 0, "interfaces": []}
}
```

이 요청은 노드에 전달되므로 응답의 `node` 필드가 생략될 수 있다.

### POST /v1/vms/{vm}/resume

일시 정지된 VM의 재개를 요청한다. 응답 직후 상태는 `resuming`이며, 완료 시 `running`이 된다.

```http
POST /v1/vms/vm-0123456789abcdef0123456789abcdef/resume HTTP/1.1
Host: 127.0.0.1:8080
Authorization: Bearer <cluster-token>
Content-Type: application/json

{}

HTTP/1.1 202 Accepted
Content-Type: application/json

{
  "id": "vm-0123456789abcdef0123456789abcdef",
  "name": "alpine",
  "state": "resuming",
  "can_snapshot": false,
  "cpus": 2,
  "memory_mib": 1024,
  "disk_bytes": 4294967296,
  "network_stats": {"rx_bytes": 0, "rx_packets": 0, "tx_bytes": 0, "tx_packets": 0, "interfaces": []}
}
```

### POST /v1/vms/{vm}/stop

VM 종료를 요청하고 PostgreSQL의 원하는 상태를 `stopped`로 바꾼다. 응답의 VM 상태는 아직 `running`일 수 있다. `GET /v1/vms/{vm}`에서 `stopped`를 확인한다. 시작이 노드에서 확인되지 않은 VM의 종료 요청은 `409`를 반환할 수 있다.

```http
POST /v1/vms/vm-0123456789abcdef0123456789abcdef/stop HTTP/1.1
Host: 127.0.0.1:8080
Authorization: Bearer <cluster-token>
Content-Type: application/json

{}

HTTP/1.1 202 Accepted
Content-Type: application/json

{
  "id": "vm-0123456789abcdef0123456789abcdef",
  "name": "alpine",
  "state": "running",
  "can_snapshot": false,
  "node": "node-a",
  "cpus": 2,
  "memory_mib": 1024,
  "disk_bytes": 4294967296,
  "network_stats": {"rx_bytes": 0, "rx_packets": 0, "tx_bytes": 0, "tx_packets": 0, "interfaces": []}
}
```

### GET /v1/vms/{vm}/console

시리얼 콘솔의 현재 버퍼를 UTF-8 텍스트로 읽는다. `offset`은 이전 응답의 `X-Remu-Console-Offset` 값을 사용한다. 오래된 offset은 현재 버퍼의 시작으로 맞춰진다.

```http
GET /v1/vms/vm-0123456789abcdef0123456789abcdef/console?offset=0 HTTP/1.1
Host: 127.0.0.1:8080
Authorization: Bearer <cluster-token>

HTTP/1.1 200 OK
Content-Type: text/plain; charset=utf-8
X-Remu-Console-Offset: 42

Welcome to Alpine Linux
localhost:~#
```

### POST /v1/vms/{vm}/console

시리얼 입력을 바이트 그대로 전달한다. 본문 길이는 1~4096바이트이며, 명령을 실행하려면 끝에 CR 바이트(`\r`)를 붙인다. VM이 실행 중이어야 한다.

```http
POST /v1/vms/vm-0123456789abcdef0123456789abcdef/console HTTP/1.1
Host: 127.0.0.1:8080
Authorization: Bearer <cluster-token>
Content-Type: application/octet-stream

uname -a\r

HTTP/1.1 204 No Content
```

위의 `\r` 표기는 실제 요청에서 한 바이트의 carriage return으로 보낸다.

### GET /v1/vms/{vm}/screen

`boot.graphics`가 활성화된 실행 중 VM의 현재 화면을 PNG(`image/png`)로 반환한다. 게스트가 유효한 화면 모드를 설정하기 전에는 `204`를 반환한다. 응답은 저장하지 않도록 `Cache-Control: no-store`를 설정한다. 클러스터 API는 해당 VM의 소유 노드로 요청을 전달한다. VM 상태 응답의 `graphics`로 사용 가능 여부를 확인할 수 있다.

### GET /v1/vms/{vm}/console/ws

Bearer 토큰으로 인증하는 양방향 시리얼 콘솔 WebSocket이다. 출력은 새 바이트가 준비되는 대로 이진 메시지로 전송한다. 각 메시지는 실행 세션 ID(ASCII 16진수 32바이트), 출력의 시작 바이트 위치(u64 BE), 시리얼 출력 바이트 순서다. 첫 연결에는 현재 보존된 로그를 보내며, 출력이 비어 있으면 헤더만 보낸다. 재연결 시 마지막 세션 ID와 다음 바이트 위치를 `stream`, `offset`으로 보내 이어서 받는다. 세션이 바뀌거나 요청한 위치가 보존 범위를 벗어나면 응답의 시작 위치에서 다시 읽는다.

입력은 실행 중인 VM에 1–4096바이트의 이진 메시지로 보낸다. 관리 UI에서는 같은 출처의 로그인 세션으로 연결하며, 조회 전용 사용자는 출력만 볼 수 있다. CLI의 기존 HTTP 콘솔 API도 사용할 수 있다.

노드가 시리얼 WebSocket 경로를 제공하지 않으면 컨트롤러가 기존 HTTP 콘솔로 중계한다. 이 경우 노드 출력은 2초 간격으로 읽고 재연결 시 보존된 로그를 다시 표시한다.

### GET /v1/vms/{vm}/console/size, PUT /v1/vms/{vm}/console/size

`PUT` 본문에는 WebSocket에서 받은 `stream` ID와 시리얼 터미널의 `cols`, `rows`를 담는다. 열과 행은 양의 정수다. 실행 중인 VM의 소유 노드가 크기를 기록하고 `204`를 반환한다. 이전 실행 세션의 ID로 보낸 요청에는 `409`를 반환한다. `GET`은 현재 VM 실행 세션에 마지막으로 보고된 크기를 반환하며, 보고가 없으면 `null`을 반환한다. 관리 UI는 운영자 콘솔이 연결되거나 터미널 크기가 바뀔 때 이를 보고한다. 소유 노드는 게스트가 `fw_cfg`의 `opt/remu/console-size`에서 읽을 수 있도록 행과 열을 제공한다. Linux 게스트에서는 [시리얼 콘솔 도우미](../README.md#시리얼-콘솔-크기)를 실행해 이 값을 `ttyS0`에 적용한다.

### GET /v1/vms/{vm}/screen/ws

Bearer 토큰을 포함해 WebSocket으로 연결한다. 컨트롤러는 VM 소유 노드를 한 번 조회하고 해당 remud에 WebSocket을 연결한다. 연결 유지 중에는 화면·입력마다 인벤토리를 다시 조회하거나 HTTP 요청을 보내지 않는다. 화면을 보는 연결이 있을 때만 KVM 비디오 메모리 슬롯의 더티 페이지 기록을 켠다. 노드는 약 33ms 간격으로 화면 모드 변경 또는 보이는 VRAM 페이지의 쓰기를 확인한다. 둘 다 없으면 전체 프레임 캡처와 픽셀 비교를 건너뛴다. 프레임을 캡처하면 이전 프레임과 픽셀 행을 바이트 슬라이스로 비교한다. 바뀐 픽셀 행에서만 64픽셀 구간을 비교해 변경된 64×64 타일을 찾고, 변경 영역을 이진 `RSD1` 메시지로 전송한다. 같은 행의 연속된 변경 타일을 묶고, 다음 행의 변경 범위가 같으면 사각형을 아래로 확장한다. 첫 프레임이거나 해상도가 바뀌었거나 모든 타일이 바뀌었으면 전체 PNG를 보낸다. 종류 0은 전체 PNG, 종류 1은 변경 영역의 PNG 패치 배열이다. 브라우저에서 보내는 키보드·마우스 JSON 텍스트 메시지는 같은 WebSocket을 통해 노드에 전달된다. 메시지 형식은 아래 입력 API와 같다. 연결 종료 시 노드는 이 연결에서 눌린 키와 마우스 버튼을 해제한다. 화면이 아직 준비되지 않았으면 메시지를 보내지 않는다.

### POST /v1/vms/{vm}/screen/delta

기존 HTTP 클라이언트 호환 API로, 64×64 타일 단위로 화면 변화를 비교하고 WebSocket과 같은 방식으로 변경 영역을 묶는다. 클러스터 API가 요청과 응답을 소유 노드에 그대로 중계하므로 노드→컨트롤러→HTTP 클라이언트 구간에서도 변경분만 이동한다. 최초 요청에는 `RDR1` + 폭 0(u16 BE) + 높이 0(u16 BE) + 타일 수 0(u16 BE)을 보낸다. 이후 요청에는 이전 응답의 폭·높이·타일 수·타일 해시(u64 BE 배열)를 같은 `RDR1` 헤더 뒤에 보낸다. 해시는 서버가 발급하며 클라이언트가 계산할 필요가 없다. 요청 본문은 `application/octet-stream`이다.

변화가 있으면 응답 `application/octet-stream`은 `RDM1` + 현재 폭(u16 BE) + 높이(u16 BE) + 타일 수(u16 BE) + 타일 해시 배열(u64 BE) + 화면 패킷으로 구성된다. 화면 패킷은 관리 UI WebSocket의 `RSD1` 형식으로, 종류 0은 전체 PNG, 종류 1은 변경 영역의 PNG 패치 배열이다. 변경이 없거나 화면이 아직 준비되지 않았으면 `204`를 반환한다. 해시 목록은 요청 연결별로 클라이언트가 보관하므로 여러 화면 접속이 서로 간섭하지 않는다. 화면 크기가 바뀌면 전체 프레임을 보내 기준 화면을 다시 만든다.

### POST /v1/vms/{vm}/input

그래픽 VM에 키보드 또는 상대 좌표 마우스 입력을 전달한다. 키보드 코드는 브라우저 `KeyboardEvent.code` 형식이다. `down`은 누름·뗌 상태다. 마우스 `dx`와 `dy`는 이동량, `buttons`는 왼쪽 1·오른쪽 2·가운데 4 비트 조합이다. 성공하면 `204`를 반환한다. 실행 중인 그래픽 VM에서만 사용한다. 세로 휠의 정수 `steps`는 위쪽이 음수, 아래쪽이 양수이며 범위는 -128~127이다. 노드가 휠 입력을 지원하면 화면 WebSocket 응답에 `X-Remu-Screen-Wheel: 1` 헤더를 보낸다.

```json
{"type":"key","code":"Enter","down":true}
{"type":"key","code":"Enter","down":false}
{"type":"mouse","dx":12,"dy":-4,"buttons":1}
{"type":"wheel","steps":1}
```

그래픽 VM의 스냅샷에는 장치 레지스터와 비디오 RAM도 저장된다. BIOS 그래픽 부팅은 호스트에 `/usr/share/seabios/vgabios-bochs-display.bin`이 필요하다.

### POST /v1/vms/{vm}/snapshots

소유 노드에 스냅샷 생성을 요청한다. `type`은 `full` 또는 `incremental`이다. 생략하면 `full`이다. VM의 `can_snapshot`이 `false`이면 `409`를 반환한다.

직접 부팅하는 cloud-init VM도 스냅샷을 생성할 수 있다. 스냅샷을 콜드 부팅 템플릿으로 사용할 때는 기존 VM의 NoCloud 이미지를 연결하지 않는다.

```http
POST /v1/vms/vm-0123456789abcdef0123456789abcdef/snapshots HTTP/1.1
Host: 127.0.0.1:8080
Authorization: Bearer <cluster-token>
Content-Type: application/json

{"type":"full"}

HTTP/1.1 202 Accepted
Content-Type: application/json
Location: /v1/vms/vm-0123456789abcdef0123456789abcdef/snapshots/snap-0123456789abcdef0123456789abcdef

{
  "id": "snap-0123456789abcdef0123456789abcdef",
  "state": "saving",
  "type": "full",
  "parent": "",
  "pause_ms": 0,
  "error": ""
}
```

클러스터는 스냅샷 작업을 소유 노드에 전달한다. 완료한 스냅샷의 디스크를 새 VM의 부팅 템플릿으로 복사할 수 있다. RAM·CPU 실행 상태를 다른 노드에 복원하는 API는 제공하지 않는다.

### GET /v1/snapshots, GET /v1/snapshots/{id}

모든 준비된 노드에서 저장된 스냅샷과 진행 중·실패한 작업을 모아 조회한다. 노드가 연결되지 않으면 불완전한 목록을 반환하지 않고 `503`을 반환한다. 항목은 생성 시각 내림차순이다. 각 항목에는 기존 `Snapshot` 필드와 `vm_id`, `vm_name`, `node`, `created_at_unix_ms`, `stored_bytes`가 있다. `stored_bytes`는 파일이 실제 할당한 블록의 합계다.

새로 생성한 스냅샷의 소유 VM 정보는 스냅샷 디렉터리의 `catalog.json`에 저장되므로 remud 재시작 후에도 목록과 상세 조회가 가능하다. 이전 형식에 `catalog.json`이 없으면 `manifest.json`과 파일 형식에서 종류·부모를 읽는다. 이 경우 소유 VM 정보는 빈 문자열이다.

### DELETE /v1/snapshots/{id}

완료된 스냅샷의 저장 파일 또는 실패한 작업 기록을 삭제하고 `204`를 반환한다. 증분 스냅샷의 부모, 활성 VM의 현재 스냅샷, 저장 중인 작업, 서비스 그룹·자동 확장 그룹이 사용하는 스냅샷, 새 VM으로 복사 중인 스냅샷은 `409`로 거절한다. 삭제는 되돌릴 수 없다.

### GET /v1/vms/{vm}/snapshots/{id}/restore-check

복원 전에 부팅 파일, 스냅샷 소유 VM·노드, 장치 호환성, 디스크 크기 및 작업 권한을 검사한다. 실행 중이거나 일시 정지한 VM은 중지 권한도 필요하다. 성공 시 `vm_id`, 스냅샷 `id`, `node`, VM `state`, `needs_stop`, `disk_bytes`를 반환한다. VM 전원과 예약은 변경하지 않는다. 용량과 네트워크 예약은 실제 복원 시 확정한다.

관리 UI는 검사 성공 후에만 중지 여부를 확인하고, 중지 직전에 재검사한다. 실제 복원 요청은 기존과 같이 중지된 VM에서만 가능하며 서버는 조건을 다시 검사한다. 복원 거절 시 자동 재시작하지 않는다.

### GET /v1/vms/{vm}/snapshots/{id}

해당 VM의 스냅샷 작업 상태를 조회한다. `state`는 작업 중 `saving`, 완료 후 `complete`, 실패 시 `failed`로 바뀐다. 새 형식의 완료한 스냅샷은 remud 재시작 후에도 소유 VM ID로 조회할 수 있다.

```http
GET /v1/vms/vm-0123456789abcdef0123456789abcdef/snapshots/snap-0123456789abcdef0123456789abcdef HTTP/1.1
Host: 127.0.0.1:8080
Authorization: Bearer <cluster-token>

HTTP/1.1 200 OK
Content-Type: application/json

{
  "id": "snap-0123456789abcdef0123456789abcdef",
  "state": "complete",
  "type": "full",
  "parent": "",
  "pause_ms": 46,
  "error": "",
  "delta": {"memory_bytes": 134217728, "disk_bytes": 268435456}
}
```


### VM 로컬 파일 전송

VM 생성 요청 또는 중지된 VM의 설정에서 `boot.file_transfer=true` (VM 설정의 `share.file_transfer`)를 지정하면 별도 VirtIO-fs 장치를 준비한다. 이 장치를 지원하는 VM은 실행 중 `PUT /v1/vms/{vm}/transfer`에 `{"attached":true}` 또는 `{"attached":false}`를 전달하여 공유 폴더를 마운트하거나 언마운트할 수 있다. `GET /v1/vms/{vm}/transfer`는 요청 상태와 게스트 마운트 상태를 반환한다. 데이터는 해당 노드의 VM 전용 로컬 디렉터리에 저장하며 연결 해제, VM 중지 및 재시작 후에도 유지된다. VM을 영구 삭제하면 해당 전송 디렉터리와 파일을 자동으로 삭제한다. 파일 전송 중이면 전송이 끝난 뒤 삭제할 수 있다.

- `GET /v1/vms/{vm}/transfer/files?path=folder` — 폴더의 파일명, 유형, 크기, 8진수 모드, UID/GID 및 수정 시간 조회
- `POST /v1/vms/{vm}/transfer/files` — JSON `{"path":"folder"}`로 폴더 생성
- `PUT /v1/vms/{vm}/transfer/file?path=folder/file.bin` — 알려진 Content-Length의 바이너리 업로드 (기존 파일 덮어쓰기 금지)
- `GET /v1/vms/{vm}/transfer/file?path=folder/file.bin` — 파일 다운로드

게스트 마운트 경로는 `/mnt/remu-transfer`다. 컨테이너 이미지 VM은 부팅 시 마운트 도우미를 실행한다. 일반 Linux VM에서 cloud-init이 지원되면 설치 명령을 실행하며, 수동 설치는 VM의 파일 관리 화면에 표시된 명령을 사용할 수 있다. 구버전 실행 VM에 처음 장치를 추가할 때는 설정을 변경하고 다음 시작이 필요하다. 장치가 준비되면 VM 실행 중 연결 및 분리가 가능하며, 현재 이 장치를 사용하는 VM의 스냅샷은 지원하지 않는다.


## 클러스터 가상 라우터 API

가상 라우터는 NAT가 꺼진 기존 클러스터 LAN에 연결한다. `owner_node`는 필수이며 등록된 underlay 노드여야 한다. 컨트롤러는 라우터 설정을 PostgreSQL에 저장하고, 소유 노드에 상태 유지 라우터를 적용하며 다른 노드에는 게이트웨이 중계 설정을 적용한다. `gateway_owner`는 컨트롤러가 노드별로 결정한다. 노드별 적용은 비동기일 수 있으므로 `/nodes`에서 확인한다.

### POST /v1/routers

```http
POST /v1/routers HTTP/1.1
Authorization: Bearer <cluster-token>
Content-Type: application/json

{"name":"app-router","owner_node":"node-a",
 "interfaces":[{"lan":"app-a"},{"lan":"app-b"}],
 "rules":[{"from":"app-a","to":"app-b","protocol":"icmp","action":"allow"}]}

HTTP/1.1 201 Created
Content-Type: application/json

{"name":"app-router","owner_node":"node-a","gateway_owner":true,
 "interfaces":[
   {"lan":"app-a","cidr":"10.42.71.0/24","advertise_routes":true},
   {"lan":"app-b","cidr":"10.42.72.0/24","advertise_routes":true}],
 "rules":[{"from":"app-a","to":"app-b","protocol":"icmp","action":"allow"}]}
```

이름 중복은 `409`, 존재하지 않거나 NAT가 켜진 LAN과 잘못된 소유 노드는 `400`이다.

### GET /v1/routers 및 GET /v1/routers/{name}

```http
GET /v1/routers/app-router HTTP/1.1
Authorization: Bearer <cluster-token>

HTTP/1.1 200 OK
Content-Type: application/json

{"name":"app-router","owner_node":"node-a","gateway_owner":true,
 "interfaces":[
   {"lan":"app-a","cidr":"10.42.71.0/24","advertise_routes":true},
   {"lan":"app-b","cidr":"10.42.72.0/24","advertise_routes":true}],
 "rules":[{"from":"app-a","to":"app-b","protocol":"icmp","action":"allow"}]}
```

목록 API는 같은 객체의 배열을 반환한다. 없는 이름은 `404`다.

### GET /v1/routers/{name}/nodes

```http
GET /v1/routers/app-router/nodes HTTP/1.1
Authorization: Bearer <cluster-token>

HTTP/1.1 200 OK
Content-Type: application/json

[
  {"name":"node-a","applied_generation":1,"ready":true,"error":null},
  {"name":"node-b","applied_generation":1,"ready":true,"error":null}
]
```

`ready`는 저장된 세대가 노드의 현재 데몬 인스턴스에 적용됐고 노드 보고가 최신일 때만 `true`다. 적용 실패 원인은 `error`에 표시한다.

### PUT /v1/routers/{name}

```http
PUT /v1/routers/app-router HTTP/1.1
Authorization: Bearer <cluster-token>
Content-Type: application/json

{"name":"app-router","owner_node":"node-a",
 "interfaces":[{"lan":"app-a"},{"lan":"app-b"}],
 "rules":[
   {"from":"app-a","to":"app-b","protocol":"icmp","action":"allow"},
   {"from":"app-b","to":"app-a","protocol":"icmp","action":"allow"}]}

HTTP/1.1 200 OK
Content-Type: application/json

{"name":"app-router","owner_node":"node-a","gateway_owner":true,
 "interfaces":[
   {"lan":"app-a","cidr":"10.42.71.0/24","advertise_routes":true},
   {"lan":"app-b","cidr":"10.42.72.0/24","advertise_routes":true}],
 "rules":[
   {"from":"app-a","to":"app-b","protocol":"icmp","action":"allow"},
   {"from":"app-b","to":"app-a","protocol":"icmp","action":"allow"}]}
```

수정은 적용 세대를 올린다. 이름이 URL과 다르면 `400`, 없는 라우터는 `404`다.

### DELETE /v1/routers/{name}

```http
DELETE /v1/routers/app-router HTTP/1.1
Authorization: Bearer <cluster-token>

HTTP/1.1 202 Accepted
```

컨트롤러가 각 노드의 라우터를 제거한 뒤 DB 기록을 삭제한다. 없는 이름은 `404`다. CLI는 `remu router create --config router.json`, `remu router nodes app-router`, `remu router update --config router.json`, `remu router delete app-router`를 사용한다.

## 서비스 그룹 API

### OCI 이미지 서비스와 순차 배포

먼저 `kind: "raw"` 컨테이너 작업으로 준비한 버전 ID를 사용한다. `POST /v1/service-groups`에 아래 설정을 보내면 첫 리비전을 만든다. 이미지 버전은 `boot`, `snapshot_id`, `source_node`, `vm_ids`, `source_vm_id`와 함께 지정할 수 없다. 지원 범위는 amd64, 단일 오버레이 LAN, 콜드 부팅, HTTP GET 준비 확인을 사용하는 무상태 서비스다.

```json
{
  "name": "web", "lan": "app", "guest_port": 8080,
  "image_version_id": "img-2d26c883f1dc4d54a4a6b450bd3c036c",
  "cpus": 1, "memory_mib": 512,
  "readiness": {"type": "http_get", "port": 8080, "path": "/health"},
  "autoscale": {"min": 2, "max": 2}
}
```

그룹 상세에는 `active_revision`, `previous_revision`, `target_revision`과 진행 중인 `rollout_id`가 표시된다. 멤버의 `revision`으로 교체 진행 상황을 확인한다. 변경 요청은 32자리 16진수 `Idempotency-Key`와 그룹 상세에서 읽은 `policy_generation`을 `expected_generation`으로 전달한다. 같은 키와 본문의 재전송은 같은 배포 ID를 반환한다.

| 경로 | 동작 |
| --- | --- |
| `GET /v1/service-groups/{name}/revisions` | 버전별 digest, 준비 대수, 활성·직전·대상 여부를 조회한다. |
| `POST /v1/service-groups/{name}/rollouts` | `image_version_id`와 `expected_generation`을 지정한다. `202`와 `rollout_id`를 반환한다. |
| `GET /v1/service-groups/{name}/rollouts/{id}` | 단계, 준비 대수, 배수 대수, 오류와 단계 이력을 조회한다. |
| `POST /v1/service-groups/{name}/rollouts/{id}/retry` | 일시 정지된 작업을 새 정책 세대로 재개한다. |
| `POST /v1/service-groups/{name}/rollback` | 직전 `revision`으로 복구한다. 부분 실패 시 진행 중인 `rollout_id`와 출발 리비전을 지정한다. |

배포는 새 VM 한 대의 준비를 확인하고 수신기에 반영한 후 기존 VM 한 대의 연결을 종료한다. 신규 VM이 실패하면 작업을 일시 정지한다. 배포 중에는 수동 확장과 그룹 삭제를 제한한다. 기존 도메인과 포워딩 규칙은 계속 같은 그룹을 가리킨다.

관리형 콜드 부팅 템플릿 그룹은 HTTP 준비 확인에 실패한 VM을 수신 대상에서 제외한다. 기동 후 한 번도 준비되지 않은 VM에는 120초, 이미 준비됐던 VM에는 30초의 응답 대기 시간을 적용한다. 노드의 최신 상태가 확인되고 실패가 반복되면 VM을 정지하고 그룹 목표 대수에 맞춰 새 복제본을 기동한다. 준비 확인에 성공하면 실패 기록을 초기화한다. 그룹 상세의 `unready_seconds`와 `replacement_reason`에서 대기 시간과 교체 사유를 확인할 수 있다.

```sh
remu service-group create-image web --image-version-id IMAGE_VERSION_ID --lan app --guest-port 8080 --replicas 2
remu service-group revisions web
remu service-group rollout web NEW_IMAGE_VERSION_ID
remu service-group rollout-status web ROLLOUT_ID
remu service-group retry web ROLLOUT_ID
remu service-group rollback web 1
```

OCI 서비스는 같은 그룹의 실행 대수가 적은 노드부터 배치한다. 배치 가능한 다른 노드가 있으면 부팅 원본의 사본도 전송한다. 원본 노드의 관측이 15초 넘게 끊기면 해당 복제본을 수신 대상에서 제외하고, 남은 노드에서 원본 크기와 SHA-256을 확인한 뒤 새 ID와 IP를 할당한다. 이전 VM의 예약은 실제 종료 확인까지 유지한다. 따라서 장애 시에도 새 복제본을 위한 추가 쿼터와 노드 자원이 필요하다.

### CI에서 이미지 준비와 서비스 배포를 한 번에 요청하기

이미지 버전으로 만든 기존 서비스 그룹의 `policy_generation`을 조회한 뒤 `POST /v1/service-groups/{name}/deployments`에 아래 JSON을 보낸다. `Idempotency-Key`에는 CI 실행마다 32자리 16진수 키를 지정한다. 그룹 권한을 사용하는 경우 서비스 소유 그룹을 선택하고 이미지 준비 노드에 대한 생성 권한과 서비스 관리 권한을 확보한다.

```json
{
  "node": "node-a",
  "expected_generation": 7,
  "image": {
    "image": "registry.example.com/team/web:v2",
    "size_bytes": 4294967296,
    "env": {"APP_ENV": "production"}
  },
  "readiness": {"type": "http_get", "port": 8080, "path": "/health"}
}
```

요청에 `readiness`, `autostart`, `container_env`를 포함하면 새 리비전의 설정을 바꿀 수 있다. 생략한 항목은 현재 설정을 사용한다. 서버는 `202`와 `deployment_id`를 반환하고 이미지 digest 확정, RAW 가져오기, 부팅 원본 검증, 순차 교체를 차례로 실행한다. 같은 사용자가 같은 키와 본문을 다시 보내면 기존 배포를 반환한다. 같은 키를 다른 본문에 사용하면 `409`를 반환한다. 컨트롤러 재시작 후에는 저장된 이미지 버전과 순차 배포 ID를 사용해 이어간다.

- `GET /v1/service-groups/{name}/deployments/{id}`에서 `state`, `phase`, `error`, `image_version_id`를 확인한다. 순차 교체가 시작되면 `rollout_id`, `rollout`의 단계 이력과 대상 리비전의 현재 `members`를 함께 반환한다.
- `state`가 `complete`이면 배포가 끝났다. `failed`이면 `error`에서 실패 원인을 확인한다. `phase`가 `paused`이면 해당 `rollout_id`의 재시도 또는 롤백 API를 사용한다.
- `GET /v1/service-groups/{name}/deployments/{id}/logs/{vm_id}?offset=0`은 현재 대상 복제본의 두 번째 직렬 포트 로그를 반환한다. VM 사용 권한이 필요하다. 다음 조회에는 응답의 `X-Remu-Console-Offset` 값을 사용한다. 로그 보존 범위는 VM의 콘솔 버퍼와 같다.

```sh
remu service-group deploy web --file deployment.json --request-id 0123456789abcdef0123456789abcdef
remu service-group deployment-status web DEPLOYMENT_ID
remu service-group deployment-log web DEPLOYMENT_ID VM_ID
```

### 기존 VM 연결

`POST /v1/service-groups`에서 `vm_ids`로 기존 VM을 1~128대까지 지정한다. 각 VM의 기본 LAN은 그룹의 오버레이 LAN과 같아야 한다. 이미 다른 그룹이 생성하고 관리하는 리플리카는 선택할 수 없다. 실행 중이고 헬스체크를 통과한 VM만 인그레스와 TCP 포워딩의 전달 대상이 된다.

```json
{"name":"web-existing","lan":"app","guest_port":8080,
 "vm_ids":["vm-0123456789abcdef0123456789abcdef"],
 "readiness":{"type":"http_get","port":8080,"path":"/health"}}
```

기존 VM 그룹은 부팅 원본이나 자동 확장 정책 없이 구성한다. `PUT /v1/service-groups/{name}`에 전체 목록과 조회한 `policy_generation`을 `expected_generation`으로 보내 멤버와 헬스체크를 수정한다. 그룹에서 VM을 제외하거나 그룹을 삭제해도 VM의 상태와 소유권은 유지된다. VM을 삭제하려면 먼저 그룹에서 제외해야 한다. 그룹 권한이 활성화된 경우 해당 그룹에 LAN과 VM 사용 권한이 필요하다. 클러스터 관리자는 소유 그룹에 등록되지 않은 VM도 연결할 수 있다.

### 기존 VM 복제 및 0대까지 자동 축소

`source_vm_id`는 기존 VM 한 대를 복제 원본으로 지정한다. 원본은 리플리카 수에 포함되지 않으며 그룹이 원본을 정지하거나 삭제하지 않는다. 원본 VM의 기본 LAN과 서비스 LAN이 같아야 한다. 그룹 권한이 활성화되어 있으면 원본 VM의 관리 권한과 서비스 LAN의 사용 권한이 필요하다.

```json
{"name":"web-clones","lan":"app","guest_port":8080,
 "source_vm_id":"vm-0123456789abcdef0123456789abcdef",
 "live_snapshot":true,"readiness":{"type":"http_get","port":8080,"path":"/health"},
 "autoscale":{"min":0,"max":4,"connections_per_second":20,"scale_in_delay_secs":60,"request_timeout_secs":120}}
```

실행 상태 복제는 스냅샷을 지원하는 실행 중인 VM의 전체 스냅샷을 만들고 같은 노드에서 RAM·디스크 CoW 복제본을 시작한다. `live_snapshot:false`는 콜드 부팅을 사용한다. 정지된 VM의 부팅 파일은 아티팩트로 복사하며 실행 중인 VM의 쓰기 가능한 디스크는 전체 스냅샷에서 준비한다. 그룹이 삭제될 때 원본 VM이 아직 사용하는 스냅샷은 일반 VM 스냅샷으로 남는다.

최소 대수가 0이고 최대 대수가 양수이면 요청이 없는 동안 리플리카를 0대까지 줄이고 대기 요청이 들어오면 다시 확장한다. `PUT /v1/service-groups/{name}`으로 같은 원본과 복제 방식의 헬스체크와 확장 정책을 변경할 수 있다. `/scale`에 `{"replicas":0}`을 보내면 고정 0대로 전환하며, 다시 늘리거나 자동 확장을 설정할 때까지 새 요청으로 확장하지 않는다.

### 템플릿 기반 그룹

그룹 조정기는 TCP 연결 또는 HTTP GET 준비 확인 후 노드별 최근 연결·대기 연결·세션 수와 VM의 CPU·메모리 표본으로 목표 대수를 조정한다. 축소 후보는 `draining=true`로 표시해 새 연결을 막고 기존 연결이 끝나면 정지한다. `scale_in_delay_secs` 기본값은 120초다. 기본 스냅샷 원본은 RAM 상태를 복원하지 않고 디스크 템플릿으로 펼친 뒤 새 IP를 가진 VM으로 부팅한다. 소스 노드와 실행 노드가 다르면 필요한 부팅 파일을 SHA-256으로 확인한 뒤 전송하며, 실행 중인 쓰기 가능 RAW 디스크는 `409`로 거절한다.

### POST /v1/service-groups

```http
POST /v1/service-groups HTTP/1.1
Authorization: Bearer <cluster-token>
Content-Type: application/json

{"name":"web","lan":"app","source_node":"node-a","protocol":"tcp",
 "guest_port":80,"snapshot_id":"snap-0123456789abcdef0123456789abcdef",
 "autoscale":{"min":1,"max":2,"connections_per_second":20,
              "cpu_target_percent":65,"memory_target_percent":75,
              "request_timeout_secs":120,"scale_in_delay_secs":120}}

HTTP/1.1 201 Created
Content-Type: application/json

{"name":"web","lan":"app","source_node":"node-a","protocol":"tcp",
 "guest_port":80,"snapshot_id":"snap-0123456789abcdef0123456789abcdef",
 "boot":null,"readiness":{"type":"tcp_connect","port":80},
 "autoscale":{"min":1,"max":2,"connections_per_second":20,
              "cpu_target_percent":65,"memory_target_percent":75,
              "request_timeout_secs":120,"scale_in_delay_secs":120},
 "members":[],"error":null,"deleting":false}
```

`snapshot_id` 대신 완전한 `boot` 객체를 지정할 수 있다. 이름, LAN, 소스 노드, 부팅 원본과 정책을 검증한다. 원본 파일 복사 또는 VM 기동 오류는 이후 `error`에 기록된다.

### 실행 상태 CoW 복제

`live_snapshot: true`를 지정하면 소스 노드에서 최초 VM 한 대를 콜드 부팅한다. 준비 확인 성공 후 전체 스냅샷을 자동 생성하고 최초 VM을 같은 ID와 LAN 예약 주소로 정지·복원한다. 복원된 최초 VM이 다시 준비 확인을 통과하면 추가 멤버를 동일 스냅샷에서 복원한다. 모든 멤버는 같은 노드의 RAM 파일을 `MAP_PRIVATE`로 매핑하고 읽기 전용 스냅샷 디스크와 개별 임시 CoW 오버레이를 사용한다. 리플리카 수가 줄거나 VM이 교체되어도 자동 스냅샷을 유지한다. 그룹 삭제 시 마지막 멤버가 종료된 후 자동 스냅샷과 VM 자원을 삭제한다. 자동 스냅샷은 `system_managed: true`이고 별도 삭제·템플릿 사용이 제한된다.

이 모드는 최솟값 1 이상, 직접 커널 부팅, VirtIO 블록 디스크와 단일 VirtIO LAN을 요구한다. CUDA, GPU 패스스루, 공유 폴더, 파일 전송, CD-ROM, RBD 등의 실행 상태는 복제 대상에서 제외된다. 복제본은 게스트 내부의 스냅샷 IPv4 주소를 유지하고 LAN 경계에서 자체 예약 IP/MAC으로 변환한다. TCP/UDP와 IPv4 주소 기반 서비스가 지원되며 게스트 내 애플리케이션 식별자와 열린 세션 등은 캡처 시점의 상태를 이어받는다. 그룹 멤버의 변경 디스크는 VM 종료 시 회수되는 임시 서비스 저장소다.

```
{"name":"inference","lan":"app","source_node":"node-a","guest_port":8000,
 "snapshot_id":"snap-0123456789abcdef0123456789abcdef","live_snapshot":true,
 "readiness":{"type":"http_get","port":8000,"path":"/health"},
 "autoscale":{"min":1,"max":3,"cpu_target_percent":65}}
```

`readiness.type`의 기본값은 `tcp_connect`이며 `port`는 게스트 서비스 포트를 기본으로 사용한다. `http_get`은 지정 경로의 HTTP 2xx 응답을 요구한다. `snapshot_phase`는 `warming`, `capturing`, `stopping`, `restoring`, `ready` 순서로 바뀌며 `automatic_snapshot_id`로 공유 베이스를 확인할 수 있다. 멤버의 `cow_ram_private_bytes`, `cow_ram_pss_bytes`, `disk_allocated_bytes`는 실제 표본이 있을 때 제공한다. 자원 예약과 그룹 쿼터는 VM별 전체 설정 용량을 기준으로 검증한다.

CLI에서는 `remu service-group create inference --lan app --source-node node-a --guest-port 8000 --snapshot snap-... --live-snapshot --health-path /health --min 1 --max 3`을 사용한다.

### PUT /v1/service-groups/{name}/scale

먼저 서비스 그룹을 조회해 `policy_generation`을 읽는다. 이 값은 생성과 설정 변경 시마다 새로 발급된다. 변경 후에는 다시 조회한다. 그룹 전체 수정과 자동 복귀에는 `expected_generation`이 필요하다. 버전 충돌 시 `409 service_policy_changed`를 반환하므로 새 정책을 확인한 뒤 다시 요청한다.

| 요청 예시 | 동작 |
| --- | --- |
| `{"replicas":4,"expected_generation":7}` | 4대로 고정한다. 자동 정책 전체를 `saved_autoscale`에 보존한다. 고정 대수를 다시 바꿔도 보존한 정책은 유지된다. |
| `{"mode":"auto","expected_generation":9}` | 보존한 정책을 다시 적용한다. 보존된 정책이 없으면 409로 거절한다. |

두 요청 모두 승인 시 `202 Accepted`를 반환한다. 조정기는 현재 적용할 범위인 `autoscale`을 읽어 복제본을 생성하거나 연결을 배수한 뒤 축소한다. 직접 연결 그룹은 멤버를 편집해야 한다. VM 복제 그룹은 0~128대, 스냅샷·부팅 템플릿 그룹은 1~128대를 지원한다. 버전 없는 기존 `{"replicas":3}` 호출은 최신 자동 정책을 보존하며 수동 대수를 변경한다. 이 호환 호출은 동시 변경을 감지할 수 없으므로 새 클라이언트에는 버전을 지정한다.

CLI는 `remu service-group scale inference 4`와 `remu service-group resume-auto inference`를 사용한다. 자연어 관리에서는 ‘서비스 그룹 api1 리플리카 4대로 변경’과 ‘서비스 그룹 api1 자동 확장으로 복귀’를 확인 후 실행할 수 있다.

### GET /v1/service-groups 및 GET /v1/service-groups/{name}

```http
GET /v1/service-groups/web HTTP/1.1
Authorization: Bearer <cluster-token>

HTTP/1.1 200 OK
Content-Type: application/json

{"name":"web","lan":"app","source_node":"node-a","protocol":"tcp","policy_generation":7,
 "guest_port":80,"snapshot_id":"snap-0123456789abcdef0123456789abcdef",
 "boot":null,"readiness":{"type":"tcp_connect","port":80},
 "autoscale":{"min":1,"max":2,"connections_per_second":20,
              "cpu_target_percent":65,"memory_target_percent":75,
              "request_timeout_secs":120,"scale_in_delay_secs":120},
 "members":[{"vm_id":"vm-0123456789abcdef0123456789abcdef","node":"node-b",
             "state":"running","ready":true,"draining":false,"address":"10.42.20.2"}],
 "error":null,"deleting":false}
```

목록 경로는 이 객체들의 JSON 배열을 반환한다. `ready`는 설정된 게스트 헬스체크 결과다.

### DELETE /v1/service-groups/{name}

```http
DELETE /v1/service-groups/web HTTP/1.1
Authorization: Bearer <cluster-token>

HTTP/1.1 202 Accepted
```

멤버 또는 자동 스냅샷이 있으면 `deleting=true`로 바꾸고 멤버 VM 정지와 자원 정리 후 그룹을 삭제한다. 둘 다 없으면 즉시 `204 No Content`를 반환한다. 삭제 완료 후 조회는 `404`다.

### POST /v1/network-forwards

TCP 또는 UDP 외부 포트를 클러스터 전체에서 예약한다. UDP는 고정 LAN IP 대상만 지원하고, 서비스 그룹 대상은 TCP만 지원한다. 대상 LAN에는 NAT 게이트웨이가 준비되어 있어야 한다. 생성 직후 노드 리스너는 `ready=false`일 수 있으므로 상태를 조회해야 한다. 게이트웨이가 없거나 같은 UDP 게스트 `LAN/IP:PORT`를 이미 포워딩하면 `409`다.

```http
POST /v1/network-forwards HTTP/1.1
Authorization: Bearer <cluster-token>
Content-Type: application/json

{"name":"web","protocol":"tcp","external_port":8443,
 "target":{"type":"service_group","name":"web"}}

HTTP/1.1 201 Created
Content-Type: application/json

{"name":"web","protocol":"tcp","external_port":8443,
 "target":{"type":"service_group","name":"web"},
 "generation":1,"deleting":false,
 "nodes":[{"name":"node-a","applied_generation":0,"ready":false,
           "bind_ip":null,"targets":[],"error":null}]}
```

고정 IP 대상은 `"target":{"type":"lan_ip","lan":"app","ip":"10.42.20.2","port":80}`으로 지정한다. 외부 포트는 모든 노드에 동일하게 적용되며 기본 바인드 주소는 `0.0.0.0`이다.

### GET /v1/network-forwards 및 GET /v1/network-forwards/{name}

```http
GET /v1/network-forwards/web HTTP/1.1
Authorization: Bearer <cluster-token>

HTTP/1.1 200 OK
Content-Type: application/json

{"name":"web","protocol":"tcp","external_port":8443,
 "target":{"type":"service_group","name":"web"},
 "generation":1,"deleting":false,
 "nodes":[{"name":"node-a","applied_generation":1,"ready":true,
           "bind_ip":"0.0.0.0","targets":["10.42.20.2:80"],"error":null}]}
```

목록 경로는 이 객체들의 JSON 배열이다. `ready`는 해당 노드가 최신 세대의 포트 바인드를 완료했고 최근 상태 보고가 있는 경우에만 `true`다. 대상 VM이 정지해도 고정 IP 임대와 규칙은 유지된다.

### PUT /v1/network-forwards/{name}

같은 LAN 안에서 고정 IP 또는 서비스 그룹 대상을 바꾼다. 프로토콜·외부 포트·대상 LAN은 유지해야 한다. 기존 TCP 연결은 기존 대상에 남고 새 연결부터 갱신된 대상을 쓴다. 노드별 적용은 비동기이므로 `ready`를 다시 확인한다.

```http
PUT /v1/network-forwards/web HTTP/1.1
Authorization: Bearer <cluster-token>
Content-Type: application/json

{"name":"web","protocol":"tcp","external_port":8443,
 "target":{"type":"lan_ip","lan":"app","ip":"10.42.20.3","port":8080}}

HTTP/1.1 200 OK
Content-Type: application/json

{"name":"web","protocol":"tcp","external_port":8443,
 "target":{"type":"lan_ip","lan":"app","ip":"10.42.20.3","port":8080},
 "generation":2,"deleting":false,
 "nodes":[{"name":"node-a","applied_generation":1,"ready":false,
           "bind_ip":"0.0.0.0","targets":["10.42.20.2:80"],"error":null}]}
```

CLI는 `remu network forward update web --lan app --target 10.42.20.3:8080` 또는 `--service-group NAME`을 사용한다. LAN을 옮기려면 기존 규칙을 삭제한 뒤 새 LAN으로 생성한다.

### DELETE /v1/network-forwards/{name}

```http
DELETE /v1/network-forwards/web HTTP/1.1
Authorization: Bearer <cluster-token>

HTTP/1.1 202 Accepted
```

각 노드의 리스너를 제거한 뒤 규칙을 삭제한다. 삭제 완료 뒤 조회는 `404`다. UDP는 원본 클라이언트 IP를 보존하지만, 같은 클라이언트 `IP:PORT`가 여러 수신 노드를 통해 동일한 게스트로 접속하면 게스트에 보이는 출발지 포트는 달라질 수 있다.

## 노드 내부 API

노드 API에는 별도의 `<node-token>`을 사용한다. 이 엔드포인트는 컨트롤러의 노드 상태 수집과 배치 가능성 확인에 쓰인다.

### GET /v1/node/resources

노드 인스턴스 ID, 호스트 자원과 로컬 VM 목록을 반환한다. `memory_available_mib`는 호스트의 `MemAvailable`, `disk_free_bytes`는 스냅샷 디렉터리가 있는 파일시스템의 가용 공간이다.

```http
GET /v1/node/resources HTTP/1.1
Host: 127.0.0.1:8081
Authorization: Bearer <node-token>

HTTP/1.1 200 OK
Content-Type: application/json

{
  "instance": "0123456789abcdef0123456789abcdef",
  "total": {"cpus": 8, "memory_mib": 16384, "disk_bytes": 107374182400},
  "memory_available_mib": 12288,
  "disk_free_bytes": 53687091200,
  "guests": []
}
```

### POST /v1/node/networks/apply

컨트롤러가 노드 가입과 피어 변경 때 호출한다. 노드는 동일 세대를 반복 적용할 수 있으며 오래된 세대는 `409`로 거절한다. `local`은 노드에 실제 할당된 사설 IPv4 주소여야 한다. MTU는 물리 인터페이스 MTU에서 IPv4 VXLAN 오버헤드 50바이트를 뺀 값 이하여야 한다.

```http
POST /v1/node/networks/apply HTTP/1.1
Host: 127.0.0.1:8081
Authorization: Bearer <node-token>
Content-Type: application/json

{"cluster":"lab","name":"default","vni":1,"mtu":1450,"generation":3,
 "cidr":"10.42.0.0/24","nat_enabled":true,
 "local":"192.168.10.21","peers":["192.168.10.22"]}

HTTP/1.1 200 OK
Content-Type: application/json

{"generation":3,"peer_count":1,"bridge":"rm92f4b000001","vxlan":"rm92f4v000001","tap":"rm92f4t000001"}
```

장치 이름의 해시 부분은 클러스터 이름에 따라 달라진다. `remu network show default` 또는 `GET /v1/networks/default`에서 노드별 적용 오류를 확인한다.

### POST /v1/node/inspect

요청한 `Boot` 설정의 파일과 디스크 사용 가능 여부를 확인한다. 반환하는 `bytes`는 논리 디스크 크기이며, `reserve_bytes`는 배치 시 확보할 디스크 공간이다.

```http
POST /v1/node/inspect HTTP/1.1
Host: 127.0.0.1:8081
Authorization: Bearer <node-token>
Content-Type: application/json

{
  "disk": "/srv/remu/alpine.img",
  "disk_controller": "virtio-blk",
  "firmware": "uefi",
  "memory_mib": 1024,
  "cpus": 2,
  "no_network": true
}

HTTP/1.1 200 OK
Content-Type: application/json

{"bytes":4294967296,"reserve_bytes":3758096384}
```

새 디스크는 `create_disk_gib`을 지정하고 해당 경로가 아직 없을 때 검사한다. 디스크가 없는 부팅에서는 `{"bytes":0,"reserve_bytes":0}`을 반환한다. 부팅 파일이 없거나 디스크 경로를 사용할 수 없으면 `409`를 반환한다. 컨트롤러는 이 API의 결과와 노드 자원을 확인하고 VM을 배치한다.

### POST /v1/node/vms/{vm}/tcp-probe

그룹 조정기가 실행 중인 VM의 게스트 TCP 포트에 연결해 준비 상태를 확인한다.

```http
POST /v1/node/vms/vm-0123456789abcdef0123456789abcdef/tcp-probe HTTP/1.1
Authorization: Bearer <node-token>
Content-Type: application/json

{"port":80}

HTTP/1.1 200 OK
Content-Type: application/json

{"ready":true}
```

VM이 실행 중이지 않거나 연결에 실패하면 `409`다.

### POST /v1/node/artifacts/import 및 POST /v1/node/artifacts/snapshot-template

소스 노드의 파일을 불변 아티팩트로 가져온다. remu가 쓰기 잠금을 보유한 RAW 원본은 `409`다. 스냅샷 경로는 부모 델타를 펼쳐 디스크 템플릿을 만들고 새 VM 부팅 설정을 함께 반환한다.

```http
POST /v1/node/artifacts/import HTTP/1.1
Authorization: Bearer <node-token>
Content-Type: application/json

{"path":"/srv/remu/alpine.raw"}

HTTP/1.1 200 OK
Content-Type: application/json

{"sha256":"<64자리 SHA-256>","size":4294967296,
 "path":"/var/lib/remu/artifacts/<64자리 SHA-256>"}
```

```http
POST /v1/node/artifacts/snapshot-template HTTP/1.1
Authorization: Bearer <node-token>
Content-Type: application/json

{"snapshot_id":"snap-0123456789abcdef0123456789abcdef"}

HTTP/1.1 200 OK
Content-Type: application/json

{"boot":{"disk":"/var/lib/remu/artifacts/<64자리 SHA-256>",
         "disk_controller":"virtio-blk","create_disk_gib":0,"cdrom":"",
         "seed":"","order":"disk","firmware":"bios","bios":"",
         "kernel":"","initrd":"","append":"","fast_boot":true,
         "memory_mib":512,"cpus":1,"nic":"virtio-net","no_network":false,
         "free_page_reporting":false,"debug_firmware":false},
 "disk":{"sha256":"<64자리 SHA-256>","size":4294967296,
         "path":"/var/lib/remu/artifacts/<64자리 SHA-256>"}}
```

### GET /v1/node/artifacts/{hash}/status 및 GET /v1/node/artifacts/{hash}/chunks/{offset}

```http
GET /v1/node/artifacts/<64자리 SHA-256>/status HTTP/1.1
Authorization: Bearer <node-token>

HTTP/1.1 200 OK
Content-Type: application/json

{"sha256":"<64자리 SHA-256>","size":4294967296,
 "path":"/var/lib/remu/artifacts/<64자리 SHA-256>"}
```

완성된 아티팩트가 없으면 `404`다. `GET /v1/node/artifacts/{hash}/chunks/0`은 처음 최대 1 MiB를 `application/octet-stream`으로 반환한다. 다음 오프셋은 `1048576`이다. 범위를 벗어난 오프셋은 `400`이다.

### POST /v1/node/artifacts/{hash}/chunks/{offset} 및 POST /v1/node/artifacts/{hash}/finalize

대상 노드에 1 MiB 이하의 바이너리 청크를 순서대로 올리고 전체 크기와 SHA-256을 확인한 뒤 게시한다.

```http
POST /v1/node/artifacts/<64자리 SHA-256>/chunks/0 HTTP/1.1
Authorization: Bearer <node-token>
Content-Type: application/octet-stream
Content-Length: 1048576

<1048576바이트 청크>

HTTP/1.1 200 OK
Content-Type: application/json

{"offset":1048576}
```

```http
POST /v1/node/artifacts/<64자리 SHA-256>/finalize HTTP/1.1
Authorization: Bearer <node-token>
Content-Type: application/json

{"size":4294967296}

HTTP/1.1 200 OK
Content-Type: application/json

{"sha256":"<64자리 SHA-256>","size":4294967296,
 "path":"/var/lib/remu/artifacts/<64자리 SHA-256>"}
```

크기 또는 해시가 다르면 게시하지 않고 `409`를 반환한다.

노드의 로컬 `/v1/vms` 계열 API는 컨트롤러가 VM 실행과 콘솔·스냅샷 작업을 전달하는 데 사용한다. 클러스터 사용자는 위의 컨트롤러 주소로 같은 경로를 호출한다. 노드에 직접 요청하면 클러스터의 배치와 자원 예약 절차를 거치지 않는다.
## 인그레스

컨트롤러는 인그레스 규칙이 사용하는 TCP 포트를 `--ingress-bind` 주소에서 수신한다. 여러 도메인과 경로를 같은 포트에 등록할 수 있다. 포트 하나는 HTTP 또는 HTTPS 중 하나를 사용하며, HTTPS에서는 SNI로 도메인별 인증서를 선택한다. 같은 도메인과 포트의 여러 경로에는 동일한 인증서를 사용한다. 80/443 등 이미 사용 중이거나 권한이 필요한 포트의 바인드 오류는 규칙의 `error`에 표시된다.

경로는 세그먼트 단위로 매칭하며 가장 긴 접두사를 우선한다. `/api`는 `/api`와 `/api/v1`에 매칭된다. 프록시는 요청 경로와 쿼리를 그대로 전달하고 `X-Forwarded-For`, `X-Forwarded-Host`, `X-Forwarded-Proto`, `X-Forwarded-Port`를 설정한다.

### 인그레스 규칙 API

- `GET /v1/ingresses`는 규칙 목록을 반환한다.
- `POST /v1/ingresses`는 규칙을 생성하고 `201`을 반환한다.
- `GET /v1/ingresses/{name}`, `PUT /v1/ingresses/{name}`, `DELETE /v1/ingresses/{name}`는 조회, 전체 설정 교체, 삭제에 사용한다. 삭제 응답은 `204`다.

다음 요청은 HTTPS로 수신하고 VM의 gRPC 포트에 HTTP/2 평문으로 연결한다.

```json
{
  "name": "orders",
  "domain": "api.example.com",
  "external_port": 443,
  "path": "/orders.OrderService",
  "certificate": "api-tls",
  "backend_protocol": "grpc",
  "target": {"type": "vm", "id": "vm-0123456789abcdef0123456789abcdef", "port": 50051}
}
```

대상을 서비스 그룹으로 지정하려면 `"target": {"type": "service_group", "name": "orders"}`를 사용한다. VM 대상은 기본 LAN 인터페이스를 사용한다. 서비스 그룹은 `guest_port`를 사용하고, 요청을 준비된 멤버에 분산한다. 준비된 멤버가 없으면 그룹의 `request_timeout_secs`까지 기다린다. 인그레스 요청과 활성 연결은 서비스 그룹 자동 확장에 반영된다.

자동 확장 그룹에 준비된 멤버가 없으면 첫 대기 요청이 즉시 기동을 요청한다. 같은 노드에 저장된 해시 기반 부팅 파일은 재사용한다. 새 리플리카가 헬스체크를 통과하면 PostgreSQL 알림으로 각 컨트롤러가 인그레스 경로를 갱신한다. 주기적인 조정은 늦게 부팅하는 VM과 알림 누락을 처리한다.

응답은 설정에 `listen`, `bound`, `ready_backends`, `error`를 추가한다. `bound`는 현재 응답한 컨트롤러의 수신 상태다. DNS나 로드 밸런서는 트래픽을 받을 컨트롤러로 향해야 한다. 노드 API 앞에 프록시를 두었다면 HTTP/1.1의 `Upgrade: remu-tcp` 연결을 전달하도록 구성한다.

| `backend_protocol` | 연결 |
| --- | --- |
| `http` | HTTP/1.1 |
| `https` | TLS를 사용하는 HTTP/1.1 또는 HTTP/2 |
| `websocket` | HTTP/1.1 WebSocket |
| `websocket_tls` | TLS를 사용하는 HTTP/1.1 WebSocket |
| `grpc` | h2c, 사전 협의 방식 |
| `grpcs` | TLS와 ALPN `h2` |

클라이언트의 gRPC 요청은 HTTPS에선 ALPN `h2`, HTTP에선 h2c 사전 협의 방식을 사용한다. 백엔드 TLS는 기본적으로 수신 도메인을 검증한다. 백엔드 인증서의 이름이 다르면 `backend_tls_name`을, 사설 CA를 사용하면 `backend_ca_pem`을 지정한다. VM으로 가는 TCP 터널은 180초 동안 데이터가 오가지 않으면 종료된다.

### 인그레스 인증서 API

- `GET /v1/ingress-certificates`는 인증서 이름과 리프 인증서의 SHA-256 지문을 반환한다.
- `POST /v1/ingress-certificates`와 `PUT /v1/ingress-certificates/{name}`은 `name`, `certificate_pem`, `private_key_pem`을 받는다. 인증서 체인의 첫 항목은 리프 인증서다. 교체할 인증서는 연결된 모든 도메인을 포함해야 한다.
- `DELETE /v1/ingress-certificates/{name}`은 규칙에서 사용하지 않는 인증서를 삭제한다.

인증서와 개인 키는 클러스터 PostgreSQL에 저장된다. API 응답은 개인 키를 반환하지 않는다. 인증서를 교체하면 새 TLS 연결에 반영된다.
