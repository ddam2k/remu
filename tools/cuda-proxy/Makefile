CC ?= cc
CFLAGS ?= -O2 -Wall -Wextra -Werror
CUDA_INCLUDE ?= /usr/local/cuda/include
CUDNN_INCLUDE ?= /usr/include
CUDNN_MAJOR := $(shell sed -nE 's/.*define CUDNN_MAJOR[[:space:]]+([89]).*/\1/p' $(CUDNN_INCLUDE)/cudnn_version.h 2>/dev/null | head -1)
CUDA_LEGACY := $(shell grep -qE 'define CUDA_VERSION[[:space:]]+10020' $(CUDA_INCLUDE)/cuda.h 2>/dev/null && echo 1)
ifeq ($(CUDA_LEGACY),1)
CUDA_RUNTIME_MAP := runtime_compat_102.map
else
CUDA_RUNTIME_MAP := runtime_compat.map
endif
.PHONY: all compat cudnn clean
all: remu-cuda-worker libcuda.so
remu-cuda-worker: service.c protocol.h driver.h compat_protocol.h
	$(CC) $(CFLAGS) -o $@ service.c -ldl
libcuda.so.1: client.c protocol.h driver.h compat_protocol.h snapshot.h
	$(CC) $(CFLAGS) -fPIC -shared -Wl,-soname,libcuda.so.1 -o $@ client.c -pthread
libcuda.so: libcuda.so.1
	ln -sf libcuda.so.1 libcuda.so
compat: all remu-cuda-worker-compat libcuda-compat.so.1 libremu-cuda-compat.so
remu-cuda-worker-compat: service.c compat_service.c compat_service.h blaslt_service.c blaslt_service.h blaslt_compat.h compat_protocol.h protocol.h driver.h
	$(CC) $(CFLAGS) -DREMU_CUDA_COMPAT -I$(CUDA_INCLUDE) -o $@ service.c compat_service.c blaslt_service.c -ldl
libcuda-compat.so.1: client.c driver_compat.c protocol.h driver.h compat_protocol.h snapshot.h
	$(CC) $(CFLAGS) -DREMU_CUDA_COMPAT -I$(CUDA_INCLUDE) -fPIC -shared -Wl,-soname,libcuda.so.1 -o $@ client.c driver_compat.c -pthread
libremu-cuda-compat.so: runtime_compat.c runtime_kernels.c legacy_params.c legacy_params.h blaslt_client.c blaslt_compat.h $(CUDA_RUNTIME_MAP) compat_protocol.h protocol.h libcuda-compat.so.1
	$(CC) $(CFLAGS) -I$(CUDA_INCLUDE) -fPIC -shared -Wl,--version-script=$(CUDA_RUNTIME_MAP) -Wl,-rpath,'$$ORIGIN' -o $@ runtime_compat.c runtime_kernels.c legacy_params.c blaslt_client.c -L. -l:libcuda-compat.so.1 -ldl -pthread
cudnn: compat remu-cuda-worker-cudnn libremu-cuda-cudnn-compat.so
remu-cuda-worker-cudnn: service.c compat_service.c cudnn_service.c cudnn_service.h cudnn_backend.h compat_service.h blaslt_service.c blaslt_service.h blaslt_compat.h compat_protocol.h protocol.h driver.h
	$(CC) $(CFLAGS) -Wno-deprecated-declarations -DREMU_CUDA_COMPAT -DREMU_CUDNN_COMPAT -I$(CUDA_INCLUDE) -I$(CUDNN_INCLUDE) -o $@ service.c compat_service.c cudnn_service.c blaslt_service.c -ldl
libremu-cuda-cudnn-compat.so: runtime_compat.c runtime_kernels.c legacy_params.c legacy_params.h cudnn_client.c cudnn_backend.h blaslt_client.c blaslt_compat.h $(CUDA_RUNTIME_MAP) cudnn_compat_$(CUDNN_MAJOR).map compat_protocol.h protocol.h libcuda-compat.so.1
	$(CC) $(CFLAGS) -Wno-deprecated-declarations -I$(CUDA_INCLUDE) -I$(CUDNN_INCLUDE) -fPIC -shared -Wl,--version-script=$(CUDA_RUNTIME_MAP) -Wl,--version-script=cudnn_compat_$(CUDNN_MAJOR).map -Wl,-rpath,'$$ORIGIN' -o $@ runtime_compat.c runtime_kernels.c legacy_params.c cudnn_client.c blaslt_client.c -L. -l:libcuda-compat.so.1 -ldl -pthread
clean:
	rm -f remu-cuda-worker remu-cuda-worker-compat remu-cuda-worker-cudnn remu-cuda-service libcuda.so.1 libcuda.so libcuda-compat.so.1 libremu-cuda-compat.so libremu-cuda-cudnn-compat.so
