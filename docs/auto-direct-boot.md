# 설치 후 자동 직접 부팅 설계

## 목적

Linux VM은 첫 설치와 최초 정상 부팅에 UEFI를 사용한다. 게스트 OS가 정상 부팅을 완료한 뒤 실제 커널·initramfs·커널 인수를 remu에 등록하고, 다음 시작부터 직접 부팅을 우선 시도해 부팅 시간을 줄인다. 직접 부팅이 실패하면 저장된 UEFI 설정으로 같은 VM을 다시 시작한다. 설치 ISO로 부팅한 상태를 설치 완료로 간주하지 않는다.

현재 remu의 `fast_boot`은 RAW 디스크 옆 `DISK.boot.json`에서 `kernel`, `initrd`, `args`를 읽고 직접 부팅을 시도한다. 프로필 읽기 오류와 알려진 부팅 실패에는 UEFI로 재시도한다. `tools/prepare-fast-boot.sh`는 ext4 루트 파티션 하나를 읽는 수동 도구이므로 LVM, 별도 `/boot`, XFS, Btrfs를 포함한 일반 Linux 설치 전체의 자동 발견 수단으로 사용하지 않는다.

중지된 VM의 관리 화면에서는 단일 RAW와 영구 RAW 오버레이의 ext4 또는 XFS에서 GRUB 기본 부팅 항목을 읽기 전용으로 추출할 수 있다. Rocky Linux의 GRUB2 BLS 항목과 별도 XFS `/boot`를 지원한다. 이 방식은 관리자가 실행하며, 커널 또는 기본 부팅 항목이 바뀌면 다시 추출해야 한다. XFS 읽기에는 [MIT 라이선스의 lamxfs](../licenses/lamxfs-MIT.txt)를 사용한다.

## 공통 흐름

1. 게스트에 설치된 경량 에이전트가 첫 정상 부팅 완료 후 실행된다. systemd 배포판은 서비스, OpenRC 배포판은 서비스 스크립트를 사용한다. 에이전트가 설치되지 않은 VM은 계속 UEFI로 부팅한다.
2. 에이전트는 `uname -r`과 `/proc/cmdline`로 **이번에 성공적으로 실행된 커널**과 인수를 확인한다. `/boot`가 마운트된 뒤 대응하는 커널·initramfs 파일을 찾는다. 파일과 부팅 인수를 해시와 함께 노드에 업로드한다. 호스트가 디스크 파티션·LVM·파일시스템을 추측하지 않는다.
3. 노드는 VM별 인증 정보, 실행 중인 VM ID, 파일 크기·형식·해시, 커널과 initramfs의 버전 대응 관계를 검증한다. 완전한 쌍만 원자적으로 게시한다. ISO 설치 환경이나 부분 업로드는 프로필을 활성화하지 않는다.
4. 다음 시작에서 검증된 프로필을 사용한다. 프로필이 없거나 무효하면 UEFI를 사용한다. 직접 부팅 실패 시 기존 UEFI로 재시도하고 실패 이유를 VM 상태에 기록한다.
5. 에이전트는 `/boot`의 커널·initramfs 또는 기본 부팅 항목이 바뀌면 프로필을 무효화한다. 새 기본 커널이 아직 성공적으로 부팅되지 않았다면 다음 시작에 UEFI를 사용한다. 새 커널의 정상 부팅을 확인한 뒤 프로필을 갱신한다. 이전 커널에 영구 고정되지 않도록 한다.

에이전트 전송은 VM별 자격 증명으로 인증된 게스트→노드 연결을 사용한다. VM 네트워크가 없는 환경은 별도 게스트 통신 장치가 마련되기 전까지 자동 전환 대상에서 제외하고 UEFI를 유지한다. 게스트가 제공한 경로는 노드의 임의 파일 경로로 사용하지 않고, 업로드한 내용을 노드 관리 디렉터리에 저장한다. ISO 미디어 연결 여부와 원래 UEFI 부팅 설정은 자동으로 변경하지 않는다.

## 배포판별 파일 발견

| 배포판 | 실행 중 커널과 후보 파일 | 부팅 설정 변경 감지 |
| --- | --- | --- |
| Ubuntu | `uname -r`와 `/proc/cmdline`; `/boot/vmlinuz-VERSION`, `/boot/initrd.img-VERSION` 및 `/boot`의 실제 마운트 확인 | GRUB 기본 항목과 `/boot` 커널·initrd 변경 |
| Rocky Linux | 실행 중 버전, `/boot/vmlinuz-VERSION`, `/boot/initramfs-VERSION.img`; BLS/grubby 기본 항목 확인 | BLS 기본 항목·dracut initramfs 변경 |
| Alpine Linux | 실행 중 버전과 `/boot/vmlinuz-*`, `/boot/initramfs-*` 쌍; OpenRC 서비스 지원 | 부트로더 기본 항목·mkinitfs 결과 변경 |

파일 이름은 **후보 탐색**에만 사용한다. 후보가 여러 개이거나 실행 중 버전과 매칭되지 않으면 프로필을 만들지 않는다. LVM, 암호화된 루트, 별도 `/boot`, XFS·Btrfs 등은 게스트가 성공적으로 부팅한 `/proc/cmdline`과 실제 파일을 제공할 수 있을 때만 대상이다. [Ubuntu 부팅 구성](https://ubuntu.com/os/docs/latest/explanation/system-management/boot-process/about-grub2/), [Rocky 부팅 흐름](https://docs.rockylinux.org/latest/books/admin_guide/10-boot/), [RHEL의 BLS·grubby 설명](https://docs.redhat.com/en/documentation/red_hat_enterprise_linux/8/html-single/managing_monitoring_and_updating_the_kernel/index), [Alpine mkinitfs](https://github.com/alpinelinux/mkinitfs).

## 안전 조건과 관리 UI

- UI에는 `UEFI 사용 중`, `직접 부팅 준비됨`, `직접 부팅 중`, `UEFI로 복귀`, `프로필 갱신 필요` 상태와 마지막 실패 이유를 표시한다. 관리자가 자동 직접 부팅을 VM별로 끌 수 있게 한다.
- 커널·initramfs 업로드 완료 전, 설치 ISO 부팅 중, 기본 부팅 항목 변경 감지 중, 에이전트가 없는 경우에는 UEFI를 유지한다.
- 직접 부팅 성공은 게스트 에이전트의 정상 부팅 보고로 확인한다. 단순히 VM 프로세스가 `running`인 상태는 성공으로 판단하지 않는다.
- 프로필은 커널·initramfs를 노드에 복사해 보존한다. 커널 업데이트나 배포판 변경 시 기존 파일을 덮어쓰지 않고 새 버전을 검증한 뒤 교체한다.
- 직접 부팅으로 전환해도 RAM 스냅샷 조건은 별도다. 현행 `can_snapshot`은 실행 상태, RAW·VirtIO 블록/네트워크, ISO 미연결, 공유 폴더·RBD 미사용 등의 제약을 유지한다.

## 검증 순서

1. Ubuntu Desktop(ext4), Ubuntu Server(별도 `/boot`와 LVM), Rocky Linux(BLS·dracut·XFS/LVM), Alpine Linux(OpenRC·mkinitfs)에서 UEFI 첫 부팅과 프로필 수집을 확인한다.
2. 각 VM에서 직접 부팅과 실패 시 UEFI 복귀를 확인하고 두 방식의 부팅 완료 시간을 측정한다.
3. 커널 업데이트 후 새 기본 항목을 감지해 UEFI로 부팅하고, 새 프로필이 등록된 다음 직접 부팅으로 돌아오는지 확인한다.
4. ISO 설치 화면, 에이전트 미설치, 파일 불일치, 전송 중단, 암호화 부팅 실패에 대해 UEFI가 유지되는지 확인한다.

현재 운영 VM에 에이전트와 자동 전환 기능은 설치되지 않았다. 기존 VM의 디스크·부팅 설정은 이 설계만으로 변경하지 않는다.
