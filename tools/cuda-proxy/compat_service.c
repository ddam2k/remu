/* Host-side public CUDA Runtime/cuBLAS ABI provider (built against SDK headers). */
#define _GNU_SOURCE
#include "compat_service.h"
#include "compat_protocol.h"
#include "blaslt_service.h"
#include <cuda.h>
#include <cuda_runtime_api.h>
#include <cublas_v2.h>
#if CUDA_VERSION < 11000
typedef cudaDataType cudaDataType_t;
#else
#include <cublasLt.h>
#endif
#include <dlfcn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#ifdef REMU_CUDNN_COMPAT
#include "cudnn_service.h"
#endif

#define MAX_OBJECTS 4096u
struct remu_compat_session {
    void *runtime, *blas, *driver;
    cudaStream_t streams[MAX_OBJECTS];
    cudaEvent_t events[MAX_OBJECTS];
    cublasHandle_t handles[MAX_OBJECTS];
    unsigned next_stream, next_event, next_handle;
#if CUDA_VERSION >= 11000
    CUmemGenericAllocationHandle memory_handles[MAX_OBJECTS];
    unsigned char memory_live[MAX_OBJECTS];
    unsigned next_memory;
#endif
    int used_virtual_memory;
    struct remu_blaslt_session *blaslt;
#ifdef REMU_CUDNN_COMPAT
    struct remu_cudnn_session *cudnn;
#endif
};

/* VMM mappings and allocation handles need their own checkpoint format.
 * Until implemented, refuse a legacy inventory for a context that used them. */
int remu_compat_snapshot_supported(const struct remu_compat_session *s)
{
    return !s || (!s->used_virtual_memory && remu_blaslt_snapshot_supported(s->blaslt)
#ifdef REMU_CUDNN_COMPAT
        && !s->cudnn
#endif
    );
}

/* Snapshot-capable allocations reserve an address independently of physical
 * VRAM. CUDA 10.x and other legacy providers retain the ordinary alloc path. */
int remu_compat_vmm_allocate(void *driver, int device, uint64_t requested, size_t bytes,
                             uint64_t *address, size_t *mapped)
{
#if CUDA_VERSION >= 11000
    __typeof__(&cuMemGetAllocationGranularity) granularity = dlsym(driver, "cuMemGetAllocationGranularity");
    __typeof__(&cuMemAddressReserve) reserve = dlsym(driver, "cuMemAddressReserve");
    __typeof__(&cuMemAddressFree) free_address = dlsym(driver, "cuMemAddressFree");
    __typeof__(&cuMemCreate) create = dlsym(driver, "cuMemCreate");
    __typeof__(&cuMemRelease) release = dlsym(driver, "cuMemRelease");
    __typeof__(&cuMemMap) map = dlsym(driver, "cuMemMap");
    __typeof__(&cuMemUnmap) unmap = dlsym(driver, "cuMemUnmap");
    __typeof__(&cuMemSetAccess) access = dlsym(driver, "cuMemSetAccess");
    if (!granularity || !reserve || !free_address || !create || !release || !map || !unmap || !access)
        return CUDA_ERROR_NOT_SUPPORTED;
    CUmemAllocationProp prop = {.type=CU_MEM_ALLOCATION_TYPE_PINNED,
        .location={.type=CU_MEM_LOCATION_TYPE_DEVICE,.id=device}};
    size_t alignment;
    CUresult rc = granularity(&alignment, &prop, CU_MEM_ALLOC_GRANULARITY_MINIMUM);
    if (rc) return rc;
    if (!bytes || !alignment || bytes > SIZE_MAX - (alignment - 1)) return CUDA_ERROR_INVALID_VALUE;
    size_t size = (bytes + alignment - 1) / alignment * alignment;
    CUdeviceptr pointer;
    rc = reserve(&pointer, size, 0, requested, 0);
    if (rc) return rc;
    if (requested && pointer != requested) { free_address(pointer, size); return CUDA_ERROR_INVALID_VALUE; }
    CUmemGenericAllocationHandle handle;
    rc = create(&handle, size, &prop, 0);
    if (rc) { free_address(pointer, size); return rc; }
    rc = map(pointer, size, 0, handle, 0);
    release(handle);
    if (rc) { free_address(pointer, size); return rc; }
    CUmemAccessDesc desc = {.location=prop.location,.flags=CU_MEM_ACCESS_FLAGS_PROT_READWRITE};
    rc = access(pointer, size, &desc, 1);
    if (rc) { unmap(pointer, size); free_address(pointer, size); return rc; }
    *address = pointer;
    *mapped = size;
    return CUDA_SUCCESS;
#else
    (void)driver; (void)device; (void)requested; (void)bytes; (void)address; (void)mapped;
    return CUDA_ERROR_NOT_SUPPORTED;
#endif
}

int remu_compat_vmm_free(void *driver, uint64_t address, size_t mapped)
{
#if CUDA_VERSION >= 11000
    __typeof__(&cuMemUnmap) unmap = dlsym(driver, "cuMemUnmap");
    __typeof__(&cuMemAddressFree) free_address = dlsym(driver, "cuMemAddressFree");
    if (!unmap || !free_address) return CUDA_ERROR_NOT_SUPPORTED;
    CUresult rc = unmap(address, mapped);
    return rc ? rc : free_address(address, mapped);
#else
    (void)driver; (void)address; (void)mapped;
    return CUDA_ERROR_NOT_SUPPORTED;
#endif
}

#define RUNTIME(name, ...) ({ __typeof__(&name) fn = dlsym(s->runtime, #name); \
    fn ? fn(__VA_ARGS__) : cudaErrorNotSupported; })
#define BLAS(name, ...) ({ __typeof__(&name) fn = dlsym(s->blas, #name); \
    fn ? fn(__VA_ARGS__) : CUBLAS_STATUS_NOT_SUPPORTED; })
#define DRIVER(name, ...) ({ __typeof__(&name) fn = dlsym(s->driver, #name); \
    fn ? fn(__VA_ARGS__) : CUDA_ERROR_NOT_SUPPORTED; })
#define RT(op, ...) do { call->result = RUNTIME(op, __VA_ARGS__); return 0; } while (0)
#define B(op, ...) do { call->result = BLAS(op, __VA_ARGS__); return 0; } while (0)
#define D(op, ...) do { call->result = DRIVER(op, __VA_ARGS__); return 0; } while (0)
#define ARG(i) call->arg[i]

static void *open_library(const char *variable)
{
    const char *path = getenv(variable);
    if (!path || !*path) { fprintf(stderr, "%s is required for CUDA compatibility\n", variable); return NULL; }
    void *library = dlopen(path, RTLD_NOW | RTLD_LOCAL);
    if (!library) fprintf(stderr, "%s: %s\n", variable, dlerror());
    return library;
}

static int stream_from_id(struct remu_compat_session *s, uint64_t id, cudaStream_t *out)
{
    if (id < 3) { *out = (cudaStream_t)(uintptr_t)id; return 1; }
    id -= 3;
    if (!s || id >= s->next_stream || !s->streams[id]) return 0;
    *out = s->streams[id];
    return 1;
}
int remu_compat_stream(struct remu_compat_session *s, uint64_t id, void **stream)
{
    cudaStream_t native;
    if (!stream_from_id(s,id,&native)) return 0;
    *stream = native;
    return 1;
}
static cudaEvent_t event_from_id(struct remu_compat_session *s, uint64_t id)
{
    return id && id <= s->next_event ? s->events[id - 1] : NULL;
}
static cublasHandle_t handle_from_id(struct remu_compat_session *s, uint64_t id)
{
    return id && id <= s->next_handle ? s->handles[id - 1] : NULL;
}
void *remu_compat_blas_handle(struct remu_compat_session *s,uint64_t id)
{ return handle_from_id(s,id); }

static int runtime_call(struct remu_compat_session *s, struct remu_compat_call *call, size_t payload, int has_context)
{
    int value, other;
    cudaStream_t stream;
    cudaEvent_t event, second;
    float elapsed;
    call->result = cudaErrorInvalidValue;
    switch (call->operation) {
    case RT_PROPERTIES:
        if (payload != sizeof(struct cudaDeviceProp)) return 0;
        RT(cudaGetDeviceProperties, (struct cudaDeviceProp *)call->payload, (int)ARG(0));
    case RT_VERSION:
        call->result = RUNTIME(cudaRuntimeGetVersion, &value);
        if (!call->result) ARG(0) = value;
        return 0;
    case RT_ATTRIBUTE:
        call->result = RUNTIME(cudaDeviceGetAttribute, &value, (enum cudaDeviceAttr)ARG(0), (int)ARG(1));
        if (!call->result) ARG(0) = value;
        return 0;
    case RT_PCI_ID:
        if (!payload || payload > 256) return 0;
        RT(cudaDeviceGetPCIBusId, (char *)call->payload, (int)payload, (int)ARG(0));
    case RT_PEER:
        call->result = RUNTIME(cudaDeviceCanAccessPeer, &value, (int)ARG(0), (int)ARG(1));
        if (!call->result) ARG(0) = value;
        return 0;
    }
    if (!has_context) { call->result = cudaErrorInvalidDevice; return 0; }
    switch (call->operation) {
    case RT_PRIORITY_RANGE:
        call->result = RUNTIME(cudaDeviceGetStreamPriorityRange, &value, &other);
        if (!call->result) { ARG(0) = (int64_t)value; ARG(1) = (int64_t)other; }
        return 0;
    case RT_STREAM_CREATE:
        if (s->next_stream == MAX_OBJECTS) { call->result = cudaErrorMemoryAllocation; return 0; }
        call->result = RUNTIME(cudaStreamCreateWithPriority, &stream, (unsigned)ARG(0), (int)ARG(1));
        if (!call->result) { s->streams[s->next_stream] = stream; ARG(0) = s->next_stream++ + 3; }
        return 0;
    case RT_STREAM_DESTROY:
        if (ARG(0) < 3 || !stream_from_id(s, ARG(0), &stream)) return 0;
        call->result = RUNTIME(cudaStreamDestroy, stream);
        if (!call->result) s->streams[ARG(0) - 3] = NULL;
        return 0;
    case RT_STREAM_SYNC:
    case RT_STREAM_QUERY:
    case RT_STREAM_FLAGS:
    case RT_STREAM_PRIORITY:
        if (!stream_from_id(s, ARG(0), &stream)) return 0;
        if (call->operation == RT_STREAM_SYNC) RT(cudaStreamSynchronize, stream);
        if (call->operation == RT_STREAM_QUERY) RT(cudaStreamQuery, stream);
        if (call->operation == RT_STREAM_FLAGS) {
            unsigned flags;
            call->result = RUNTIME(cudaStreamGetFlags, stream, &flags);
            if (!call->result) ARG(0) = flags;
        } else {
            call->result = RUNTIME(cudaStreamGetPriority, stream, &value);
            if (!call->result) ARG(0) = (int64_t)value;
        }
        return 0;
    case RT_STREAM_WAIT_EVENT:
        if (!stream_from_id(s, ARG(0), &stream) || !(event = event_from_id(s, ARG(1)))) return 0;
        RT(cudaStreamWaitEvent, stream, event, (unsigned)ARG(2));
    case RT_STREAM_CAPTURE_STATUS: {
        enum cudaStreamCaptureStatus status;
        if (!stream_from_id(s, ARG(0), &stream)) return 0;
        call->result = RUNTIME(cudaStreamIsCapturing, stream, &status);
        if (!call->result) ARG(0) = status;
        return 0;
    }
    case RT_EVENT_CREATE:
        if (s->next_event == MAX_OBJECTS) { call->result = cudaErrorMemoryAllocation; return 0; }
        call->result = RUNTIME(cudaEventCreateWithFlags, &event, (unsigned)ARG(0));
        if (!call->result) { s->events[s->next_event++] = event; ARG(0) = s->next_event; }
        return 0;
    case RT_EVENT_DESTROY:
        if (!(event = event_from_id(s, ARG(0)))) return 0;
        call->result = RUNTIME(cudaEventDestroy, event);
        if (!call->result) s->events[ARG(0) - 1] = NULL;
        return 0;
    case RT_EVENT_RECORD:
        if (!(event = event_from_id(s, ARG(0))) || !stream_from_id(s, ARG(1), &stream)) return 0;
        RT(cudaEventRecord, event, stream);
    case RT_EVENT_SYNC:
    case RT_EVENT_QUERY:
        if (!(event = event_from_id(s, ARG(0)))) return 0;
        if (call->operation == RT_EVENT_SYNC) RT(cudaEventSynchronize, event);
        RT(cudaEventQuery, event);
    case RT_EVENT_ELAPSED:
        event = event_from_id(s, ARG(0)); second = event_from_id(s, ARG(1));
        if (!event || !second || payload != sizeof(float)) return 0;
        call->result = RUNTIME(cudaEventElapsedTime, &elapsed, event, second);
        if (!call->result) memcpy(call->payload, &elapsed, sizeof(elapsed));
        return 0;
    case RT_D2D_ASYNC:
        if (!stream_from_id(s, ARG(3), &stream)) return 0;
        RT(cudaMemcpyAsync, (void *)(uintptr_t)ARG(0), (const void *)(uintptr_t)ARG(1),
            (size_t)ARG(2), cudaMemcpyDeviceToDevice, stream);
    case RT_MEMSET_ASYNC:
        if (!stream_from_id(s, ARG(3), &stream)) return 0;
        RT(cudaMemsetAsync, (void *)(uintptr_t)ARG(0), (int)ARG(1), (size_t)ARG(2), stream);
    case RT_POINTER_ATTRIBUTES: {
        if (payload != sizeof(struct cudaPointerAttributes)) return 0;
        struct cudaPointerAttributes attributes;
        call->result = RUNTIME(cudaPointerGetAttributes, &attributes, (void *)(uintptr_t)ARG(0));
        if (!call->result) {
            /* Only a device address may be returned to the guest. */
            attributes.hostPointer = NULL;
            memcpy(call->payload, &attributes, sizeof(attributes));
        }
        return 0;
    }
    default: call->result = cudaErrorNotSupported; return 0;
    }
}

static int blas_call(struct remu_compat_session *s, struct remu_compat_call *call, size_t payload, int has_context)
{
    cublasHandle_t handle;
    cudaStream_t stream;
    cublasMath_t math;
    cublasPointerMode_t mode;
    int version;
    call->result = CUBLAS_STATUS_INVALID_VALUE;
    if (call->operation == BLAS_LT_VERSION) {
#if CUDA_VERSION >= 11000
        __typeof__(&cublasLtGetVersion) fn = dlsym(s->blas, "cublasLtGetVersion");
        if (fn) { ARG(0) = fn(); call->result = CUBLAS_STATUS_SUCCESS; }
        else call->result = CUBLAS_STATUS_NOT_SUPPORTED;
#else
        call->result = CUBLAS_STATUS_NOT_SUPPORTED;
#endif
        return 0;
    }
    if (!has_context) { call->result = CUBLAS_STATUS_NOT_INITIALIZED; return 0; }
    if (call->operation == BLAS_CREATE) {
        if (s->next_handle == MAX_OBJECTS) { call->result = CUBLAS_STATUS_ALLOC_FAILED; return 0; }
        call->result = BLAS(cublasCreate_v2, &handle);
        if (!call->result) { s->handles[s->next_handle++] = handle; ARG(0) = s->next_handle; }
        return 0;
    }
    uint64_t id = ARG(0);
    if (!(handle = handle_from_id(s, id))) return 0;
    switch (call->operation) {
    case BLAS_DESTROY:
        call->result = BLAS(cublasDestroy_v2, handle);
        if (!call->result) s->handles[id - 1] = NULL;
        return 0;
    case BLAS_SET_STREAM:
        if (!stream_from_id(s, ARG(1), &stream)) return 0;
        B(cublasSetStream_v2, handle, stream);
    case BLAS_GET_STREAM:
        call->result = BLAS(cublasGetStream_v2, handle, &stream);
        if (call->result) return 0;
        if ((uintptr_t)stream < 3) { ARG(0) = (uintptr_t)stream; return 0; }
        for (unsigned i = 0; i < s->next_stream; ++i)
            if (s->streams[i] == stream) { ARG(0) = i + 3; return 0; }
        call->result = CUBLAS_STATUS_INTERNAL_ERROR;
        return 0;
    case BLAS_SET_WORKSPACE:
#if CUDA_VERSION >= 11000
        B(cublasSetWorkspace_v2, handle, (void *)(uintptr_t)ARG(1), (size_t)ARG(2));
#else
        call->result = CUBLAS_STATUS_NOT_SUPPORTED; return 0;
#endif
    case BLAS_SET_MATH:
        B(cublasSetMathMode, handle, (cublasMath_t)ARG(1));
    case BLAS_GET_MATH:
        call->result = BLAS(cublasGetMathMode, handle, &math);
        if (!call->result) ARG(0) = math;
        return 0;
    case BLAS_SET_POINTER:
        B(cublasSetPointerMode_v2, handle, (cublasPointerMode_t)ARG(1));
    case BLAS_GET_POINTER:
        call->result = BLAS(cublasGetPointerMode_v2, handle, &mode);
        if (!call->result) ARG(0) = mode;
        return 0;
    case BLAS_SET_SM_COUNT:
#if CUDA_VERSION >= 11000
        B(cublasSetSmCountTarget, handle, (int)ARG(1));
#else
        call->result = CUBLAS_STATUS_NOT_SUPPORTED; return 0;
#endif
    case BLAS_GET_VERSION:
        call->result = BLAS(cublasGetVersion_v2, handle, &version);
        if (!call->result) ARG(0) = version;
        return 0;
    case BLAS_SGEMM:
    case BLAS_GEMM_EX:
    case BLAS_SGEMM_STRIDED_BATCHED:
    case BLAS_GEMM_STRIDED_BATCHED_EX: {
        call->result = BLAS(cublasGetPointerMode_v2, handle, &mode);
        if (call->result) return 0;
        int batched=call->operation==BLAS_SGEMM_STRIDED_BATCHED || call->operation==BLAS_GEMM_STRIDED_BATCHED_EX;
        struct remu_blas_strides strides={0};
        size_t expected=batched?32+sizeof(strides):mode==CUBLAS_POINTER_MODE_DEVICE?0:32;
        if (payload!=expected) { call->result=CUBLAS_STATUS_INVALID_VALUE; return 0; }
        if (batched) memcpy(&strides,call->payload+32,sizeof(strides));
        const void *alpha, *beta;
        if (mode == CUBLAS_POINTER_MODE_DEVICE) {
            alpha = (const void *)(uintptr_t)ARG(17);
            beta = (const void *)(uintptr_t)ARG(18);
        } else {
            alpha = call->payload; beta = call->payload + 16;
        }
        if (call->operation == BLAS_SGEMM)
            B(cublasSgemm_v2, handle, (cublasOperation_t)ARG(1), (cublasOperation_t)ARG(2),
              (int)ARG(3), (int)ARG(4), (int)ARG(5), (const float *)alpha,
              (const float *)(uintptr_t)ARG(6), (int)ARG(8), (const float *)(uintptr_t)ARG(9),
              (int)ARG(11), (const float *)beta, (float *)(uintptr_t)ARG(12), (int)ARG(14));
        if (call->operation==BLAS_SGEMM_STRIDED_BATCHED)
            B(cublasSgemmStridedBatched,handle,(cublasOperation_t)ARG(1),(cublasOperation_t)ARG(2),
              (int)ARG(3),(int)ARG(4),(int)ARG(5),(const float *)alpha,
              (const float *)(uintptr_t)ARG(6),(int)ARG(8),strides.a,(const float *)(uintptr_t)ARG(9),
              (int)ARG(11),strides.b,(const float *)beta,(float *)(uintptr_t)ARG(12),(int)ARG(14),strides.c,(int)ARG(19));
        if (call->operation==BLAS_GEMM_STRIDED_BATCHED_EX)
            B(cublasGemmStridedBatchedEx,handle,(cublasOperation_t)ARG(1),(cublasOperation_t)ARG(2),
              (int)ARG(3),(int)ARG(4),(int)ARG(5),alpha,(const void *)(uintptr_t)ARG(6),
              (cudaDataType_t)ARG(7),(int)ARG(8),strides.a,(const void *)(uintptr_t)ARG(9),
              (cudaDataType_t)ARG(10),(int)ARG(11),strides.b,beta,(void *)(uintptr_t)ARG(12),
              (cudaDataType_t)ARG(13),(int)ARG(14),strides.c,(int)ARG(19),
#if CUDA_VERSION >= 11000
              (cublasComputeType_t)ARG(15),
#else
              (cudaDataType_t)ARG(15),
#endif
              (cublasGemmAlgo_t)ARG(16));
        B(cublasGemmEx, handle, (cublasOperation_t)ARG(1), (cublasOperation_t)ARG(2),
          (int)ARG(3), (int)ARG(4), (int)ARG(5), alpha, (const void *)(uintptr_t)ARG(6),
          (cudaDataType_t)ARG(7), (int)ARG(8), (const void *)(uintptr_t)ARG(9),
          (cudaDataType_t)ARG(10), (int)ARG(11), beta, (void *)(uintptr_t)ARG(12),
          (cudaDataType_t)ARG(13), (int)ARG(14),
#if CUDA_VERSION >= 11000
          (cublasComputeType_t)ARG(15),
#else
          (cudaDataType_t)ARG(15),
#endif
          (cublasGemmAlgo_t)ARG(16));
    }
    default: call->result = CUBLAS_STATUS_NOT_SUPPORTED; return 0;
    }
}

#if CUDA_VERSION >= 11000
static int memory_from_id(struct remu_compat_session *s, uint64_t id, CUmemGenericAllocationHandle *handle)
{
    if (!id || id > s->next_memory || !s->memory_live[id - 1]) return 0;
    *handle = s->memory_handles[id - 1];
    return 1;
}
#endif

static int driver_call(struct remu_compat_session *s, struct remu_compat_call *call, size_t payload)
{
    CUdeviceptr pointer;
    size_t bytes;
#if CUDA_VERSION >= 11000
    CUmemGenericAllocationHandle handle;
#else
    (void)payload;
#endif
    cudaStream_t stream;
    unsigned flags;
    int active;
    call->result = CUDA_ERROR_INVALID_VALUE;
    switch (call->operation) {
    case DRV_PRIMARY_STATE:
        call->result = DRIVER(cuDevicePrimaryCtxGetState, (CUdevice)ARG(0), &flags, &active);
        if (!call->result) { ARG(0) = flags; ARG(1) = active; }
        return 0;
    case DRV_PRIMARY_FLAGS:
#if CUDA_VERSION >= 11000
        D(cuDevicePrimaryCtxSetFlags_v2, (CUdevice)ARG(0), (unsigned)ARG(1));
#else
        D(cuDevicePrimaryCtxSetFlags, (CUdevice)ARG(0), (unsigned)ARG(1));
#endif
    case DRV_ADDRESS_RANGE:
        call->result = DRIVER(cuMemGetAddressRange_v2, &pointer, &bytes, (CUdeviceptr)ARG(0));
        if (!call->result) { ARG(0) = pointer; ARG(1) = bytes; }
        return 0;
#if CUDA_VERSION >= 11000
    case DRV_ADDRESS_RESERVE:
        call->result = DRIVER(cuMemAddressReserve, &pointer, (size_t)ARG(0), (size_t)ARG(1), (CUdeviceptr)ARG(2), (unsigned long long)ARG(3));
        if (!call->result) ARG(0) = pointer;
        return 0;
    case DRV_ADDRESS_FREE:
        D(cuMemAddressFree, (CUdeviceptr)ARG(0), (size_t)ARG(1));
    case DRV_MEM_CREATE:
    case DRV_MEM_GRANULARITY: {
        if (payload != sizeof(CUmemAllocationProp)) return 0;
        const CUmemAllocationProp *prop = (const void *)call->payload;
        if (prop->win32HandleMetaData) return 0;
        if (call->operation == DRV_MEM_GRANULARITY) {
            call->result = DRIVER(cuMemGetAllocationGranularity, &bytes, prop, (CUmemAllocationGranularity_flags)ARG(0));
            if (!call->result) ARG(0) = bytes;
            return 0;
        }
        if (s->next_memory == MAX_OBJECTS) { call->result = CUDA_ERROR_OUT_OF_MEMORY; return 0; }
        call->result = DRIVER(cuMemCreate, &handle, (size_t)ARG(0), prop, (unsigned long long)ARG(1));
        if (!call->result) {
            s->used_virtual_memory = 1;
            s->memory_handles[s->next_memory] = handle; s->memory_live[s->next_memory++] = 1; ARG(0) = s->next_memory;
        }
        return 0;
    }
    case DRV_MEM_RELEASE:
        if (!memory_from_id(s, ARG(0), &handle)) return 0;
        call->result = DRIVER(cuMemRelease, handle);
        if (!call->result) s->memory_live[ARG(0) - 1] = 0;
        return 0;
    case DRV_MEM_MAP:
        if (!memory_from_id(s, ARG(3), &handle)) return 0;
        D(cuMemMap, (CUdeviceptr)ARG(0), (size_t)ARG(1), (size_t)ARG(2), handle, (unsigned long long)ARG(4));
    case DRV_MEM_UNMAP:
        D(cuMemUnmap, (CUdeviceptr)ARG(0), (size_t)ARG(1));
    case DRV_MEM_SET_ACCESS:
        if (!ARG(2) || ARG(2) > REMU_COMPAT_PAYLOAD / sizeof(CUmemAccessDesc) || payload != ARG(2) * sizeof(CUmemAccessDesc)) return 0;
        D(cuMemSetAccess, (CUdeviceptr)ARG(0), (size_t)ARG(1), (const CUmemAccessDesc *)call->payload, (size_t)ARG(2));
    case DRV_MEM_RETAIN:
        if (s->next_memory == MAX_OBJECTS) { call->result = CUDA_ERROR_OUT_OF_MEMORY; return 0; }
        call->result = DRIVER(cuMemRetainAllocationHandle, &handle, (void *)(uintptr_t)ARG(0));
        if (!call->result) { s->memory_handles[s->next_memory] = handle; s->memory_live[s->next_memory++] = 1; ARG(0) = s->next_memory; }
        return 0;
    case DRV_MEM_PROPERTIES: {
        if (payload != sizeof(CUmemAllocationProp) || !memory_from_id(s, ARG(0), &handle)) return 0;
        CUmemAllocationProp prop;
        call->result = DRIVER(cuMemGetAllocationPropertiesFromHandle, &prop, handle);
        if (!call->result) { prop.win32HandleMetaData = NULL; memcpy(call->payload, &prop, sizeof(prop)); }
        return 0;
    }
#endif
    case DRV_MEMSET32_ASYNC:
        if (!stream_from_id(s, ARG(3), &stream)) return 0;
        D(cuMemsetD32Async, (CUdeviceptr)ARG(0), (unsigned)ARG(1), (size_t)ARG(2), (CUstream)stream);
    case DRV_STREAM_WRITE32:
        if (!stream_from_id(s, ARG(0), &stream)) return 0;
#if CUDA_VERSION >= 11000
        D(cuStreamWriteValue32_v2, (CUstream)stream, (CUdeviceptr)ARG(1), (cuuint32_t)ARG(2), (unsigned)ARG(3));
#else
        D(cuStreamWriteValue32, (CUstream)stream, (CUdeviceptr)ARG(1), (cuuint32_t)ARG(2), (unsigned)ARG(3));
#endif
    default: call->result = CUDA_ERROR_NOT_SUPPORTED; return 0;
    }
}

int remu_compat_dispatch(struct remu_compat_session **session, unsigned char *body, size_t size, int has_context, void *driver)
{
    if (size < REMU_COMPAT_HEADER || size > sizeof(struct remu_compat_call)) return 1;
    struct remu_compat_call *call = (void *)body;
    if (!*session) {
        *session = calloc(1, sizeof(**session));
        if (!*session) return 2;
    }
    struct remu_compat_session *s = *session;
    s->driver = driver;
    if (call->operation>=LT_VERSION) {
        int result=remu_blaslt_dispatch(&s->blaslt,s,call,size-REMU_COMPAT_HEADER,has_context,driver);
        if (getenv("REMU_CUBLASLT_TRACE") && (result || call->result))
            fprintf(stderr,"REMu cuBLASLt RPC %u status %u\n",call->operation,call->result);
        return result;
    }
    if (call->operation >= DNN_VERSION) {
#ifdef REMU_CUDNN_COMPAT
        uint64_t arg0=call->arg[0],arg1=call->arg[1],arg2=call->arg[2],arg3=call->arg[3];
        int result=remu_cudnn_dispatch(&s->cudnn,s,call,size-REMU_COMPAT_HEADER,has_context);
        if (getenv("REMU_CUDNN_TRACE"))
            fprintf(stderr,"REMu cuDNN RPC %u status %u (args %llu,%llu,%llu,%llu)\n",call->operation,call->result,
                (unsigned long long)arg0,(unsigned long long)arg1,(unsigned long long)arg2,(unsigned long long)arg3);
        return result;
#else
        return 1;
#endif
    }
    if (call->operation >= DRV_PRIMARY_STATE) return driver_call(s, call, size - REMU_COMPAT_HEADER);
    if (call->operation >= BLAS_CREATE) {
        if (!s->blas) s->blas = open_library("REMU_CUBLAS_LIBRARY");
        if (!s->blas) { call->result = CUBLAS_STATUS_NOT_SUPPORTED; return 0; }
        return blas_call(s, call, size - REMU_COMPAT_HEADER, has_context);
    }
    if (!s->runtime) s->runtime = open_library("REMU_CUDART_LIBRARY");
    if (!s->runtime) { call->result = cudaErrorNotSupported; return 0; }
    return runtime_call(s, call, size - REMU_COMPAT_HEADER, has_context);
}

void remu_compat_reset(struct remu_compat_session **session)
{
    struct remu_compat_session *s = *session;
    if (!s) return;
    remu_blaslt_reset(&s->blaslt);
#ifdef REMU_CUDNN_COMPAT
    remu_cudnn_reset(&s->cudnn);
#endif
    if (s->blas) {
        for (unsigned i = 0; i < s->next_handle; ++i)
            if (s->handles[i]) BLAS(cublasDestroy_v2, s->handles[i]);
    }
    if (s->runtime) {
        for (unsigned i = 0; i < s->next_event; ++i)
            if (s->events[i]) RUNTIME(cudaEventDestroy, s->events[i]);
        for (unsigned i = 0; i < s->next_stream; ++i)
            if (s->streams[i]) RUNTIME(cudaStreamDestroy, s->streams[i]);
    }
#if CUDA_VERSION >= 11000
    if (s->driver)
        for (unsigned i = 0; i < s->next_memory; ++i)
            if (s->memory_live[i]) DRIVER(cuMemRelease, s->memory_handles[i]);
#endif
    if (s->blas) dlclose(s->blas);
    if (s->runtime) dlclose(s->runtime);
    free(s);
    *session = NULL;
}
