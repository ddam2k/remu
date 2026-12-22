#ifndef REMU_BLASLT_COMPAT_H
#define REMU_BLASLT_COMPAT_H
#include <cuda.h>
#include <cuda_runtime_api.h>
#include <cublas_v2.h>
#if CUDA_VERSION < 11000
typedef cudaDataType cudaDataType_t;
typedef cudaDataType remu_lt_compute_t;
#else
typedef cublasComputeType_t remu_lt_compute_t;
#endif
#include <cublasLt.h>
#include "compat_protocol.h"

/* The SDK documents the algorithm object as serializable with the same
 * cuBLAS version. Descriptors and library handles remain worker-owned. */
struct remu_lt_matmul_data {
    cublasLtMatmulAlgo_t algorithm;
    unsigned char alpha[16], beta[16];
};

static inline size_t remu_lt_scalar_size(cudaDataType type)
{
    switch (type) {
    case CUDA_R_16F: return 2;
    case CUDA_R_32F: case CUDA_R_32I: case CUDA_C_16F: return 4;
    case CUDA_R_64F: case CUDA_C_32F: return 8;
    case CUDA_C_64F: return 16;
#if CUDA_VERSION >= 11000
    case CUDA_R_16BF: return 2;
#endif
    default: return 0;
    }
}

static inline int remu_lt_attribute_supported(enum remu_lt_object_kind kind,uint64_t attribute)
{
    if (kind==LT_MATRIX) return attribute<=CUBLASLT_MATRIX_LAYOUT_PLANE_OFFSET;
    if (kind==LT_PREF) {
#if CUDA_VERSION >= 11000
        return attribute<=CUBLASLT_MATMUL_PREF_MAX_WAVES_COUNT || attribute==CUBLASLT_MATMUL_PREF_IMPL_MASK;
#else
        return attribute<=CUBLASLT_MATMUL_PREF_EPILOGUE_MASK;
#endif
    }
    if (kind!=LT_DESC) return 0;
    if (attribute<=CUBLASLT_MATMUL_DESC_BIAS_POINTER) return 1;
#if CUDA_VERSION >= 11000
    /* These are scalar values or GPU addresses. Host object pointers such as
     * emulation descriptors and grouped-layout metadata are not forwarded. */
    switch (attribute) {
    case CUBLASLT_MATMUL_DESC_BIAS_BATCH_STRIDE: case CUBLASLT_MATMUL_DESC_EPILOGUE_AUX_POINTER:
    case CUBLASLT_MATMUL_DESC_EPILOGUE_AUX_LD: case CUBLASLT_MATMUL_DESC_EPILOGUE_AUX_BATCH_STRIDE:
    case CUBLASLT_MATMUL_DESC_ALPHA_VECTOR_BATCH_STRIDE: case CUBLASLT_MATMUL_DESC_SM_COUNT_TARGET:
    case CUBLASLT_MATMUL_DESC_A_SCALE_POINTER: case CUBLASLT_MATMUL_DESC_B_SCALE_POINTER:
    case CUBLASLT_MATMUL_DESC_C_SCALE_POINTER: case CUBLASLT_MATMUL_DESC_D_SCALE_POINTER:
    case CUBLASLT_MATMUL_DESC_AMAX_D_POINTER: case CUBLASLT_MATMUL_DESC_EPILOGUE_AUX_DATA_TYPE:
    case CUBLASLT_MATMUL_DESC_EPILOGUE_AUX_SCALE_POINTER: case CUBLASLT_MATMUL_DESC_EPILOGUE_AUX_AMAX_POINTER:
    case CUBLASLT_MATMUL_DESC_FAST_ACCUM: case CUBLASLT_MATMUL_DESC_BIAS_DATA_TYPE:
        return 1;
    }
#endif
    return 0;
}
#endif
