# 빈 Ubuntu 노드에서 `container-base` 만들기

`container-base.raw`는 REmu가 Docker 이미지를 부팅 가능한 RAW 오버레이로 가져올 때 공유하는 베이스다. Ubuntu 커널과 컨테이너 초기화 프로그램은 베이스의 UKI에 들어간다. nginx 같은 애플리케이션의 루트 파일시스템과 실행 설정은 Docker 이미지마다 생성하는 오버레이에 들어간다. 아래 절차는 기존 이미지와 클러스터가 없는 x86-64 Ubuntu 24.04 호스트에서 시작한다.

이미 준비한 `container-base.raw` 또는 `container-base-arm64.raw`가 있다면 가져오기 노드의 `volumes` 디렉터리에 복사하면 된다. 아래 도구는 Ubuntu 원본을 처음 만들고 부팅을 검증하는 개발 환경에서 사용한다. `remu disk container-base`와 `remud`의 Docker 이미지 가져오기는 REmu에서 직접 처리한다.

## 1. 호스트 준비

Ubuntu의 `main`과 `universe` 패키지 저장소, Docker Hub에 접근할 수 있어야 한다. REmu 소스 빌드에는 Rust와 정적 링크를 지원하는 C 컴파일러가 필요하다. 빌드와 테스트는 저장소 루트에서 실행한다.

```bash
sudo apt-get update
sudo apt-get install -y build-essential cmake pkg-config git curl jq python3 \
  cpio binutils e2fsprogs gdisk util-linux mtools qemu-utils qemu-system-x86 \
  libseccomp-dev libcap-ng-dev libcephfs2 librados2 librbd1

rustc --version
docker info
test "$(uname -m)" = x86_64
test -r /dev/kvm && test -w /dev/kvm
```

Docker가 없는 새 Ubuntu 호스트에서는 `sudo apt-get install -y docker.io`로 설치하고, Docker 데몬에 접근할 수 있는 계정에서 빌드 스크립트를 실행한다. `/dev/kvm` 접근은 아래에서 `remud`를 실행할 계정으로 확인한다. 그룹 권한을 새로 부여했다면 다시 로그인한 뒤 확인한다. WSL2에서는 작업 디렉터리와 상태 디렉터리를 `$HOME` 아래 Linux 파일시스템에 둔다.

```bash
cargo build --release --locked
REMU="$PWD/target/release/remu"
REMUD="$PWD/target/release/remud"
WORK="$(mktemp -d "$HOME/remu-container-build.XXXXXXXX")"
STATE="$WORK/state"
VOLUMES="$STATE/volumes"
mkdir -p "$VOLUMES"
```

## 2. Ubuntu UKI 원본 생성

```bash
bash tools/prepare-ubuntu-oci.sh "$WORK/ubuntu-uki"
cat "$WORK/ubuntu-uki/build-info.txt"
```

스크립트에 넘기는 출력 디렉터리는 실행 전에 존재하지 않아야 한다. 스크립트는 Ubuntu 패키지에서 커널, BusyBox, UKI 도구를 꺼내고 커널에 필요한 VirtIO·ext4·시리얼 드라이버가 내장되어 있는지 확인한다. 2 GiB 희소 RAW에 GPT를 만들고, 첫 파티션인 64 MiB FAT32 ESP의 `/EFI/BOOT/BOOTX64.EFI`에 UKI를 넣는다. 두 번째 파티션에는 ext4를 만든다.

| 출력 | 용도 |
| --- | --- |
| `base.raw` | `container-base` 등록에 사용하는 원본 |
| `base.qcow2` | Ubuntu OCI 베이스를 별도로 API에 업로드할 때 쓰는 변환본 |
| `installer/` | 별도의 Ubuntu OCI VM 루트 파일시스템을 설치하는 데 쓰는 커널과 initramfs |
| `build-info.txt`, `kernel.config`, `uki-sections.txt` | 사용한 커널·원본 이미지, 체크섬, 커널 설정, UKI 섹션 기록 |

스크립트의 기본 커널은 `6.8.0-155-generic`이다. 패키지 저장소에서 기본 버전을 구할 수 없으면, 같은 ABI의 `linux-image-unsigned-*`와 `linux-modules-*`가 모두 있는 Noble 커널을 골라 `KERNEL_RELEASE=<버전> bash tools/prepare-ubuntu-oci.sh <새-출력-디렉터리>`로 실행한다. 스크립트는 별도 Ubuntu OCI 설치 파일도 함께 만들므로 Docker를 사용한다. 아래의 컨테이너 베이스 등록 단계에는 `base.raw`만 전달한다.

## 3. 최종 `container-base.raw` 등록

```bash
cp --sparse=always "$WORK/ubuntu-uki/base.raw" \
  "$VOLUMES/ubuntu-24.04-uki-base.raw"
chmod 0600 "$VOLUMES/ubuntu-24.04-uki-base.raw"
"$REMU" disk container-base "$VOLUMES"

BASE="$VOLUMES/container-base.raw"
sfdisk --json "$BASE"
(cd "$VOLUMES" && sha256sum container-base.raw) > "$WORK/container-base.sha256"
```

등록 명령은 Ubuntu RAW를 희소 복사하고, UKI의 initramfs를 컨테이너 런타임으로 교체한다. 새 initramfs에는 BusyBox, DHCP 설정, 콘솔 셸, OCI 워크로드 실행기가 들어간다. 내장 커널 인수에는 기본으로 `quiet`가 들어간다. 빌드가 성공하면 최종 RAW가 `volumes/container-base.raw`에 게시된다. 이미 해당 이름의 베이스가 있으면 등록 명령은 기존 파일을 사용한다. 새 결과물을 만들 때는 별도의 빈 볼륨 디렉터리에서 시작한다.

게시된 UKI에서 커널 명령줄과 initramfs를 확인할 수 있다.

```bash
CHECK="$WORK/check"
mkdir "$CHECK"
ESP_OFFSET=$(sfdisk --json "$BASE" | jq -er \
  '.partitiontable | .partitions[0].start * .sectorsize')
mcopy -i "${BASE}@@${ESP_OFFSET}" ::/EFI/BOOT/BOOTX64.EFI "$CHECK/BOOTX64.EFI"
objcopy --dump-section ".cmdline=$CHECK/cmdline" --dump-section ".initrd=$CHECK/initrd.gz" \
  "$CHECK/BOOTX64.EFI" "$CHECK/inspection-copy.efi"
tr -d '\000' < "$CHECK/cmdline"; printf '\n'
gzip -dc "$CHECK/initrd.gz" | cpio --quiet -it
```

기본 빌드의 `.cmdline`에는 `quiet`, `console=ttyS0,115200n8`, `rdinit=/init`이 있다. initramfs 목록에서는 `init`, `bin/remu-console`, `bin/remu-start`, `bin/remu-workload`, `etc/inittab`을 확인한다.

## 4. nginx 오버레이를 가져와 콜드 부팅

앞 단계와 같은 계정으로 PostgreSQL 연결 정보(`REMU_DATABASE_URL`)와 노드의 IPv4 언더레이 주소(`REMU_UNDERLAY_IP`)를 설정한 뒤 combined 데몬을 실행한다. 예제는 관리 API에 `21890`, HTTP 확인에 `21891`을 쓴다.

```bash
"$REMUD" --role combined --cluster container-smoke --node-name smoke-node --underlay-ip "$REMU_UNDERLAY_IP" --node-listen 127.0.0.1:21892 --snapshots "$STATE" --listen 127.0.0.1:21890 \
  > "$WORK/remud.log" 2>&1 &
REMUD_PID=$!
export REMU_API_URL=http://127.0.0.1:21890
export REMU_TOKEN_FILE="$STATE/api.token"
for attempt in {1..50}; do
  [[ -s "$REMU_TOKEN_FILE" ]] && break
  sleep 0.1
done
test -s "$REMU_TOKEN_FILE"
AUTH="Authorization: Bearer $(cat "$REMU_TOKEN_FILE")"

curl --fail-with-body -sS --max-time 600 -H "$AUTH" \
  --json '{"image":"nginx:alpine","size_bytes":4294967296}' \
  "$REMU_API_URL/v1/storage/raw/smoke-node/nginx-smoke/docker" > "$WORK/nginx.json"
jq '{name,path,overlay_base,size_bytes}' "$WORK/nginx.json"
NGINX_DISK=$(jq -er '.path' "$WORK/nginx.json")

"$REMU" network create smoke --cidr 10.42.30.0/24 --nat-gateway-node smoke-node

jq -n --arg disk "$NGINX_DISK" '{name:"nginx-smoke", network:"lan", lan:"smoke",
  boot:{disk:$disk, firmware:"uefi", disk_controller:"virtio-blk", nic:"virtio-net",
        cpus:1, memory_mib:512}}' |
  curl --fail-with-body -sS -H "$AUTH" --json @- "$REMU_API_URL/v1/vms" > "$WORK/vm.json"
VM=$(jq -er '.id' "$WORK/vm.json")
"$REMU" network forward create nginx-smoke --external-port 21891 --lan smoke --target "$(jq -er '.lan.address' "$WORK/vm.json"):80"
curl --fail -sS --retry 25 --retry-all-errors --retry-delay 1 --max-time 5 \
  -o "$WORK/nginx-index.html" -w '%{http_code}\n' http://127.0.0.1:21891/
```

`nginx.json`의 `overlay_base`는 `container-base`이고, HTTP 검증은 `200`을 반환해야 한다. 특정 nginx 버전까지 재현하려면 `nginx:alpine` 대신 검증할 `linux/amd64` 다이제스트를 지정한다.

```bash
"$REMU" vm console "$VM"
```

`remu-container` 프롬프트에서 `cat /proc/cmdline`을 실행해 `quiet`를 확인한다. 터미널 연결은 `Ctrl+]`로 닫는다. VM을 실행한 상태에서 워크로드 출력은 별도 포트로 읽는다.

```bash
curl --fail -sS -H "$AUTH" "$REMU_API_URL/v1/vms/$VM/console?port=1"
```

## 5. 부팅 실패 메시지 검증

테스트 상태 디렉터리에서 `container-base`의 **빈 오버레이**를 부팅한다. 루트 파티션에 앱과 필수 디렉터리가 없어 init이 실패하고, 기본 시리얼 포트에 `REMU_CONTAINER_BOOT_FAILED`를 남긴다. 이 검증용 VM의 디스크 쓰기는 `container-failure.raw`에 저장된다.

```bash
jq -n --arg disk "$VOLUMES/container-failure.raw" '{name:"container-failure", boot:{
  disk:$disk, overlay_base:"container-base", firmware:"uefi", disk_controller:"virtio-blk",
  no_network:true, cpus:1, memory_mib:512}}' |
  curl --fail-with-body -sS -H "$AUTH" --json @- "$REMU_API_URL/v1/vms" > "$WORK/failure.json"
FAILED_VM=$(jq -er '.id' "$WORK/failure.json")
for attempt in {1..30}; do
  curl --fail -sS -H "$AUTH" "$REMU_API_URL/v1/vms/$FAILED_VM/console" > "$WORK/failure.log"
  grep -q 'REMU_CONTAINER_BOOT_FAILED' "$WORK/failure.log" && break
  sleep 1
done
grep 'REMU_CONTAINER_BOOT_FAILED' "$WORK/failure.log"

"$REMU" vm stop "$VM"
kill -TERM "$REMUD_PID"
wait "$REMUD_PID"
```

## 클러스터의 기존 이미지와 새 노드에 적용

- **기존 노드**에서 새 버전의 `remud`로 컨테이너 VM을 콜드 부팅하면, REmu가 이전 UKI에서 커널 인수를 읽고 `quiet` 기본값을 적용한다. 이전 UKI의 인수를 보완해야 할 때는 해당 부팅에 직접 추출한 커널과 initramfs를 사용한다. RAM 스냅샷을 복원하면 저장 시점의 커널이 이어서 실행되므로 새 인수 검증에는 콜드 부팅을 사용한다.
- **새 노드**에서는 같은 절차로 생성한 베이스를 새 노드의 관리형 볼륨 디렉터리에 서비스 계정 소유로 등록하거나, 검증한 `container-base.raw`를 희소 파일로 복사하고 체크섬을 확인한다. 공용 베이스를 참조하는 기존 오버레이는 다른 빌드의 베이스로 교체하기 전에 별도로 이전한다.
- **클러스터에서 앱을 가져올 때**는 관리 API의 `POST /v1/storage/raw/{node}/{name}/docker`에 노드와 새 RAW 이름을 지정하고, VM을 생성할 때 같은 노드를 `X-Remu-Target-Node`로 선택한다. 단독 데몬의 API와 클러스터 관리 API는 각각 자신의 토큰을 사용한다. [클러스터 스토리지와 VM API](cluster-api.md)
