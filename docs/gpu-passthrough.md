# 물리 GPU 패스스루

REMu는 노드의 Linux PCI sysfs에서 디스플레이 및 3D 컨트롤러(PCI 클래스 `0x03`)를 감지합니다. 장치 주소, 제조사·장치 ID, 드라이버, IOMMU 그룹과 할당 가능 여부가 노드 API 및 관리 UI에 표시됩니다.

## 노드 준비

- VM을 실행하는 x86-64 Linux 호스트에서 하드웨어 IOMMU(Intel VT-d 또는 AMD-Vi)를 활성화합니다.
- VM 전용 GPU를 Linux `vfio-pci`에 바인딩합니다. 호스트가 사용 중인 GPU를 자동으로 분리하면 호스트 화면이나 작업이 중단될 수 있으므로 노드 관리자에게 드라이버 준비 권한을 둡니다. 같은 IOMMU 그룹의 다른 기능도 VFIO 그룹이 viable 상태가 되도록 준비합니다.
- `remud`에 `/dev/vfio/vfio`와 해당 `/dev/vfio/<그룹 번호>` 접근 권한을 부여합니다. 게스트 RAM은 DMA를 위해 고정되므로 서비스의 메모리 잠금 한도도 VM RAM에 맞게 설정합니다.
- GPU는 VFIO PCI reset과 MSI/MSI-X를 지원해야 합니다. IOMMU가 없는 VFIO 모드는 허용하지 않습니다.

노드 또는 GPU의 드라이버 준비 상태는 `remu node show <노드>`로 확인합니다. `gpu_devices[].available`이 `true`이면 선택할 수 있습니다. 실제 VFIO 초기화에 필요한 장치 기능은 VM 시작 시 확인합니다.

## VM에 할당

관리 UI에서 **VM 생성 → 네트워크와 배치**의 배치 노드를 선택하고 물리 GPU 목록에서 선택합니다. 기존 VM에는 VM을 종료한 후 **설정 → 그래픽 및 네트워크 → 물리 GPU 할당**에서 적용합니다. GPU는 다음 시작 시 연결됩니다.

CLI에서도 PCI 주소를 지정할 수 있습니다.

```sh
remu node show lab-a
remu vm start --name gpu-vm --node lab-a --gpu 0000:65:00.0 \
  --mem 8192 --cpus 4 /var/lib/remu/volumes/guest.raw
```

`--gpu`를 반복해서 최대 8개의 GPU를 할당할 수 있습니다. 주소는 노드에 종속되며 IOMMU 그룹 하나당 GPU 하나를 선택할 수 있습니다. 그룹은 VM 실행 중 독점적으로 유지되고 VM 종료 시 해제됩니다. 중지된 VM에 저장된 GPU 설정은 다음 시작에 유지됩니다. 다른 VM에서 사용 중이면 시작이 거부됩니다.

게스트 OS에 실제 GPU 제조사의 호환 드라이버를 설치하고 `lspci -nn`으로 장치를 확인합니다. NVIDIA GPU라면 게스트에서 `nvidia-smi`와 실제 CUDA 작업으로 확인할 수 있습니다. 내장 가상 디스플레이도 별도로 사용할 수 있습니다.

Docker 이미지 기반 VM 생성 대화상자에서도 노드별 GPU를 지정할 수 있습니다. Docker 이미지에 포함된 CUDA 사용자 공간 라이브러리는 VM 커널과 일치하는 GPU 커널 드라이버가 필요합니다. 일반 VM과 Docker 기반 VM 모두 CUDA 지원 PyTorch를 설치한 후 [GPU 연산 샘플](../tests/gpu_pytorch.py)을 게스트에서 실행해 CUDA 장치 인식과 행렬 곱 결과를 확인할 수 있습니다.

초기 지원 범위는 개별 PCI GPU의 전용 할당과 MSI/MSI-X 인터럽트입니다. 게스트 메모리 스냅샷·메모리 복원, 빈 페이지 회수, 서비스 그룹 자동 확장 및 실행 중 연결 변경은 지원하지 않습니다. GPU의 오디오 등 동반 PCI 기능, 레거시 VGA/INTx 및 PCIe 확장 구성 공간은 제공하지 않습니다. GPU 모델별 드라이버 동작은 실제 호스트에서 검증해야 합니다.

WSL2에서 Windows가 제공하는 `dxgkrnl` GPU-P 장치는 IOMMU 그룹이 없을 수 있습니다. node-b에서 감지한 GPU 장치 3개는 모두 이 상태였으며 VFIO 할당 요청이 거부되었습니다. WSL2를 유지하는 경우 [VirtIO DXG 프록시](gpu-p-wsl.md)를 사용해 Linux REMu 게스트에서 CUDA 연산을 실행할 수 있습니다.

## API

- `GET /v1/nodes` 및 `GET /v1/nodes/{name}`의 `gpu_devices` 배열은 장치 인벤토리입니다.
- `POST /v1/vms` 요청의 `boot.gpu_devices`는 PCI 주소 문자열 배열이며 `X-Remu-Target-Node` 헤더가 필요합니다.
- 중지된 VM의 `PUT /v1/vms/{id}/settings`에는 `hardware.gpu_devices` 배열을 사용합니다. 빈 배열로 기존 할당을 제거합니다.
- `POST /v1/container-jobs`의 `kind: "vm"` 요청에도 최상위 `gpu_devices` 배열을 지정할 수 있습니다.

## 구현과 라이선스

REMu가 Linux VFIO ioctl을 직접 사용하여 IOMMU에 게스트 RAM을 매핑하고, PCI 구성·BAR와 MSI/MSI-X를 처리하며 KVM에 인터럽트를 전달합니다. QEMU와 외부 가상화 CLI 또는 신규 Rust 크레이트가 필요하지 않습니다. 기존 `libc` 및 `kvm-ioctls`는 MIT/Apache-2.0 이중 라이선스이며 `kvm-bindings`는 Apache-2.0입니다. Linux VFIO UAPI 헤더의 라이선스 표기는 `GPL-2.0 WITH Linux-syscall-note`입니다. [Linux VFIO 문서](https://www.kernel.org/doc/html/v6.5/driver-api/vfio.html)와 [Linux UAPI 라이선스 규칙](https://www.kernel.org/doc/html/latest/process/license-rules.html)을 참고하세요.
