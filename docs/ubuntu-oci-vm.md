# Ubuntu 24.04 OCI 이미지의 REmu UEFI 부팅

베이스 RAW에 커널, initramfs, 커널 인수를 담은 UKI를 두고 Ubuntu OCI 파일은 REmu 영구 오버레이에 설치한다. 이미지 원본은 Docker Hub의 `ubuntu:24.04` `linux/amd64` 매니페스트 `sha256:2cdbdced2e493da98397988c0b9d4da21e8d4e4294a9bda51ee17d2df95e246a`다. UKI에는 Ubuntu Noble의 `6.8.0-155-generic` 커널을 사용한다.

## `node-b` 배포 결과

2026-12-16에 `ubuntu-oci-24-04-uki` (`vm-d17cbd586b80a8ca56674a80925a911a`, `10.42.0.4`)를 부팅했다. 설치용 호스트 커널과 initramfs의 경로를 비운 상태에서 콜드 부팅해 UEFI 진입, Ubuntu 24.04, 커널 버전을 확인했다. ext4가 읽기 전용이고 게스트의 임시 파일이 콜드 부팅 후 사라지는 것도 확인했다. 기존 `ubuntu-oci-24-04` (`vm-9e1f273c7ec5b93b39c9050fbb85e24b`)는 계속 실행 중이다.

## 디스크와 파일 목록

| 위치 | 내용 | 실제 파일 목록 |
| --- | --- | --- |
| `ubuntu-oci-24-04-uki-base.raw`의 `/dev/vda1` | 64 MiB FAT32 ESP. `/EFI/BOOT/BOOTX64.EFI`에 UEFI 스텁, Linux 커널, 커널 인수, initramfs가 들어 있다. | [베이스·initramfs 파일 목록](ubuntu-oci-uki-base-files.txt) |
| 베이스의 `/dev/vda2` | ext4 루트 파티션. 초기 내용은 `/lost+found/`다. | [베이스·initramfs 파일 목록](ubuntu-oci-uki-base-files.txt) |
| `ubuntu-oci-24-04-uki-root.raw`가 제공하는 `/dev/vda2` | 원본 Ubuntu OCI 레이어를 풀어 놓은 ext4. 설치 전에 생성한 `/lost+found/`를 포함해 경로 3,444개다. | [Ubuntu 루트 파일 목록](ubuntu-oci-uki-root-files.txt) |

REmu는 오버레이와 베이스를 같은 2 GiB VirtIO 디스크로 제공한다. UEFI가 ESP의 기본 경로에서 UKI를 실행한다. UKI의 initramfs가 ext4를 읽기 전용으로 마운트하고, tmpfs에 쓰기를 받는 Linux OverlayFS를 만든다. BusyBox init은 initramfs에서 PID 1로 실행하며, DHCP 설정과 시리얼 연결을 준비한 뒤 Ubuntu에서 Bash를 실행한다. `/etc`의 런타임 설정과 셸에서 쓴 파일은 재부팅 시 사라진다.

설치용 VM은 두 번째 파티션에만 OCI 레이어를 푼다. 설치 뒤 병합 디스크를 내보내 GPT와 ESP가 베이스와 같은지, ext4 경로가 원본 OCI 목록과 일치하는지 검사한다. 설치는 한 번만 실행하며, 최종 VM의 부팅 설정에는 오버레이 디스크와 UEFI를 지정한다.

기존 직접 부팅 VM `ubuntu-oci-24-04`의 베이스와 오버레이 기록도 참고할 수 있다. [기존 베이스 목록](ubuntu-oci-base-files.txt) · [기존 Ubuntu 루트 목록](ubuntu-oci-root-files.txt)

## 생성 및 배포

대상 x86-64 Ubuntu 노드에서 Docker, `qemu-img`, `e2fsprogs`, `gdisk`, `sfdisk`, `cpio`, Python 3, Ubuntu 패키지 저장소 접근이 필요하다. 생성 스크립트는 커널, UKI 도구, BusyBox 패키지를 작업 디렉터리에서 풀어 사용한다. 컨트롤러에는 관리형 RAW QCOW2 가져오기·내보내기와 VM API가 필요하다. 아래 예시는 새 빌드 디렉터리와 새 VM 이름을 사용한다.

```bash
build=/var/lib/remu/ubuntu-oci-24-04-uki-rebuild
bash tools/prepare-ubuntu-oci.sh "$build"
python3 tools/deploy-ubuntu-oci.py "$build" \
  --node node-b --name ubuntu-oci-24-04-uki-rebuild \
  --api-url http://127.0.0.1:18080 \
  --token-file /var/lib/remu/controller-api.token
```

빌드 디렉터리의 `base.raw`는 원본이고, `base.qcow2`는 API 업로드용이다. 일회성 설치 파일은 `installer/`에 있으며, `uki-sections.txt`와 `build-info.txt`에는 UKI 구성과 체크섬을 기록한다. `KERNEL_RELEASE`로 Ubuntu 커널 패키지 버전을 선택할 수 있다. 배포 스크립트는 같은 이름의 VM 또는 RAW가 이미 있으면 중단한다.

```bash
remu --api-url http://127.0.0.1:18080 \
  --token-file /var/lib/remu/controller-api.token vm console ubuntu-oci-24-04-uki
```

## 직접 부팅, 메모리 통계, 스냅샷

새 VM을 직접 부팅하려면 배포 스크립트에 `--direct-boot`를 추가한다. 노드에 `mtools`의 `mcopy`, `binutils`의 `objcopy`, `cpio`가 필요하다. 스크립트는 베이스 ESP의 UKI에서 커널·initramfs와 인수를 읽어 REmu의 `<disk>.boot.json` 프로필을 만든다. 펌웨어 부팅을 선택하면 디스크의 UKI가 사용된다. 배포 스크립트는 VirtIO Balloon 메모리 통계와 빈 페이지 회수를 활성화한다.

이미 등록된 Ubuntu·Rocky 오버레이는 관리 UI에서 VM을 중지한 뒤 **부팅 방식 → 직접 부팅 준비**를 선택한다. REmu가 EFI 시스템 파티션의 `/EFI/BOOT/BOOTX64.EFI`를 읽어 프로필을 만들고, 다음 시작에 직접 부팅을 적용한다. 기존 프로필이 있으면 **프로필 다시 만들고 적용**이 표시된다. 초기 OCI 이미지의 UEFI 확인 코드는 호스트에 추출한 직접 부팅용 initramfs에서만 조정한다.

컴퓨팅 설정에서 **메모리 통계**를 활성화하고 재시작하면 VM 상세에서 게스트 메모리 사용량과 스냅샷 사용 가능 상태를 볼 수 있다. [VM 부팅·컴퓨팅 설정 API](cluster-api.md)

스냅샷으로 새 VM을 만들 때는 `remu vm start --snapshot-template`을 사용한다. 디스크가 새 관리형 RAW로 복사되고 새 VM이 콜드 부팅한다. UKI 런타임의 tmpfs는 새 부팅 때 만들어진다. [스냅샷 부팅 API](cluster-api.md)

`node-b`의 Ubuntu와 Rocky VM에 직접 부팅과 메모리 통계를 적용했다. 두 VM에서 게스트 메모리 사용량이 보고되는 것을 확인했고, 각각의 전체 스냅샷을 원본으로 임시 VM을 콜드 부팅했다.

| VM | 검증에 사용한 전체 스냅샷 |
| --- | --- |
| `ubuntu-oci-24-04-uki` | `snap-0badc79d469db89b577d1191e67426d3` |
| `rocky-oci-10-uki` | `snap-f4c36e352019a1674d984b4276c4531a` |
