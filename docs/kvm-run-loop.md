# remu의 KVM 실행 루프

VM 한 대에 vCPU 하나(`--cpus 1`)를 두고, `remu vm start` 요청부터 게스트 실행과 정지까지 따라갑니다. `remu` CLI는 REST 요청을 보내고, 실행 노드의 `remud` 프로세스가 VM과 가상 장치를 관리합니다. 호스트 CPU가 게스트 명령을 직접 실행하며, COM1처럼 `remud`가 구현한 장치에 접근할 때는 KVM이 호출을 돌려줘 장치 동작을 처리하게 합니다.

## 1. VM과 vCPU 만들기

[서버의 `start_guest`와 `work`](../src/server.rs)는 VM마다 `remu-vm` 스레드를 띄웁니다. 이 VM 워커가 부팅 이미지와 RAM을 준비하고, RAM과 디스크·시리얼·네트워크 등 가상 장치를 담는 `Machine`을 만든 뒤 [`kvm::Vm::new`](../src/kvm.rs)를 호출합니다.

| 파일 디스크립터(fd) | 만드는 경로 | 용도 |
| --- | --- | --- |
| 시스템 fd | `Kvm::new()`가 `/dev/kvm`을 엽니다. | API 버전 12와 `KVM_CAP_IMMEDIATE_EXIT` 지원을 확인하고 `KVM_CREATE_VM`을 호출합니다. |
| VM fd | `create_vm()` | VM의 메모리 슬롯과 인터럽트 라우팅을 설정하고 `KVM_CREATE_VCPU`로 vCPU를 만듭니다. |
| vCPU fd | `create_vcpu(0)` | vCPU 0의 CPUID와 레지스터를 설정하고 `KVM_RUN`을 호출합니다. |

`kvm::ram`은 [`Memory`](../src/memory.rs)를 통해 호스트 프로세스에 RAM을 `mmap`합니다. `register_memory`는 `KVM_SET_USER_MEMORY_REGION`으로 각 게스트 물리 주소 범위에 대응하는 호스트 가상 주소와 길이를 KVM에 등록합니다. 게스트가 페이징을 켜면 게스트 페이지 테이블이 가상 주소를 게스트 물리 주소로 변환합니다. Intel EPT나 AMD NPT를 쓰는 호스트에서는 KVM이 관리하는 2단계 주소 변환을 거쳐 CPU가 실제 호스트 메모리에 접근합니다. [KVM 메모리 슬롯 API](https://docs.kernel.org/virt/kvm/api.html#kvm-set-user-memory-region) · [KVM x86 메모리 주소 변환](https://docs.kernel.org/virt/kvm/x86/mmu.html)

`kvm-ioctls`는 vCPU fd를 공유 매핑합니다. `run_cpu`는 `cpu.get_kvm_run()`으로 이 매핑의 `struct kvm_run`에 접근합니다. 이 구조체에는 복귀 이유인 `exit_reason`, I/O 데이터, 실행 중단에 쓰는 `immediate_exit`가 있습니다. 게스트 RAM은 별도의 메모리 슬롯에 있습니다. [KVM 실행 API](https://docs.kernel.org/virt/kvm/api.html#kvm-run) · [`kvm_run` 구조체](https://docs.kernel.org/virt/kvm/api.html#the-kvm-run-structure)

첫 `KVM_RUN`에서 펌웨어 부팅은 리셋 상태의 vCPU로 SeaBIOS 또는 OVMF를 실행합니다. 커널 직접 부팅은 [`boot::linux_with_nics`](../src/boot.rs)가 Linux 이미지와 부팅 매개변수를 RAM에 넣고, `direct`가 vCPU 0의 `RIP`를 커널 진입점으로, `RSI`를 부팅 매개변수 주소로 설정한 상태에서 시작합니다. 스냅샷 복원은 저장된 vCPU 레지스터와 인터럽트 컨트롤러 상태를 설정한 뒤 같은 루프에 들어갑니다. [KVM 초기화 코드](../src/kvm.rs)

## 2. 게스트를 실행하고 장치 접근을 처리하기

[`Vm::run`](../src/kvm.rs)은 vCPU 0을 위해 `remu-vcpu-0` 스레드를 띄웁니다. 이 스레드의 `run_cpu`가 vCPU fd에 동기 호출인 `KVM_RUN`을 반복합니다. Linux 스케줄러가 스레드를 실행할 호스트 논리 CPU를 선택합니다.

```mermaid
flowchart TD
    A["remu-vcpu-0 · KVM_RUN 호출"] --> B["KVM · VM entry"]
    B --> C["호스트 CPU · 게스트 명령 실행"]
    C --> D["VM exit · 하드웨어가 KVM에 제어를 돌려줌"]
    D -->|"커널에서 처리 가능"| B
    D -->|"remud 장치 처리가 필요"| E["KVM · kvm_run에 exit_reason과 I/O 정보를 기록하고 복귀"]
    E --> F["remu-vcpu-0 · Machine에서 처리하고 읽기 값을 기록"]
    F --> A
```

VM entry에서 KVM은 Intel VT-x 또는 AMD-V로 CPU를 게스트 실행 상태로 전환합니다. VM exit는 CPU가 게스트 실행을 멈추고 커널의 KVM으로 제어를 돌려주는 하드웨어 경계입니다. KVM은 RAM 매핑 보완 같은 처리를 끝내고 같은 호출 안에서 게스트 실행을 재개할 수 있습니다. `remud` 장치 처리가 필요한 경우에는 그림처럼 `KVM_RUN`이 사용자 공간으로 복귀합니다. [KVM x86 메모리 매핑](https://docs.kernel.org/virt/kvm/x86/mmu.html) · [KVM 실행 API](https://docs.kernel.org/virt/kvm/api.html#kvm-run)

| `KVM_RUN` 복귀 이유 | `run_cpu`의 처리 |
| --- | --- |
| `KVM_EXIT_IO` | x86 `IN`·`OUT`의 포트, 방향, 접근 폭, 반복 횟수와 데이터 위치를 읽어 `Machine::io`에 전달합니다. |
| `KVM_EXIT_MMIO` | 게스트 물리 주소로 접근한 장치 레지스터를 `Machine::mmio`에서 처리합니다. OVMF의 변수 플래시와 RTL8139의 MMIO 레지스터가 예입니다. |
| `KVM_EXIT_INTR`, `KVM_EXIT_IRQ_WINDOW_OPEN`, `KVM_EXIT_HLT` | 앞의 두 경우는 별도 장치 동작을 수행하지 않고, `HLT`로 복귀하면 호스트 스레드가 `yield_now()`를 호출합니다. |
| `KVM_EXIT_SYSTEM_EVENT`, `KVM_EXIT_SHUTDOWN` | 시스템 이벤트의 전원 끄기와 리셋을 VM 워커에 전달합니다. `KVM_EXIT_SHUTDOWN`은 트리플 폴트 오류로 처리합니다. |

포트 I/O와 MMIO 쓰기에서는 KVM이 공유 영역에 넣은 데이터를 장치 모델이 읽습니다. 읽기에서는 장치 모델의 응답을 같은 영역에 넣습니다. 두 경우 모두 다음 `KVM_RUN` 진입에서 KVM이 보류 중인 게스트 명령을 완료합니다. 예를 들어 `IN`의 응답을 게스트 레지스터에 반영하는 쪽은 KVM입니다. [KVM의 I/O 완료 규약](https://docs.kernel.org/virt/kvm/api.html#the-kvm-run-structure)

## 3. COM1 문자 한 바이트가 오가는 경로

1. 게스트가 COM1 송신 레지스터인 포트 `0x3f8`에 `OUT`으로 문자 `A`를 씁니다.
2. `KVM_RUN`이 `KVM_EXIT_IO`로 복귀하면 `run_cpu`가 `Machine::io(0x3f8, 1, 65, true)`를 호출합니다. UART 모델이 문자를 출력 버퍼에 넣고, 버퍼를 비울 시각을 잡아 VM 워커를 깨웁니다.
3. vCPU 스레드는 다음 `KVM_RUN`으로 게스트 실행을 이어갑니다. VM 워커는 출력 시각에 `ready_output`으로 버퍼를 읽어 서버의 시리얼 콘솔에 전달합니다. [COM1 장치 모델](../src/machine.rs) · [서버 콘솔 처리](../src/server.rs)

호스트에서 보낸 콘솔 입력은 VM 워커의 `tick` 콜백을 통해 `Machine::input`으로 들어갑니다. UART 모델에서 수신 인터럽트 조건이 충족되면 `update_irq`가 IRQ 4의 레벨 변경을 `KVM_IRQ_LINE`으로 알립니다. KVM 안의 PIC·I/O APIC와 로컬 APIC가 설정된 경로에 따라 인터럽트를 게스트에 전달합니다. 게스트 드라이버가 `IN`으로 수신 레지스터를 읽으면 `run_cpu`가 바이트를 `kvm_run`에 쓰고, 다음 `KVM_RUN`에서 KVM이 읽기를 완료합니다. [UART와 IRQ 구현](../src/machine.rs) · [KVM IRQ API](https://docs.kernel.org/virt/kvm/api.html#kvm-irq-line)

VM 워커는 `Machine::poll`로 블록 큐와 네트워크 등의 장치를 처리하고, `tick`으로 콘솔과 VM 관리 요청을 처리합니다. 장치 기한까지 `park_timeout`하거나 알림을 기다리고, vCPU나 서버 등에서 `unpark`로 깨울 수 있습니다. vCPU 스레드와 VM 워커는 같은 `Mutex<Machine>`을 사용해 장치 접근을 직렬화합니다. `KVM_RUN`은 이 락 바깥에서 호출되므로 게스트가 실행되는 동안에도 VM 워커가 장치를 처리할 수 있습니다. [VM 워커 루프](../src/kvm.rs) · [장치 처리와 대기 시간 계산](../src/machine.rs)

VirtIO-fs가 활성화된 경우에는 일부 큐 알림이 더 짧은 경로를 탑니다. `sync_ioevents`가 등록한 MMIO 알림 주소에 쓰면 KVM이 `ioeventfd`로 VirtIO-fs 백엔드에 직접 알립니다. 이 쓰기를 처리하기 위해 `KVM_EXIT_MMIO`가 사용자 공간의 `run_cpu`까지 돌아올 필요가 없습니다. [VirtIO-fs 큐 알림 구현](../src/virtiofs.rs) · [KVM ioeventfd API](https://docs.kernel.org/virt/kvm/api.html#kvm-ioeventfd)

## 4. 정지·일시정지·스냅샷에서 루프 멈추기

VM 워커는 게스트 전원 끄기·리셋, vCPU 결과, 서버의 정지·일시정지·스냅샷 요청 등을 감지하면 `active`를 내립니다. `Kick::interrupt`는 실행 중인 vCPU의 `immediate_exit`를 설정하고 스레드 ID로 `SIGURG`를 보내 진행 중인 `KVM_RUN`을 깨웁니다. `EINTR`나 `EAGAIN`으로 돌아온 vCPU 스레드는 루프 조건에서 `active`를 다시 확인합니다. `immediate_exit`는 마침 새 `KVM_RUN`에 진입하는 경우도 처리합니다.

장치 모델에서 처리한 포트 I/O나 MMIO가 KVM에서 완료되지 않은 채 남아 있으면(`pending`), `run_cpu`는 `immediate_exit=1`로 `KVM_RUN`을 한 번 더 호출합니다. KVM이 보류 중인 I/O를 완료하고 새 게스트 명령 실행 전에 복귀하므로, 이후 스냅샷은 중간에 걸친 I/O 없이 vCPU 상태를 읽을 수 있습니다. VM 워커는 vCPU 스레드가 모두 끝난 뒤 보류된 블록 요청을 처리하고 가상 시계를 멈춥니다. 일시정지 후 재개는 기존 VM에 다시 `Vm::run`을 호출하고, 정지는 디스크 쓰기와 펌웨어 변수 등 저장할 데이터를 반영한 뒤 해당 VM을 정리합니다. [실행 중단 및 상태 캡처](../src/kvm.rs) · [서버 생명주기](../src/server.rs) · [KVM의 `immediate_exit`와 I/O 완료 규약](https://docs.kernel.org/virt/kvm/api.html#the-kvm-run-structure)

같은 VM에 `--cpus 4`를 주면 VM fd·RAM·`Machine`·VM 워커는 한 세트이고, vCPU fd·`kvm_run` 매핑·`run_cpu` 스레드는 각각 네 개입니다.
