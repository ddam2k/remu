# node-b WSL2 DXG / CUDA Proxy 버전 2 성능 기준값

이 문서는 공유 메모리 최적화 이전 버전의 실측 기록이다. 최신 로컬 공유 메모리 방식의 결과는 [최적화 후 비교](cuda-proxy-local-optimized-20261221.md)를 참고한다.

## 시험 조건

- GPU NVIDIA GeForce RTX 4060 Laptop GPU (드라이버 610.91)
- WSL2 호스트 커널 6.6.87.2-microsoft-standard-WSL2, 게스트 Ubuntu 6.8.0-155-generic
- 동일한 REMu debug 빌드, VM 2 vCPU·2 GiB RAM, 동일 initramfs 및 VirtIO 모듈
- DXG와 CUDA Proxy를 한 번에 한 VM씩 실행하고 `DXG → CUDA → CUDA → DXG → DXG → CUDA` 순서로 각각 3회 측정
- CUDA Proxy는 로컬 Unix 소켓으로 GPU 서비스에 연결
- 게스트의 monotonic clock으로 전송 및 커널 실행 시간을 측정하고 GPU 연산과 전송 결과를 검증

모든 6회 시험이 성공했다. 아래 수치는 각 방식 3회 측정의 중앙값이다. 운영 remud와 분리된 임시 노드에서 검증했으며 GPU 클럭 및 Windows 백그라운드 작업을 고정하지 않았다.

## 메모리 전송 처리량

단위는 MiB/s이며 호스트↔GPU 전송은 일반 pageable 호스트 메모리를 사용했다. 각 전송 크기는 각각 500, 200, 32, 8회 반복했다. 마지막에 CUDA 컨텍스트 동기화를 수행했다.

| 크기 | HtoD DXG | HtoD CUDA Proxy | DtoH DXG | DtoH CUDA Proxy | DtoD DXG | DtoD CUDA Proxy |
|---:|---:|---:|---:|---:|---:|---:|
| 4 KiB | 17.3 | 17.6 | 16.5 | 15.4 | 19.0 | 18.7 |
| 256 KiB | 1,049 | 269 | 979 | 256 | 1,201 | 1,202 |
| 4 MiB | 3,333 | 596 | 3,106 | 495 | 17,968 | 15,577 |
| 16 MiB | 3,084 | 609 | 2,955 | 524 | 55,621 | 45,048 |

4 MiB 전송에서 DXG의 HtoD 처리량은 CUDA Proxy의 5.59배, DtoH는 6.27배였다. 16 MiB DtoD의 CUDA Proxy 처리량은 DXG의 약 81%였다.

## 커널 호출 지연 및 FP32 처리량

지연 시간은 1스레드 정수 증가 커널을 400회 호출한 결과다. 매번 동기화하는 시험과 400회 제출 후 한 번 동기화하는 시험을 구분했다. Packed buffer는 `cuLaunchKernel`의 `extra` 인자를 의미한다.

| 시험 | DXG | CUDA Proxy |
|---|---:|---:|
| 일반 커널 인자 / 매회 동기화 (µs/호출) | 214.5 | 851.6 |
| 일반 커널 인자 / 배치 제출 (µs/호출) | 206.2 | 680.6 |
| Packed buffer / 매회 동기화 (µs/호출) | 218.2 | 355.4 |
| Packed buffer / 배치 제출 (µs/호출) | 211.0 | 207.2 |
| FP32 FMA (TFLOP/s) | 5.025 | 5.122 |

FP32 FMA 시험은 1,024개 블록 × 256개 스레드에서 스레드당 FMA 2,048회를 수행하는 동일 PTX 커널을 30번 제출하는 방식이다. 연산량은 FMA당 2 FLOP로 계산하고 GPU 출력 전체를 CPU 기준값과 비교했다. DXG의 측정 범위는 4.257–5.645 TFLOP/s, CUDA Proxy는 4.921–5.323 TFLOP/s였다. 두 방식의 구간이 겹치며 실제 GPU 실행 처리량의 유의미한 우열은 이 데이터로 판단할 수 없다.

DXG의 일반 인자/매회 동기화 시험 중 한 번은 1,464 µs가 관측됐다. 이상치를 포함한 3회 측정값을 모두 원본 JSON에 기록했다.

## 결과 해석

- 대용량 호스트↔GPU 복사가 가장 큰 차이를 보였다. 현재 CUDA Proxy는 하나의 메시지에 최대 262,112바이트의 전송 데이터를 포함하고 각 메시지마다 동기적인 VirtIO/Unix 소켓 왕복과 버퍼 복사를 수행한다. 따라서 16 MiB 전송에는 65개 요청이 필요하다. DXG는 게스트 페이지 매핑과 네이티브 WSL CUDA 드라이버의 전송 경로를 사용한다.
- 일반 `kernelParams` 방식의 CUDA Proxy는 매번 함수 매개변수 오프셋과 크기를 조회한다. Packed buffer를 제출하면 이러한 부가 호출을 생략할 수 있다. 배치 제출의 packed buffer 결과는 DXG와 근접했다.
- GPU에 데이터와 커널을 유지하는 FP32 연산은 동일 GPU에서 실행되므로 현재 시험에서는 비슷한 처리량을 보였다.
- CUDA Proxy의 Unix 소켓을 원격 호스트로 전달할 경우 네트워크 왕복 시간과 대역폭에 따라 전송 및 호출 비용이 증가한다. 이번 수치는 로컬 연결에 대한 것이다. CUDA Driver API의 공통 부분집합을 시험했으며 PyTorch 등 전체 프레임워크 및 실제 Jetson Nano는 이 시험 대상에 포함하지 않았다.

## 재현

원본 측정값은 [JSON](cuda-proxy-compare-20261221.json)에 있다. [벤치마크 C 코드](cuda-proxy-compare.c)와 [VM 시험 러너](cuda-proxy-compare.py)를 사용한다. WSL GPU 드라이버 및 게스트 커널에 맞는 [DXG 런타임 아카이브](../docs/gpu-p-wsl.md)를 미리 준비한다.

```sh
python3 benchmarks/cuda-proxy-compare.py \
  --kernel /path/to/vmlinuz-6.8.0-155-generic \
  --headers /usr/src/linux-headers-6.8.0-155-generic \
  --busybox /path/to/static-busybox \
  --remud "$PWD/target/debug/remud" \
  --dxg-runtime /var/lib/remu/dxg-container-runtime/6.8.0-155-generic.cpio.gz \
  --output benchmarks/cuda-proxy-compare-20261221.json
```
