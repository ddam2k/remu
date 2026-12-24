# CUDA 프록시 개발 TODO

REMu CUDA 프록시의 PyTorch 호환성, 성능, GPU 자원 관리 및 VM 스냅샷 기능을 단계적으로 개선하기 위한 작업 목록이다. 현재 구현과 재현 방법은 [CUDA 프록시 문서](cuda-proxy.md), ARM64 환경은 [Jetson Nano 문서](jetson-nano-arm64.md)를 참고한다.

## 현재 검증 범위

기준 커밋 `4c47425`에서 아래 환경의 실제 GPU 연산을 검증했다.

| 항목 | 일반 PC (WSL2 KVM) | Jetson Nano (ARM64 KVM) |
| --- | --- | --- |
| GPU | RTX 4060 Laptop GPU | Tegra X1 (Maxwell) |
| CUDA / PyTorch | 13.2 / 2.14.0+cu132 | 10.2 / 1.10.0 |
| cuDNN / cuBLASLt | 9.24.0 / 13.4.0 | 8.2.1 / 10.2.3 |
| 표준 `torch.cuda` 및 FP32 GEMM | 통과 | 통과 |
| CNN·ResNet-18 학습, BatchNorm, cuDNN backend graph | 통과 | 통과 |
| Transformer encoder 기본 학습, cuBLASLt bias projection 학습 | 통과 | 통과 |
| cuBLASLt bias epilogue | 네이티브 실행 | in-place GEMM + GPU bias 커널 |

표준 ResNet-18은 11,689,512개 파라미터와 64×64 합성 이미지, Transformer는 2개 encoder 레이어와 4개 attention head로 SGD 학습 두 단계를 검증했다. Transformer의 현대 PyTorch 시험은 math SDPA backend를 사용했다. 두 환경에서 순전파, 손실, gradient 및 가중치를 CPU 참조값과 비교했다.

## P0 — 수치 정확도 및 PyTorch 모델 호환성

### 1. 혼합 정밀도 및 cuBLAS/cuBLASLt 연산 확대

- [ ] CUDA 10.2의 FP16 input/output, FP32 accumulation 및 scale 조합을 실제 하드웨어에서 검증하고 지원하는 조합의 ABI를 보완한다.
- [ ] CUDA 13의 FP16, BF16, TF32와 장치가 지원하는 저정밀도 matmul 경로 및 알고리즘 속성을 검증한다.
- [ ] cuBLASLt bias 호환 경로에 row-major layout, 서로 다른 leading dimension, strided batch, GPU scalar 모드 및 FP16 bias를 추가 검증·구현한다. CUDA 10.2의 현재 호환 범위는 단일 FP32 column-major C·D 및 transpose 없는 C다.
- [ ] 필요한 CUDA 버전의 ReLU/GELU + bias, auxiliary tensor 및 bias gradient epilogue를 구현한다. 호스트의 네이티브 지원 범위를 조회하고 호환 실행이 필요한 경우에만 GPU 커널을 구성한다.
- [ ] cuBLAS pointer-array batched GEMM 등 모델 실행 과정에서 발견되는 미지원 API를 추가한다.

완료 기준

- [ ] alpha/beta, in-place/out-of-place, 비정방 행렬, padding, transpose, batch stride, 사용자 스트림 및 알고리즘 선택의 조합을 검증한다.
- [ ] 지원하는 GPU에서 `torch.cuda.amp` 또는 해당 버전의 `torch.amp`를 사용하여 ResNet-18 및 Transformer의 forward/backward, GradScaler, optimizer 갱신을 검증한다.
- [ ] GPU 모델과 SDK별 지원 조합, 수치 허용오차 및 네이티브 기준 결과를 기록한다.

### 2. cuDNN 호환 범위 확대

- [ ] BatchNorm Ex의 BN + activation 및 BN + add + activation을 구현하고 reserve space 수명과 workspace 계약을 검증한다.
- [ ] Activation, pooling, softmax, tensor 연산과 convolution descriptor 속성 중 PyTorch 모델에서 요구하는 legacy API를 구현한다.
- [ ] cuDNN backend graph의 normalization·pointwise·reduction·pooling·attention 관련 디스크립터를 확장하고 variant pack과 workspace 처리 경로를 검증한다.
- [ ] 4096바이트를 초과하는 backend 속성 배열이 필요한 모델을 조사하고 RPC의 가변 길이 데이터 전송을 구현한다.

완료 기준

- [ ] cuDNN 8 및 9에서 CNN·표준 ResNet-18의 FP32 및 지원되는 혼합 정밀도 학습을 검증한다.
- [ ] 원소별 연산과 fused graph의 순전파·역전파를 네이티브 GPU 및 CPU 참조 결과와 비교한다.

### 3. Transformer와 생성형 모델 검증

- [ ] 기존 encoder 학습에 causal mask, padding mask, 다양한 sequence length, dropout 및 AdamW 경로를 추가한다.
- [ ] GPU가 지원하는 SDPA flash·memory-efficient backend 및 cuDNN attention을 검증하고 필요한 런타임·커널 API를 구현한다.
- [ ] Transformer decoder/GPT 계열 소형 모델의 embedding, multi-head attention, LayerNorm, GELU, loss 및 optimizer 갱신을 검증한다.
- [ ] Autoregressive 추론, KV cache 재사용, 입력 길이와 batch 크기 변화 및 CUDA 메모리 회수를 검증한다.

완료 기준

- [ ] 각 GPU에서 지원하는 PyTorch 버전으로 Transformer encoder와 decoder를 여러 학습 단계 실행하고 GPU 연산 경로, gradient, loss 및 optimizer state를 비교한다.
- [ ] 연속 추론에서 token별 logits, KV cache 상태와 반복 실행 시 VRAM 사용량을 검증한다.

## P1 — CUDA Runtime/Driver, 성능 및 운영 안정성

### 4. CUDA Graph 및 비동기 메모리 API

- [ ] CUDA Graph capture, instantiate, launch, update, destroy와 stream dependency를 VM별 워커 객체로 구현한다. cuDNN backend Graph API와 CUDA Runtime/Driver Graph API의 객체 수명을 각각 관리한다.
- [ ] 지원 SDK에서 `cudaMallocAsync`, `cudaFreeAsync`, memory pool 및 stream-ordered allocation을 구현한다.
- [ ] HostAlloc/HostRegister, pinned memory, 비동기 H2D/D2H 복사와 데이터 버퍼 수명을 보완한다. 네이티브 호스트 메모리 등록 결과에 따라 pinned 또는 pageable 경로를 선택한다.
- [ ] 최신 커널 launch attribute, `cuGetProcAddress` 심볼·버전별 동작 및 CUDA 10.2 packed parameter 처리를 보완한다.

완료 기준

- [ ] 최신 PyTorch에서 `torch.cuda.CUDAGraph`로 capture/replay, 별도 stream/event 의존성 및 오류 후 객체 해제를 검증한다.
- [ ] 지원하는 CUDA SDK에서 비동기 할당·해제와 복사의 완료 순서, 여러 스트림 간 일관성 및 오류 코드를 네이티브 실행과 비교한다.

### 5. 프록시 전송 및 실행 성능

- [ ] 현재 32 MiB 공유 데이터 버퍼, 64 KiB 제어 영역, 직렬 RPC 경로의 호출 지연과 복사 비용을 프로파일링한다.
- [ ] 여러 공유 버퍼를 활용한 전송 파이프라인, RPC batching 및 stream별 비동기 제출을 검토한다. 명령 순서와 완료 알림 및 중복 제출 방지 규칙을 유지한다.
- [ ] 디스크립터/heuristic 재사용, bias 호환 커널, 작은 GEMM 및 kernel launch 비용을 줄이고 CUDA Graph replay 경로를 최적화한다.
- [ ] Jetson의 공유 메모리 구조를 고려해 지원되는 호스트 메모리 등록 및 전송 최적화 경로를 실측한다.

완료 기준

- [ ] [기존 CUDA 벤치마크](../benchmarks/cuda-proxy-compare-20261221.md)의 방식으로 네이티브와 VM의 kernel launch 지연, H2D/D2H 대역폭, CUDA 동기화 시간 및 GEMM 처리량을 비교한다.
- [ ] ResNet-18 이미지/초, Transformer token/초, 단계 지연의 p50/p95 및 peak GPU 메모리를 동일 GPU·입력·정밀도에서 비교하고 최적화 전후 결과를 남긴다.

### 6. GPU 자원 관리와 세션 안정성

- [ ] CUDA 프록시 모드에서 VM별 GPU 메모리 사용량, 최대 사용량, 예약 정책 및 OOM 오류 전달을 구현한다. Jetson에서는 공유 시스템 메모리의 사용량도 고려한다.
- [ ] GPU 워커의 context, stream, event, module, 메모리 및 cuBLAS/cuDNN 객체 수명과 정리 경로를 점검한다.
- [ ] RPC 버전·payload 검증, 객체 식별자 범위, 오류 후 복구, 워커 비정상 종료 및 VM 강제 종료 시험을 확대한다.
- [ ] 여러 VM의 동시 학습과 GPU 자원 경합, 장시간 반복 실행에서 메모리 누수와 워커 잔류 여부를 검증한다.

완료 기준

- [ ] 최소 두 VM의 동시 연산에서 CUDA 컨텍스트와 데이터 격리, VM별 자원 제한, OOM 이후 정상 동작 및 종료 시 자원 회수를 확인한다.
- [ ] 부팅·종료·반복 학습·워커 종료 실패 경로를 자동 테스트하고 노드 API에 VM별 상태를 표시한다.

### 7. ABI 관리 및 CUDA VM 자동 구성

- [ ] CUDA 10.2 및 CUDA 13 계열의 지원 API 목록을 관리하고 SDK별 export symbol, `cuGetProcAddress`, 라이브러리 SONAME과 호환 프로토콜 버전을 빌드 시 검증한다.
- [ ] CUDA 11/12 계열 및 Jetson의 다른 JetPack 버전 지원 여부를 조사한 후 GPU/아키텍처별 호환 매트릭스를 확장한다.
- [ ] CUDA 프록시 모드의 컨테이너 이미지 기반 VM 생성에서 게스트 커널, DXG 모듈, Runtime/cuBLAS/cuBLASLt/cuDNN 라이브러리 구성과 호스트 SDK 확인을 자동화한다.
- [ ] GPU 모델, 사용 가능한 ABI, 지원 정밀도 및 선택된 프록시 모드를 노드 API·CLI·관리 UI에서 확인할 수 있게 한다.

완료 기준

- [ ] 호스트와 게스트의 CUDA ABI 불일치 시 구체적인 진단 결과를 제공한다.
- [ ] PC와 Jetson에서 준비한 컨테이너 이미지로 VM을 부팅하여 표준 `torch.cuda`, ResNet 및 Transformer를 재현한다.

## P2 — 스냅샷, 멀티 GPU 및 분산 학습

### 8. CUDA 전체 VM 스냅샷 범위 확대

- [ ] cuBLASLt descriptor, 알고리즘 및 preference, cuDNN legacy/backend graph 및 BatchNorm 객체의 생성·설정 상태를 스냅샷에 기록하고 복원한다.
- [ ] Driver API VMM 직접 할당, CUDA Graph, 비동기 memory pool 등 지원을 추가한 객체의 상태·주소·수명을 복원할 수 있도록 스냅샷 포맷을 확장한다.
- [ ] GPU 상태 형식의 버전, CUDA/cuDNN/cuBLASLt ABI 및 GPU 아키텍처의 호환 여부를 복원 전에 검증한다.
- [ ] Jetson ARM64에서 메모리 스냅샷과 GPU 주소 복원 가능성을 조사한다. 전체 복원이 가능한 GPU 주소 관리 방식과 워커 종료 없이 복원하는 VRAM 스냅샷을 각각 실기 검증한다.
- [ ] GPU 메모리 증분 스냅샷과 스냅샷 복제 시 전송량·소요 시간 개선 방안을 검증한다.

완료 기준

- [ ] ResNet 및 Transformer 학습 중 전체 스냅샷을 생성하고 원본 VM·워커를 종료한 후 복원 VM에서 학습을 재개한다. 다음 학습 단계의 loss, parameter, optimizer state 및 VRAM 주소를 검증한다.
- [ ] 스냅샷 호환성 오류 및 중간 복원 실패 시 GPU와 VM 자원을 회수하고, 호환 가능한 두 복제 VM 간 데이터 격리를 확인한다.

### 9. 멀티 GPU, CUDA IPC 및 NCCL

- [ ] VM 내 여러 GPU의 장치 열거, device ordinal 매핑, 장치별 primary context, stream/event 및 할당 관리 구조를 구현한다.
- [ ] CUDA IPC 메모리·이벤트와 peer access, P2P transfer의 지원 여부를 호스트별로 검증한다.
- [ ] 동일 노드 및 노드 간 분산 학습에 필요한 NCCL communicator, collective 통신과 프로세스 간 동기화 경로를 구현한다.
- [ ] GPU 공유 및 통신 핸들의 소유권, VM 간 접근 범위, 동시 VM 종료와 장애 시 cleanup을 정의한다.

완료 기준

- [ ] 멀티 GPU 지원 호스트에서 `torch.cuda.device_count`, 장치별 텐서 연산 및 GPU 간 전송을 검증한다.
- [ ] 두 개 이상의 GPU에서 `torch.distributed` DDP와 AllReduce를 사용한 모델 학습을 검증한다. Jetson Nano는 단일 GPU 기준의 연산·호환성 검증 장비로 유지하고 멀티 GPU/NCCL 시험에는 별도 지원 하드웨어를 사용한다.

## 공통 테스트 및 개발 순서

기존 VM 테스트 도구인 [test-vm.py](../tools/cuda-proxy/test-vm.py)를 확장하여 각 작업을 기능 단위로 검증한다.

| 회귀 테스트 | 테스트 옵션 또는 파일 |
| --- | --- |
| 기본 CUDA, 표준 PyTorch | `--require-native-pytorch --native-only --native-ops` |
| CNN 및 cuDNN 순전파/역전파 | `--cnn-training` |
| 표준 ResNet-18 및 cuDNN backend graph | `--standard-resnet-training` |
| Transformer 및 cuBLASLt bias | `--transformer-training` |
| 직접 cuBLASLt 검증 | [gpu_pytorch_blaslt.py](../tests/gpu_pytorch_blaslt.py) |
| 실행 중 GPU 메모리 스냅샷 | `--vram-snapshot` (지원 호스트) |
| 전체 VM CUDA 복원 및 복제 | `--cold-snapshot --cold-clones 2` (지원 호스트) |

- [ ] CUDA 10.2 및 CUDA 13 ABI로 `compat`·`cudnn` 빌드를 검증하고 기존 회귀 테스트를 두 GPU 환경에서 실행한다.
- [ ] 신규 API 및 모델 테스트에는 네이티브 GPU/CPU 수치 참조, 오류 코드 및 워커 로그를 포함한다. SDK나 GPU의 기능 차이는 지원 매트릭스와 테스트 결과에 기록한다.
- [ ] 모델 규모를 단계적으로 확대한다. ResNet-18은 224×224 입력과 다양한 batch 크기, Transformer는 sequence length와 레이어 수 증가를 검증하고 GPU 메모리 한계를 측정한다.
- [ ] 테스트 결과에 GPU·OS·CUDA·라이브러리 및 PyTorch 버전, 입력 크기, 데이터 타입, 학습 단계 수, 성공/실패·실행 시간·최대 메모리를 기록한다.

권장 진행 순서는 혼합 정밀도 및 cuBLASLt 확장 → cuDNN 및 Transformer 모델 확장 → Runtime CUDA Graph/비동기 전송 → 성능·운영 자원 관리 및 자동 구성 → GPU 스냅샷·멀티 GPU·NCCL이다. 구현, 테스트, 결과 문서는 기능별 커밋으로 관리한다.
