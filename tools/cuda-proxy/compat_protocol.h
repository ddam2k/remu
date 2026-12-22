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
    BLAS_LT_VERSION, BLAS_SGEMM_STRIDED_BATCHED, BLAS_GEMM_STRIDED_BATCHED_EX,
    DRV_PRIMARY_STATE = 200, DRV_PRIMARY_FLAGS, DRV_ADDRESS_RANGE, DRV_ADDRESS_RESERVE,
    DRV_ADDRESS_FREE, DRV_MEM_CREATE, DRV_MEM_RELEASE, DRV_MEM_MAP, DRV_MEM_UNMAP,
    DRV_MEM_SET_ACCESS, DRV_MEM_GRANULARITY, DRV_MEM_RETAIN, DRV_MEM_PROPERTIES,
    DRV_MEMSET32_ASYNC, DRV_STREAM_WRITE32,
    DNN_VERSION = 300, DNN_CUDART_VERSION, DNN_PROPERTY, DNN_CREATE, DNN_DESTROY,
    DNN_SET_STREAM, DNN_GET_STREAM, DNN_SET_TENSOR, DNN_GET_TENSOR,
    DNN_SET_FILTER, DNN_GET_FILTER, DNN_SET_CONVOLUTION, DNN_SET_GROUP,
    DNN_SET_MATH, DNN_GET_MATH, DNN_ALGORITHM_COUNT, DNN_ALGORITHMS,
    DNN_WORKSPACE, DNN_CONVOLUTION, DNN_SCALE_SIZE, DNN_BIAS,
    DNN_BACKEND_INITIALIZE, DNN_BACKEND_FINALIZE, DNN_BACKEND_SET, DNN_BACKEND_GET,
    DNN_BACKEND_EXECUTE, DNN_BN_DERIVE, DNN_BN_FORWARD, DNN_BN_INFERENCE, DNN_BN_BACKWARD,
    DNN_BN_FORWARD_EX, DNN_BN_BACKWARD_EX, DNN_BN_FORWARD_WORKSPACE, DNN_BN_BACKWARD_WORKSPACE,
    DNN_BN_RESERVE_SIZE,
    LT_VERSION = 400, LT_CUDART_VERSION, LT_PROPERTY, LT_CREATE, LT_DESTROY,
    LT_SET_ATTR, LT_GET_ATTR, LT_HEURISTIC, LT_ALGO_IDS, LT_ALGO_INIT, LT_ALGO_CHECK,
    LT_ALGO_SET, LT_ALGO_GET, LT_ALGO_CAP, LT_SCALARS, LT_MATMUL
};
struct remu_blas_strides { int64_t a, b, c; };
enum remu_lt_object_kind { LT_HANDLE = 1, LT_MATRIX, LT_DESC, LT_PREF };
#define REMU_LT_ID_BASE 65536u
enum remu_dnn_object_kind { DNN_HANDLE = 1, DNN_TENSOR, DNN_FILTER, DNN_CONV, DNN_BACKEND };
enum remu_dnn_direction { DNN_FORWARD = 1, DNN_BACKWARD_DATA, DNN_BACKWARD_FILTER };
#define REMU_DNN_MAX_DIMS 8
struct remu_dnn_dims {
    int32_t first[REMU_DNN_MAX_DIMS], second[REMU_DNN_MAX_DIMS], third[REMU_DNN_MAX_DIMS];
};
struct remu_dnn_bn {
    uint64_t handle, x_desc, x, y_desc, y, dy_desc, dy, dx_desc, dx, param_desc;
    uint64_t scale, bias, running_mean, running_variance, saved_mean, saved_inv_variance;
    uint64_t dscale, dbias, workspace, workspace_size, reserve, reserve_size;
    uint32_t mode, ops;
    double average, epsilon;
    unsigned char alpha[8], beta[8], alpha_param[8], beta_param[8];
};
/* Implemented by the existing libcuda proxy. Returns a CUDA Driver result;
 * call.result is the real Runtime/cuBLAS API result on successful transport. */
int remu_cuda_compat_rpc(struct remu_compat_call *call, size_t payload_size);
int remu_cuda_load_image(const void *image, size_t size, void **module);
#endif
