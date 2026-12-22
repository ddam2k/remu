/* Public CUDA Runtime and cuBLAS interposition for the local CUDA proxy.
 * Built against the same CUDA SDK ABI as the application and host libraries. */
#define _GNU_SOURCE
#include "compat_protocol.h"
#include <cuda.h>
#include <cuda_runtime_api.h>
#include <cublas_v2.h>
#if CUDA_VERSION < 11000
typedef cudaDataType cudaDataType_t;
#else
#include <cublasLt.h>
#endif
#include <dlfcn.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>

static pthread_mutex_t init_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_mutex_t allocation_lock = PTHREAD_MUTEX_INITIALIZER;
static CUcontext context;
static int device_count = -1;
static int context_device;
static _Thread_local int selected_device;
static _Thread_local cudaError_t last_error;
static _Thread_local enum cudaStreamCaptureMode capture_mode = cudaStreamCaptureModeGlobal;
struct allocation { uintptr_t address; size_t size; struct allocation *next; };
static struct allocation *allocations;
struct host_allocation {
    void *address;
    size_t size;
    unsigned flags;
    int device;
    struct host_allocation *next;
};
static struct host_allocation *host_allocations;

static cudaError_t remember(cudaError_t error)
{
    if (error != cudaSuccess) last_error = error;
    return error;
}
static cudaError_t driver_result(CUresult result)
{
    switch (result) {
    case CUDA_SUCCESS: return cudaSuccess;
    case CUDA_ERROR_INVALID_VALUE: return cudaErrorInvalidValue;
    case CUDA_ERROR_OUT_OF_MEMORY: return cudaErrorMemoryAllocation;
    case CUDA_ERROR_NOT_INITIALIZED: return cudaErrorInitializationError;
    case CUDA_ERROR_INVALID_DEVICE: return cudaErrorInvalidDevice;
    case CUDA_ERROR_INVALID_HANDLE: return cudaErrorInvalidResourceHandle;
    case CUDA_ERROR_NOT_SUPPORTED: return cudaErrorNotSupported;
    case CUDA_ERROR_NOT_READY: return cudaErrorNotReady;
    default: return (cudaError_t)result;
    }
}
static cudaError_t initialize(void)
{
    pthread_mutex_lock(&init_lock);
    cudaError_t result = cudaSuccess;
    if (device_count < 0) {
        result = driver_result(cuInit(0));
        if (result == cudaSuccess) result = driver_result(cuDeviceGetCount(&device_count));
    }
    pthread_mutex_unlock(&init_lock);
    return result;
}
static cudaError_t ensure_context(void)
{
    cudaError_t result = initialize();
    if (result != cudaSuccess) return result;
    if (selected_device < 0 || selected_device >= device_count) return cudaErrorInvalidDevice;
    pthread_mutex_lock(&init_lock);
    if (!context) {
        result = driver_result(cuDevicePrimaryCtxRetain(&context, selected_device));
        if (result == cudaSuccess) context_device = selected_device;
    } else if (context_device != selected_device) result = cudaErrorNotSupported;
    CUcontext current = context;
    pthread_mutex_unlock(&init_lock);
    if (result == cudaSuccess) result = driver_result(cuCtxSetCurrent(current));
    return result;
}
cudaError_t remu_runtime_ensure_context(void) { return remember(ensure_context()); }
cudaError_t remu_runtime_driver_result(CUresult result) { return remember(driver_result(result)); }
cudaError_t remu_runtime_error(cudaError_t result) { return remember(result); }
static cudaError_t runtime_call(struct remu_compat_call *call, size_t payload, int needs_context)
{
    cudaError_t result = needs_context ? ensure_context() : initialize();
    if (result != cudaSuccess) return remember(result);
    if (remu_cuda_compat_rpc(call, payload)) return remember(cudaErrorUnknown);
    return remember((cudaError_t)call->result);
}
static cublasStatus_t blas_call(struct remu_compat_call *call, size_t payload, int needs_context)
{
    cudaError_t result = needs_context ? ensure_context() : initialize();
    if (result != cudaSuccess) return CUBLAS_STATUS_NOT_INITIALIZED;
    if (remu_cuda_compat_rpc(call, payload)) return CUBLAS_STATUS_INTERNAL_ERROR;
    return (cublasStatus_t)call->result;
}
static uint64_t ptr_id(const void *p) { return (uintptr_t)p; }

cudaError_t cudaGetDeviceCount(int *count)
{
    if (!count) return remember(cudaErrorInvalidValue);
    cudaError_t result = initialize();
    if (result == cudaSuccess) *count = device_count;
    return remember(result);
}
cudaError_t cudaGetDevice(int *device)
{
    if (!device) return remember(cudaErrorInvalidValue);
    cudaError_t result = initialize();
    if (result == cudaSuccess) *device = selected_device;
    return remember(result);
}
cudaError_t cudaSetDevice(int device)
{
    cudaError_t result = initialize();
    if (result != cudaSuccess) return remember(result);
    if (device < 0 || device >= device_count) return remember(cudaErrorInvalidDevice);
    int old = selected_device;
    selected_device = device;
    result = ensure_context();
    if (result != cudaSuccess) selected_device = old;
    return remember(result);
}
cudaError_t cudaGetDeviceProperties(struct cudaDeviceProp *prop, int device)
{
    if (!prop || sizeof(*prop) > REMU_COMPAT_PAYLOAD) return remember(cudaErrorInvalidValue);
    struct remu_compat_call call = {.operation=RT_PROPERTIES, .arg={(uint64_t)device}};
    cudaError_t result = runtime_call(&call, sizeof(*prop), 0);
    if (result == cudaSuccess) memcpy(prop, call.payload, sizeof(*prop));
    return result;
}
cudaError_t cudaDriverGetVersion(int *version)
{ return remember(driver_result(cuDriverGetVersion(version))); }
cudaError_t cudaRuntimeGetVersion(int *version)
{
    if (!version) return remember(cudaErrorInvalidValue);
    struct remu_compat_call call = {.operation=RT_VERSION};
    cudaError_t result = runtime_call(&call, 0, 0);
    if (result == cudaSuccess) *version = (int)call.arg[0];
    return result;
}
cudaError_t cudaDeviceGetAttribute(int *value, enum cudaDeviceAttr attribute, int device)
{
    if (!value) return remember(cudaErrorInvalidValue);
    struct remu_compat_call call = {.operation=RT_ATTRIBUTE, .arg={(uint64_t)attribute,(uint64_t)device}};
    cudaError_t result = runtime_call(&call, 0, 0);
    if (result == cudaSuccess) *value = (int)call.arg[0];
    return result;
}
cudaError_t cudaDeviceGetPCIBusId(char *pci, int length, int device)
{
    if (!pci || length <= 0 || length > 256) return remember(cudaErrorInvalidValue);
    struct remu_compat_call call = {.operation=RT_PCI_ID,.arg={(uint64_t)device}};
    cudaError_t result = runtime_call(&call, length, 0);
    if (result == cudaSuccess) memcpy(pci, call.payload, length);
    return result;
}
cudaError_t cudaDeviceGetStreamPriorityRange(int *least, int *greatest)
{
    struct remu_compat_call call = {.operation=RT_PRIORITY_RANGE};
    cudaError_t result = runtime_call(&call, 0, 1);
    if (result == cudaSuccess) { if (least) *least = (int)call.arg[0]; if (greatest) *greatest = (int)call.arg[1]; }
    return result;
}
cudaError_t cudaDeviceCanAccessPeer(int *value, int device, int peer)
{
    if (!value) return remember(cudaErrorInvalidValue);
    struct remu_compat_call call = {.operation=RT_PEER,.arg={(uint64_t)device,(uint64_t)peer}};
    cudaError_t result = runtime_call(&call, 0, 0);
    if (result == cudaSuccess) *value = (int)call.arg[0];
    return result;
}
cudaError_t cudaDeviceSynchronize(void)
{
    cudaError_t result = ensure_context();
    return remember(result == cudaSuccess ? driver_result(cuCtxSynchronize()) : result);
}
cudaError_t cudaMemGetInfo(size_t *free_bytes, size_t *total)
{
    if (!free_bytes || !total) return remember(cudaErrorInvalidValue);
    cudaError_t result = ensure_context();
    return remember(result == cudaSuccess ? driver_result(cuMemGetInfo(free_bytes, total)) : result);
}

static int is_device_pointer(const void *pointer)
{
    uintptr_t address = (uintptr_t)pointer;
    int found = 0;
    pthread_mutex_lock(&allocation_lock);
    for (struct allocation *a = allocations; a; a = a->next) {
        if (address >= a->address && address - a->address < a->size) { found = 1; break; }
    }
    pthread_mutex_unlock(&allocation_lock);
    return found;
}
cudaError_t cudaMalloc(void **pointer, size_t size)
{
    if (!pointer) return remember(cudaErrorInvalidValue);
    *pointer = NULL;
    if (!size) return cudaSuccess;
    cudaError_t result = ensure_context();
    if (result != cudaSuccess) return remember(result);
    struct allocation *allocation = malloc(sizeof(*allocation));
    if (!allocation) return remember(cudaErrorMemoryAllocation);
    CUdeviceptr device_pointer;
    result = driver_result(cuMemAlloc(&device_pointer, size));
    if (result != cudaSuccess) { free(allocation); return remember(result); }
    allocation->address = device_pointer; allocation->size = size;
    pthread_mutex_lock(&allocation_lock);
    allocation->next = allocations; allocations = allocation;
    pthread_mutex_unlock(&allocation_lock);
    *pointer = (void *)(uintptr_t)device_pointer;
    return cudaSuccess;
}
cudaError_t cudaFree(void *pointer)
{
    if (!pointer) return cudaSuccess;
    cudaError_t result = ensure_context();
    if (result == cudaSuccess) result = driver_result(cuMemFree((CUdeviceptr)(uintptr_t)pointer));
    if (result == cudaSuccess) {
        pthread_mutex_lock(&allocation_lock);
        struct allocation **link = &allocations;
        while (*link && (*link)->address != (uintptr_t)pointer) link = &(*link)->next;
        if (*link) { struct allocation *found = *link; *link = found->next; free(found); }
        pthread_mutex_unlock(&allocation_lock);
    }
    return remember(result);
}

/* Page-locked guest allocations can use the existing synchronous staging
 * transfer path. GPU mappings of guest host pointers are unsupported. */
cudaError_t cudaHostAlloc(void **pointer,size_t size,unsigned flags)
{
    if (!pointer) return remember(cudaErrorInvalidValue);
    *pointer=NULL;
    if (flags & ~cudaHostAllocPortable) return remember(cudaErrorNotSupported);
    if (!size) return cudaSuccess;
    cudaError_t result=ensure_context();
    if (result) return remember(result);
    struct host_allocation *allocation=malloc(sizeof(*allocation));
    if (!allocation) return remember(cudaErrorMemoryAllocation);
    void *address=mmap(NULL,size,PROT_READ|PROT_WRITE,MAP_PRIVATE|MAP_ANONYMOUS,-1,0);
    if (address==MAP_FAILED) { free(allocation); return remember(cudaErrorMemoryAllocation); }
    if (mlock(address,size)) { munmap(address,size); free(allocation); return remember(cudaErrorMemoryAllocation); }
    *allocation=(struct host_allocation){address,size,flags,selected_device,NULL};
    pthread_mutex_lock(&allocation_lock);
    allocation->next=host_allocations; host_allocations=allocation;
    pthread_mutex_unlock(&allocation_lock);
    *pointer=address;
    return cudaSuccess;
}
cudaError_t cudaMallocHost(void **pointer,size_t size)
{ return cudaHostAlloc(pointer,size,cudaHostAllocDefault); }
cudaError_t cudaFreeHost(void *pointer)
{
    if (!pointer) return cudaSuccess;
    pthread_mutex_lock(&allocation_lock);
    struct host_allocation **link=&host_allocations;
    while (*link && (*link)->address!=pointer) link=&(*link)->next;
    if (!*link) { pthread_mutex_unlock(&allocation_lock); return remember(cudaErrorInvalidValue); }
    struct host_allocation *found=*link;
    if (munmap(found->address,found->size)) { pthread_mutex_unlock(&allocation_lock); return remember(cudaErrorInvalidValue); }
    *link=found->next;
    pthread_mutex_unlock(&allocation_lock);
    free(found);
    return cudaSuccess;
}
cudaError_t cudaHostGetFlags(unsigned *flags,void *pointer)
{
    if (!flags || !pointer) return remember(cudaErrorInvalidValue);
    cudaError_t result=cudaErrorInvalidValue;
    pthread_mutex_lock(&allocation_lock);
    for (struct host_allocation *a=host_allocations;a;a=a->next) {
        if (a->address==pointer) { *flags=a->flags; result=cudaSuccess; break; }
    }
    pthread_mutex_unlock(&allocation_lock);
    return remember(result);
}
static enum cudaMemcpyKind resolve_kind(enum cudaMemcpyKind kind, void *dst, const void *src)
{
    if (kind != cudaMemcpyDefault) return kind;
    if (is_device_pointer(dst)) return is_device_pointer(src) ? cudaMemcpyDeviceToDevice : cudaMemcpyHostToDevice;
    return is_device_pointer(src) ? cudaMemcpyDeviceToHost : cudaMemcpyHostToHost;
}
cudaError_t cudaMemcpy(void *dst, const void *src, size_t size, enum cudaMemcpyKind kind)
{
    if (!size) return cudaSuccess;
    if (!dst || !src) return remember(cudaErrorInvalidValue);
    kind = resolve_kind(kind, dst, src);
    if (kind == cudaMemcpyHostToHost) { memmove(dst, src, size); return cudaSuccess; }
    cudaError_t result = ensure_context();
    if (result != cudaSuccess) return remember(result);
    switch (kind) {
    case cudaMemcpyHostToDevice: result = driver_result(cuMemcpyHtoD((CUdeviceptr)(uintptr_t)dst, src, size)); break;
    case cudaMemcpyDeviceToHost: result = driver_result(cuMemcpyDtoH(dst, (CUdeviceptr)(uintptr_t)src, size)); break;
    case cudaMemcpyDeviceToDevice:
        result = driver_result(cuMemcpyDtoD((CUdeviceptr)(uintptr_t)dst, (CUdeviceptr)(uintptr_t)src, size)); break;
    default: result = cudaErrorInvalidMemcpyDirection; break;
    }
    return remember(result);
}
cudaError_t cudaStreamSynchronize(cudaStream_t stream)
{
    struct remu_compat_call call = {.operation=RT_STREAM_SYNC,.arg={ptr_id(stream)}};
    return runtime_call(&call, 0, 1);
}
cudaError_t cudaMemcpyAsync(void *dst, const void *src, size_t size, enum cudaMemcpyKind kind, cudaStream_t stream)
{
    if (!size) return cudaSuccess;
    kind = resolve_kind(kind, dst, src);
    if (kind == cudaMemcpyDeviceToDevice) {
        struct remu_compat_call call = {.operation=RT_D2D_ASYNC,.arg={ptr_id(dst),ptr_id(src),size,ptr_id(stream)}};
        return runtime_call(&call, 0, 1);
    }
    /* Pageable VM memory uses the shared staging buffer synchronously. Honor
     * dependencies already queued on a non-default stream before reusing it. */
    if (stream) {
        cudaError_t result = cudaStreamSynchronize(stream);
        if (result != cudaSuccess) return result;
    }
    return cudaMemcpy(dst, src, size, kind);
}
cudaError_t cudaMemsetAsync(void *ptr, int value, size_t count, cudaStream_t stream)
{
    if (!count) return cudaSuccess;
    struct remu_compat_call call = {.operation=RT_MEMSET_ASYNC,.arg={ptr_id(ptr),(uint64_t)value,count,ptr_id(stream)}};
    return runtime_call(&call, 0, 1);
}
cudaError_t cudaMemset(void *ptr, int value, size_t count)
{
    cudaError_t result = cudaMemsetAsync(ptr, value, count, NULL);
    return result == cudaSuccess ? cudaStreamSynchronize(NULL) : result;
}
cudaError_t cudaPointerGetAttributes(struct cudaPointerAttributes *attributes, const void *pointer)
{
    if (!attributes || !pointer) return remember(cudaErrorInvalidValue);
    if (!is_device_pointer(pointer)) {
        memset(attributes, 0, sizeof(*attributes));
        attributes->type = cudaMemoryTypeUnregistered;
        attributes->device = -1;
        attributes->hostPointer = (void *)pointer;
        uintptr_t address=(uintptr_t)pointer;
        pthread_mutex_lock(&allocation_lock);
        for (struct host_allocation *a=host_allocations;a;a=a->next) {
            if (address>=(uintptr_t)a->address && address-(uintptr_t)a->address<a->size) {
                attributes->type=cudaMemoryTypeHost;
                attributes->device=a->device;
                break;
            }
        }
        pthread_mutex_unlock(&allocation_lock);
        return cudaSuccess;
    }
    struct remu_compat_call call = {.operation=RT_POINTER_ATTRIBUTES,.arg={ptr_id(pointer)}};
    cudaError_t result = runtime_call(&call, sizeof(*attributes), 1);
    if (result == cudaSuccess) memcpy(attributes, call.payload, sizeof(*attributes));
    return result;
}

cudaError_t cudaStreamCreateWithPriority(cudaStream_t *stream, unsigned flags, int priority)
{
    if (!stream) return remember(cudaErrorInvalidValue);
    struct remu_compat_call call = {.operation=RT_STREAM_CREATE,.arg={flags,(uint64_t)(int64_t)priority}};
    cudaError_t result = runtime_call(&call, 0, 1);
    if (result == cudaSuccess) *stream = (cudaStream_t)(uintptr_t)call.arg[0];
    return result;
}
cudaError_t cudaStreamCreateWithFlags(cudaStream_t *stream, unsigned flags) { return cudaStreamCreateWithPriority(stream, flags, 0); }
cudaError_t cudaStreamCreate(cudaStream_t *stream) { return cudaStreamCreateWithPriority(stream, 0, 0); }
cudaError_t cudaStreamDestroy(cudaStream_t stream)
{
    struct remu_compat_call call = {.operation=RT_STREAM_DESTROY,.arg={ptr_id(stream)}};
    return runtime_call(&call, 0, 1);
}
cudaError_t cudaStreamQuery(cudaStream_t stream)
{
    struct remu_compat_call call = {.operation=RT_STREAM_QUERY,.arg={ptr_id(stream)}};
    return runtime_call(&call, 0, 1);
}
cudaError_t cudaStreamGetPriority(cudaStream_t stream, int *priority)
{
    if (!priority) return remember(cudaErrorInvalidValue);
    struct remu_compat_call call = {.operation=RT_STREAM_PRIORITY,.arg={ptr_id(stream)}};
    cudaError_t result = runtime_call(&call, 0, 1);
    if (result == cudaSuccess) *priority = (int)call.arg[0];
    return result;
}
cudaError_t cudaStreamGetFlags(cudaStream_t stream, unsigned *flags)
{
    if (!flags) return remember(cudaErrorInvalidValue);
    struct remu_compat_call call = {.operation=RT_STREAM_FLAGS,.arg={ptr_id(stream)}};
    cudaError_t result = runtime_call(&call, 0, 1);
    if (result == cudaSuccess) *flags = (unsigned)call.arg[0];
    return result;
}
cudaError_t cudaStreamWaitEvent(cudaStream_t stream, cudaEvent_t event, unsigned flags)
{
    struct remu_compat_call call = {.operation=RT_STREAM_WAIT_EVENT,.arg={ptr_id(stream),ptr_id(event),flags}};
    return runtime_call(&call, 0, 1);
}
cudaError_t cudaStreamIsCapturing(cudaStream_t stream, enum cudaStreamCaptureStatus *status)
{
    if (!status) return remember(cudaErrorInvalidValue);
    struct remu_compat_call call = {.operation=RT_STREAM_CAPTURE_STATUS,.arg={ptr_id(stream)}};
    cudaError_t result = runtime_call(&call, 0, 1);
    if (result == cudaSuccess) *status = (enum cudaStreamCaptureStatus)call.arg[0];
    return result;
}
cudaError_t cudaStreamGetCaptureInfo(cudaStream_t stream, enum cudaStreamCaptureStatus *status,
#if CUDA_VERSION >= 11000
    unsigned long long *id, cudaGraph_t *graph, const cudaGraphNode_t **dependencies,
    const cudaGraphEdgeData **edge_data, size_t *num_dependencies)
#else
    unsigned long long *id)
#endif
{
    cudaError_t result = cudaStreamIsCapturing(stream, status);
    if (result != cudaSuccess) return result;
    if (*status != cudaStreamCaptureStatusNone) return remember(cudaErrorNotSupported);
    if (id) *id = 0;
#if CUDA_VERSION >= 11000
    if (graph) *graph = NULL;
    if (dependencies) *dependencies = NULL;
    if (edge_data) *edge_data = NULL;
    if (num_dependencies) *num_dependencies = 0;
#endif
    return cudaSuccess;
}
cudaError_t cudaThreadExchangeStreamCaptureMode(enum cudaStreamCaptureMode *mode)
{
    if (!mode) return remember(cudaErrorInvalidValue);
    enum cudaStreamCaptureMode previous = capture_mode;
    capture_mode = *mode; *mode = previous;
    return cudaSuccess;
}
cudaError_t cudaEventCreateWithFlags(cudaEvent_t *event, unsigned flags)
{
    if (!event) return remember(cudaErrorInvalidValue);
    struct remu_compat_call call = {.operation=RT_EVENT_CREATE,.arg={flags}};
    cudaError_t result = runtime_call(&call, 0, 1);
    if (result == cudaSuccess) *event = (cudaEvent_t)(uintptr_t)call.arg[0];
    return result;
}
cudaError_t cudaEventCreate(cudaEvent_t *event) { return cudaEventCreateWithFlags(event, 0); }
cudaError_t cudaEventDestroy(cudaEvent_t event)
{
    struct remu_compat_call call = {.operation=RT_EVENT_DESTROY,.arg={ptr_id(event)}};
    return runtime_call(&call, 0, 1);
}
cudaError_t cudaEventRecord(cudaEvent_t event, cudaStream_t stream)
{
    struct remu_compat_call call = {.operation=RT_EVENT_RECORD,.arg={ptr_id(event),ptr_id(stream)}};
    return runtime_call(&call, 0, 1);
}
cudaError_t cudaEventRecordWithFlags(cudaEvent_t event, cudaStream_t stream, unsigned flags)
{ return flags ? remember(cudaErrorNotSupported) : cudaEventRecord(event, stream); }
cudaError_t cudaEventSynchronize(cudaEvent_t event)
{
    struct remu_compat_call call = {.operation=RT_EVENT_SYNC,.arg={ptr_id(event)}};
    return runtime_call(&call, 0, 1);
}
cudaError_t cudaEventQuery(cudaEvent_t event)
{
    struct remu_compat_call call = {.operation=RT_EVENT_QUERY,.arg={ptr_id(event)}};
    return runtime_call(&call, 0, 1);
}
cudaError_t cudaEventElapsedTime(float *ms, cudaEvent_t start, cudaEvent_t end)
{
    if (!ms) return remember(cudaErrorInvalidValue);
    struct remu_compat_call call = {.operation=RT_EVENT_ELAPSED,.arg={ptr_id(start),ptr_id(end)}};
    cudaError_t result = runtime_call(&call, sizeof(*ms), 1);
    if (result == cudaSuccess) memcpy(ms, call.payload, sizeof(*ms));
    return result;
}
cudaError_t cudaGetLastError(void) { cudaError_t value = last_error; last_error = cudaSuccess; return value; }
cudaError_t cudaPeekAtLastError(void) { return last_error; }
const char *cudaGetErrorString(cudaError_t error)
{
    const char *(*native)(cudaError_t) = dlsym(RTLD_NEXT, "cudaGetErrorString");
    return native ? native(error) : "CUDA runtime proxy error";
}
const char *cudaGetErrorName(cudaError_t error)
{
    const char *(*native)(cudaError_t) = dlsym(RTLD_NEXT, "cudaGetErrorName");
    return native ? native(error) : "cudaErrorUnknown";
}
#if CUDA_VERSION >= 11000
cudaError_t cudaGetDriverEntryPointByVersion(const char *symbol, void **function, unsigned version,
    unsigned long long flags, enum cudaDriverEntryPointQueryResult *status)
{
    CUdriverProcAddressQueryResult query = CU_GET_PROC_ADDRESS_SYMBOL_NOT_FOUND;
    CUresult result = cuGetProcAddress(symbol, function, (int)version, flags, &query);
    if (status) *status = (enum cudaDriverEntryPointQueryResult)query;
    return remember(driver_result(result));
}
#endif

cublasStatus_t cublasCreate_v2(cublasHandle_t *handle)
{
    if (!handle) return CUBLAS_STATUS_INVALID_VALUE;
    struct remu_compat_call call = {.operation=BLAS_CREATE};
    cublasStatus_t status = blas_call(&call, 0, 1);
    if (status == CUBLAS_STATUS_SUCCESS) *handle = (cublasHandle_t)(uintptr_t)call.arg[0];
    return status;
}
cublasStatus_t cublasDestroy_v2(cublasHandle_t handle)
{
    struct remu_compat_call call = {.operation=BLAS_DESTROY,.arg={ptr_id(handle)}};
    return blas_call(&call, 0, 1);
}
cublasStatus_t cublasSetStream_v2(cublasHandle_t handle, cudaStream_t stream)
{
    struct remu_compat_call call = {.operation=BLAS_SET_STREAM,.arg={ptr_id(handle),ptr_id(stream)}};
    return blas_call(&call, 0, 1);
}
cublasStatus_t cublasGetStream_v2(cublasHandle_t handle, cudaStream_t *stream)
{
    if (!stream) return CUBLAS_STATUS_INVALID_VALUE;
    struct remu_compat_call call = {.operation=BLAS_GET_STREAM,.arg={ptr_id(handle)}};
    cublasStatus_t status = blas_call(&call, 0, 1);
    if (status == CUBLAS_STATUS_SUCCESS) *stream = (cudaStream_t)(uintptr_t)call.arg[0];
    return status;
}
cublasStatus_t cublasSetWorkspace_v2(cublasHandle_t handle, void *workspace, size_t size)
{
    struct remu_compat_call call = {.operation=BLAS_SET_WORKSPACE,.arg={ptr_id(handle),ptr_id(workspace),size}};
    return blas_call(&call, 0, 1);
}
cublasStatus_t cublasSetMathMode(cublasHandle_t handle, cublasMath_t mode)
{
    struct remu_compat_call call = {.operation=BLAS_SET_MATH,.arg={ptr_id(handle),(uint64_t)mode}};
    return blas_call(&call, 0, 1);
}
cublasStatus_t cublasGetMathMode(cublasHandle_t handle, cublasMath_t *mode)
{
    if (!mode) return CUBLAS_STATUS_INVALID_VALUE;
    struct remu_compat_call call = {.operation=BLAS_GET_MATH,.arg={ptr_id(handle)}};
    cublasStatus_t status = blas_call(&call, 0, 1);
    if (status == CUBLAS_STATUS_SUCCESS) *mode = (cublasMath_t)call.arg[0];
    return status;
}
cublasStatus_t cublasSetPointerMode_v2(cublasHandle_t handle, cublasPointerMode_t mode)
{
    struct remu_compat_call call = {.operation=BLAS_SET_POINTER,.arg={ptr_id(handle),(uint64_t)mode}};
    return blas_call(&call, 0, 1);
}
cublasStatus_t cublasGetPointerMode_v2(cublasHandle_t handle, cublasPointerMode_t *mode)
{
    if (!mode) return CUBLAS_STATUS_INVALID_VALUE;
    struct remu_compat_call call = {.operation=BLAS_GET_POINTER,.arg={ptr_id(handle)}};
    cublasStatus_t status = blas_call(&call, 0, 1);
    if (status == CUBLAS_STATUS_SUCCESS) *mode = (cublasPointerMode_t)call.arg[0];
    return status;
}
cublasStatus_t cublasSetSmCountTarget(cublasHandle_t handle, int count)
{
    struct remu_compat_call call = {.operation=BLAS_SET_SM_COUNT,.arg={ptr_id(handle),(uint64_t)count}};
    return blas_call(&call, 0, 1);
}
cublasStatus_t cublasGetVersion_v2(cublasHandle_t handle, int *version)
{
    if (!version) return CUBLAS_STATUS_INVALID_VALUE;
    struct remu_compat_call call = {.operation=BLAS_GET_VERSION,.arg={ptr_id(handle)}};
    cublasStatus_t status = blas_call(&call, 0, 1);
    if (status == CUBLAS_STATUS_SUCCESS) *version = (int)call.arg[0];
    return status;
}
static cublasStatus_t gemm(struct remu_compat_call *call, cublasHandle_t handle, const void *alpha, const void *beta,
    size_t scalar_size, const struct remu_blas_strides *strides)
{
    cublasPointerMode_t mode;
    cublasStatus_t result = cublasGetPointerMode_v2(handle, &mode);
    if (result != CUBLAS_STATUS_SUCCESS) return result;
    if (!alpha || !beta) return CUBLAS_STATUS_INVALID_VALUE;
    size_t payload = 0;
    if (mode == CUBLAS_POINTER_MODE_DEVICE) {
        call->arg[17] = ptr_id(alpha); call->arg[18] = ptr_id(beta);
    } else {
        if (!scalar_size || scalar_size > 16) return CUBLAS_STATUS_NOT_SUPPORTED;
        memcpy(call->payload, alpha, scalar_size); memcpy(call->payload + 16, beta, scalar_size);
        payload = 32;
    }
    if (strides) {
        memcpy(call->payload + 32, strides, sizeof(*strides));
        payload = 32 + sizeof(*strides);
    }
    return blas_call(call, payload, 1);
}
cublasStatus_t cublasSgemm_v2(cublasHandle_t handle, cublasOperation_t ta, cublasOperation_t tb,
    int m, int n, int k, const float *alpha, const float *a, int lda, const float *b, int ldb,
    const float *beta, float *c, int ldc)
{
    struct remu_compat_call call = {.operation=BLAS_SGEMM,.arg={ptr_id(handle),ta,tb,m,n,k,ptr_id(a),0,lda,ptr_id(b),0,ldb,ptr_id(c),0,ldc}};
    return gemm(&call, handle, alpha, beta, sizeof(float), NULL);
}
#if CUDA_VERSION >= 11000
typedef cublasComputeType_t remu_gemm_compute_t;
#else
typedef cudaDataType_t remu_gemm_compute_t;
#endif
static size_t gemm_scalar_size(remu_gemm_compute_t compute, cudaDataType_t ct)
{
    size_t scalar;
    switch (compute) {
#if CUDA_VERSION >= 11000
    case CUBLAS_COMPUTE_16F: case CUBLAS_COMPUTE_16F_PEDANTIC: scalar=2; break;
    case CUBLAS_COMPUTE_32F: case CUBLAS_COMPUTE_32F_PEDANTIC: case CUBLAS_COMPUTE_32F_FAST_16F:
    case CUBLAS_COMPUTE_32F_FAST_16BF: case CUBLAS_COMPUTE_32F_FAST_TF32:
    case CUBLAS_COMPUTE_32I: case CUBLAS_COMPUTE_32I_PEDANTIC: scalar=4; break;
    case CUBLAS_COMPUTE_64F: case CUBLAS_COMPUTE_64F_PEDANTIC: scalar=8; break;
#else
    case CUDA_R_16F: scalar=2; break;
    case CUDA_R_32F: case CUDA_C_32F: case CUDA_R_32I: scalar=4; break;
    case CUDA_R_64F: case CUDA_C_64F: scalar=8; break;
#endif
    default: return 0;
    }
    if (ct == CUDA_C_32F || ct == CUDA_C_64F) scalar *= 2;
    return scalar;
}
cublasStatus_t cublasGemmEx(cublasHandle_t handle, cublasOperation_t ta, cublasOperation_t tb,
    int m, int n, int k, const void *alpha, const void *a, cudaDataType_t at, int lda,
    const void *b, cudaDataType_t bt, int ldb, const void *beta, void *c, cudaDataType_t ct,
    int ldc, remu_gemm_compute_t compute, cublasGemmAlgo_t algo)
{
    struct remu_compat_call call = {.operation=BLAS_GEMM_EX,.arg={ptr_id(handle),ta,tb,m,n,k,ptr_id(a),at,lda,ptr_id(b),bt,ldb,ptr_id(c),ct,ldc,compute,algo}};
    size_t scalar=gemm_scalar_size(compute,ct);
    return scalar?gemm(&call,handle,alpha,beta,scalar,NULL):CUBLAS_STATUS_NOT_SUPPORTED;
}
cublasStatus_t cublasSgemmStridedBatched(cublasHandle_t handle, cublasOperation_t ta, cublasOperation_t tb,
    int m,int n,int k,const float *alpha,const float *a,int lda,long long stride_a,
    const float *b,int ldb,long long stride_b,const float *beta,float *c,int ldc,long long stride_c,int count)
{
    struct remu_compat_call call={.operation=BLAS_SGEMM_STRIDED_BATCHED,
        .arg={ptr_id(handle),ta,tb,m,n,k,ptr_id(a),0,lda,ptr_id(b),0,ldb,ptr_id(c),0,ldc,0,0,0,0,count}};
    struct remu_blas_strides strides={stride_a,stride_b,stride_c};
    return gemm(&call,handle,alpha,beta,sizeof(float),&strides);
}
cublasStatus_t cublasGemmStridedBatchedEx(cublasHandle_t handle,cublasOperation_t ta,cublasOperation_t tb,
    int m,int n,int k,const void *alpha,const void *a,cudaDataType_t at,int lda,long long stride_a,
    const void *b,cudaDataType_t bt,int ldb,long long stride_b,const void *beta,void *c,cudaDataType_t ct,
    int ldc,long long stride_c,int count,remu_gemm_compute_t compute,cublasGemmAlgo_t algo)
{
    struct remu_compat_call call={.operation=BLAS_GEMM_STRIDED_BATCHED_EX,
        .arg={ptr_id(handle),ta,tb,m,n,k,ptr_id(a),at,lda,ptr_id(b),bt,ldb,ptr_id(c),ct,ldc,compute,algo,0,0,count}};
    struct remu_blas_strides strides={stride_a,stride_b,stride_c};
    size_t scalar=gemm_scalar_size(compute,ct);
    return scalar?gemm(&call,handle,alpha,beta,scalar,&strides):CUBLAS_STATUS_NOT_SUPPORTED;
}
