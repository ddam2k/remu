/* Fixed-width local Runtime/cuBLAS compatibility messages. */
#ifndef REMU_CUDA_COMPAT_PROTOCOL_H
#define REMU_CUDA_COMPAT_PROTOCOL_H
#include <stdint.h>
#include <stddef.h>
#define REMU_COMPAT_PAYLOAD 4096
struct remu_compat_call {
    uint32_t operation, result;
    uint64_t arg[20];
    unsigned char payload[REMU_COMPAT_PAYLOAD];
};
#define REMU_COMPAT_HEADER offsetof(struct remu_compat_call, payload)
enum remu_compat_operation {
    RT_PROPERTIES = 1, RT_VERSION, RT_ATTRIBUTE, RT_PCI_ID, RT_PRIORITY_RANGE,
    RT_PEER, RT_STREAM_CREATE, RT_STREAM_DESTROY, RT_STREAM_SYNC, RT_STREAM_QUERY,
    RT_STREAM_FLAGS, RT_STREAM_PRIORITY, RT_STREAM_WAIT_EVENT, RT_EVENT_CREATE,
    RT_EVENT_DESTROY, RT_EVENT_RECORD, RT_EVENT_SYNC, RT_EVENT_QUERY, RT_EVENT_ELAPSED,
    RT_D2D_ASYNC, RT_MEMSET_ASYNC, RT_POINTER_ATTRIBUTES, RT_STREAM_CAPTURE_STATUS,
    BLAS_CREATE = 100, BLAS_DESTROY, BLAS_SET_STREAM, BLAS_GET_STREAM,
    BLAS_SET_WORKSPACE, BLAS_SET_MATH, BLAS_GET_MATH, BLAS_SET_POINTER,
    BLAS_GET_POINTER, BLAS_SET_SM_COUNT, BLAS_GET_VERSION, BLAS_SGEMM, BLAS_GEMM_EX,
    BLAS_LT_VERSION,
    DRV_PRIMARY_STATE = 200, DRV_PRIMARY_FLAGS, DRV_ADDRESS_RANGE, DRV_ADDRESS_RESERVE,
    DRV_ADDRESS_FREE, DRV_MEM_CREATE, DRV_MEM_RELEASE, DRV_MEM_MAP, DRV_MEM_UNMAP,
    DRV_MEM_SET_ACCESS, DRV_MEM_GRANULARITY, DRV_MEM_RETAIN, DRV_MEM_PROPERTIES,
    DRV_MEMSET32_ASYNC, DRV_STREAM_WRITE32
};
/* Implemented by the existing libcuda proxy. Returns a CUDA Driver result;
 * call.result is the real Runtime/cuBLAS API result on successful transport. */
int remu_cuda_compat_rpc(struct remu_compat_call *call, size_t payload_size);
int remu_cuda_load_image(const void *image, size_t size, void **module);
#endif
