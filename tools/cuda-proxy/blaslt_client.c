/* cuBLASLt ABI interposition for CUDA 10.2 and CUDA 13. Descriptors are IDs;
 * algorithm values are serializable and carry no guest-local descriptor. */
#include "blaslt_compat.h"
#include <string.h>

cudaError_t remu_runtime_ensure_context(void);

static cublasStatus_t invoke(struct remu_compat_call *call,size_t payload,int context)
{
    if (context && remu_runtime_ensure_context()!=cudaSuccess) return CUBLAS_STATUS_NOT_INITIALIZED;
    return remu_cuda_compat_rpc(call,payload)?CUBLAS_STATUS_INTERNAL_ERROR:(cublasStatus_t)call->result;
}
static uint64_t id(const void *pointer) { return (uintptr_t)pointer; }

size_t CUBLASWINAPI cublasLtGetVersion(void)
{
    struct remu_compat_call call={.operation=LT_VERSION};
    return invoke(&call,0,0)==CUBLAS_STATUS_SUCCESS?(size_t)call.arg[0]:0;
}
size_t CUBLASWINAPI cublasLtGetCudartVersion(void)
{
    struct remu_compat_call call={.operation=LT_CUDART_VERSION};
    return invoke(&call,0,0)==CUBLAS_STATUS_SUCCESS?(size_t)call.arg[0]:0;
}
cublasStatus_t CUBLASWINAPI cublasLtGetProperty(libraryPropertyType property,int *value)
{
    if (!value) return CUBLAS_STATUS_INVALID_VALUE;
    struct remu_compat_call call={.operation=LT_PROPERTY,.arg={property}};
    cublasStatus_t result=invoke(&call,0,0);
    if (!result) *value=(int)call.arg[0];
    return result;
}

#define CREATE(result_type,ptr,kind,a,b,c,d) do { \
    if (!(ptr)) return CUBLAS_STATUS_INVALID_VALUE; \
    struct remu_compat_call call={.operation=LT_CREATE,.arg={kind,a,b,c,d}}; \
    cublasStatus_t status=invoke(&call,0,1); \
    if (!status) *(ptr)=(result_type)(uintptr_t)call.arg[0]; \
    return status; \
} while (0)

cublasStatus_t CUBLASWINAPI cublasLtCreate(cublasLtHandle_t *handle)
{ CREATE(cublasLtHandle_t,handle,LT_HANDLE,0,0,0,0); }
cublasStatus_t CUBLASWINAPI cublasLtMatrixLayoutCreate(cublasLtMatrixLayout_t *layout,cudaDataType type,
    uint64_t rows,uint64_t cols,int64_t ld)
{ CREATE(cublasLtMatrixLayout_t,layout,LT_MATRIX,type,rows,cols,(uint64_t)ld); }
cublasStatus_t CUBLASWINAPI cublasLtMatmulPreferenceCreate(cublasLtMatmulPreference_t *pref)
{ CREATE(cublasLtMatmulPreference_t,pref,LT_PREF,0,0,0,0); }
#if CUDA_VERSION >= 11000
cublasStatus_t CUBLASWINAPI cublasLtMatmulDescCreate(cublasLtMatmulDesc_t *desc,remu_lt_compute_t compute,cudaDataType scale)
#else
cublasStatus_t CUBLASWINAPI cublasLtMatmulDescCreate(cublasLtMatmulDesc_t *desc,remu_lt_compute_t compute)
#endif
{
#if CUDA_VERSION < 11000
    cudaDataType scale=compute;
#endif
    CREATE(cublasLtMatmulDesc_t,desc,LT_DESC,compute,scale,0,0);
}
#undef CREATE

#define DESTROY(name,type,kind) \
cublasStatus_t CUBLASWINAPI name(type object) \
{ struct remu_compat_call call={.operation=LT_DESTROY,.arg={id(object),kind}}; return invoke(&call,0,1); }
DESTROY(cublasLtDestroy,cublasLtHandle_t,LT_HANDLE)
DESTROY(cublasLtMatrixLayoutDestroy,cublasLtMatrixLayout_t,LT_MATRIX)
DESTROY(cublasLtMatmulDescDestroy,cublasLtMatmulDesc_t,LT_DESC)
DESTROY(cublasLtMatmulPreferenceDestroy,cublasLtMatmulPreference_t,LT_PREF)
#undef DESTROY

static cublasStatus_t set_attr(const void *object,enum remu_lt_object_kind kind,uint64_t attr,const void *buf,size_t bytes)
{
    if (!remu_lt_attribute_supported(kind,attr)) return CUBLAS_STATUS_NOT_SUPPORTED;
    if (!buf || !bytes || bytes>REMU_COMPAT_PAYLOAD) return CUBLAS_STATUS_INVALID_VALUE;
    struct remu_compat_call call={.operation=LT_SET_ATTR,.arg={id(object),kind,attr,bytes}};
    memcpy(call.payload,buf,bytes);
    return invoke(&call,bytes,1);
}
static cublasStatus_t get_attr(const void *object,enum remu_lt_object_kind kind,uint64_t attr,void *buf,size_t bytes,size_t *written)
{
    if (!remu_lt_attribute_supported(kind,attr)) return CUBLAS_STATUS_NOT_SUPPORTED;
    if ((bytes && !buf) || (!bytes && !written) || bytes>REMU_COMPAT_PAYLOAD) return CUBLAS_STATUS_INVALID_VALUE;
    struct remu_compat_call call={.operation=LT_GET_ATTR,.arg={id(object),kind,attr,bytes}};
    cublasStatus_t result=invoke(&call,bytes,1);
    if (!result) {
        size_t actual=call.arg[0];
        if (bytes && actual>bytes) return CUBLAS_STATUS_INTERNAL_ERROR;
        if (bytes && actual) memcpy(buf,call.payload,actual);
        if (written) *written=actual;
    }
    return result;
}
#define ATTRS(set,get,type,attr_type,kind) \
cublasStatus_t CUBLASWINAPI set(type object,attr_type attr,const void *buf,size_t size) \
{ return set_attr(object,kind,attr,buf,size); } \
cublasStatus_t CUBLASWINAPI get(type object,attr_type attr,void *buf,size_t size,size_t *written) \
{ return get_attr(object,kind,attr,buf,size,written); }
ATTRS(cublasLtMatrixLayoutSetAttribute,cublasLtMatrixLayoutGetAttribute,cublasLtMatrixLayout_t,cublasLtMatrixLayoutAttribute_t,LT_MATRIX)
ATTRS(cublasLtMatmulDescSetAttribute,cublasLtMatmulDescGetAttribute,cublasLtMatmulDesc_t,cublasLtMatmulDescAttributes_t,LT_DESC)
ATTRS(cublasLtMatmulPreferenceSetAttribute,cublasLtMatmulPreferenceGetAttribute,cublasLtMatmulPreference_t,cublasLtMatmulPreferenceAttributes_t,LT_PREF)
#undef ATTRS

cublasStatus_t CUBLASWINAPI cublasLtMatmulAlgoGetHeuristic(cublasLtHandle_t handle,cublasLtMatmulDesc_t op,
    cublasLtMatrixLayout_t a,cublasLtMatrixLayout_t b,cublasLtMatrixLayout_t c,cublasLtMatrixLayout_t d,
    cublasLtMatmulPreference_t pref,int requested,cublasLtMatmulHeuristicResult_t *results,int *returned)
{
    if (!results || !returned || requested<=0 || (size_t)requested>REMU_COMPAT_PAYLOAD/sizeof(*results)) return CUBLAS_STATUS_INVALID_VALUE;
    struct remu_compat_call call={.operation=LT_HEURISTIC,.arg={id(handle),id(op),id(a),id(b),id(c),id(d),id(pref),requested}};
    cublasStatus_t status=invoke(&call,(size_t)requested*sizeof(*results),1);
    if (!status) {
        if (call.arg[0]>(uint64_t)requested) return CUBLAS_STATUS_INTERNAL_ERROR;
        *returned=(int)call.arg[0]; memcpy(results,call.payload,*returned*sizeof(*results));
    }
    return status;
}
cublasStatus_t CUBLASWINAPI cublasLtMatmulAlgoGetIds(cublasLtHandle_t handle,remu_lt_compute_t compute,cudaDataType_t scale,
    cudaDataType_t a,cudaDataType_t b,cudaDataType_t c,cudaDataType_t d,int requested,int *ids,int *returned)
{
    if (!ids || !returned || requested<=0 || (size_t)requested>REMU_COMPAT_PAYLOAD/sizeof(*ids)) return CUBLAS_STATUS_INVALID_VALUE;
    struct remu_compat_call call={.operation=LT_ALGO_IDS,.arg={id(handle),compute,scale,a,b,c,d,requested}};
    cublasStatus_t status=invoke(&call,(size_t)requested*sizeof(*ids),1);
    if (!status) {
        if (call.arg[0]>(uint64_t)requested) return CUBLAS_STATUS_INTERNAL_ERROR;
        *returned=(int)call.arg[0]; memcpy(ids,call.payload,*returned*sizeof(*ids));
    }
    return status;
}
cublasStatus_t CUBLASWINAPI cublasLtMatmulAlgoInit(cublasLtHandle_t handle,remu_lt_compute_t compute,cudaDataType_t scale,
    cudaDataType_t a,cudaDataType_t b,cudaDataType_t c,cudaDataType_t d,int algo_id,cublasLtMatmulAlgo_t *algo)
{
    if (!algo) return CUBLAS_STATUS_INVALID_VALUE;
    struct remu_compat_call call={.operation=LT_ALGO_INIT,.arg={id(handle),compute,scale,a,b,c,d,algo_id}};
    cublasStatus_t status=invoke(&call,sizeof(*algo),1);
    if (!status) memcpy(algo,call.payload,sizeof(*algo));
    return status;
}
cublasStatus_t CUBLASWINAPI cublasLtMatmulAlgoCheck(cublasLtHandle_t handle,cublasLtMatmulDesc_t op,
    cublasLtMatrixLayout_t a,cublasLtMatrixLayout_t b,cublasLtMatrixLayout_t c,cublasLtMatrixLayout_t d,
    const cublasLtMatmulAlgo_t *algo,cublasLtMatmulHeuristicResult_t *result)
{
    if (!algo || !result) return CUBLAS_STATUS_INVALID_VALUE;
    struct remu_compat_call call={.operation=LT_ALGO_CHECK,.arg={id(handle),id(op),id(a),id(b),id(c),id(d)}};
    memcpy(call.payload,algo,sizeof(*algo));
    cublasStatus_t status=invoke(&call,sizeof(*result),1);
    if (!status) memcpy(result,call.payload,sizeof(*result));
    return status;
}
cublasStatus_t CUBLASWINAPI cublasLtMatmulAlgoConfigSetAttribute(cublasLtMatmulAlgo_t *algo,
    cublasLtMatmulAlgoConfigAttributes_t attr,const void *buf,size_t size)
{
    if (!algo || !buf || !size || size>REMU_COMPAT_PAYLOAD-sizeof(*algo)) return CUBLAS_STATUS_INVALID_VALUE;
    struct remu_compat_call call={.operation=LT_ALGO_SET,.arg={attr,size}};
    memcpy(call.payload,algo,sizeof(*algo)); memcpy(call.payload+sizeof(*algo),buf,size);
    cublasStatus_t status=invoke(&call,sizeof(*algo)+size,1);
    if (!status) memcpy(algo,call.payload,sizeof(*algo));
    return status;
}
static cublasStatus_t algo_get(unsigned operation,const cublasLtMatmulAlgo_t *algo,uint64_t attr,void *buf,size_t size,size_t *written)
{
    if (!algo || (size && !buf) || (!size && !written) || size>REMU_COMPAT_PAYLOAD-sizeof(*algo)) return CUBLAS_STATUS_INVALID_VALUE;
    struct remu_compat_call call={.operation=operation,.arg={attr,size}};
    memcpy(call.payload,algo,sizeof(*algo));
    cublasStatus_t status=invoke(&call,sizeof(*algo)+size,1);
    if (!status) {
        size_t actual=call.arg[0];
        if (size && actual>size) return CUBLAS_STATUS_INTERNAL_ERROR;
        if (size && actual) memcpy(buf,call.payload+sizeof(*algo),actual);
        if (written) *written=actual;
    }
    return status;
}
cublasStatus_t CUBLASWINAPI cublasLtMatmulAlgoConfigGetAttribute(const cublasLtMatmulAlgo_t *algo,
    cublasLtMatmulAlgoConfigAttributes_t attr,void *buf,size_t size,size_t *written)
{ return algo_get(LT_ALGO_GET,algo,attr,buf,size,written); }
cublasStatus_t CUBLASWINAPI cublasLtMatmulAlgoCapGetAttribute(const cublasLtMatmulAlgo_t *algo,
    cublasLtMatmulAlgoCapAttributes_t attr,void *buf,size_t size,size_t *written)
{ return algo_get(LT_ALGO_CAP,algo,attr,buf,size,written); }

cublasStatus_t CUBLASWINAPI cublasLtMatmul(cublasLtHandle_t handle,cublasLtMatmulDesc_t op,
    const void *alpha,const void *a,cublasLtMatrixLayout_t a_desc,const void *b,cublasLtMatrixLayout_t b_desc,
    const void *beta,const void *c,cublasLtMatrixLayout_t c_desc,void *d,cublasLtMatrixLayout_t d_desc,
    const cublasLtMatmulAlgo_t *algo,void *workspace,size_t workspace_size,cudaStream_t stream)
{
    if (!alpha || !beta) return CUBLAS_STATUS_INVALID_VALUE;
    struct remu_compat_call query={.operation=LT_SCALARS,.arg={id(op)}};
    cublasStatus_t result=invoke(&query,0,1);
    if (result) return result;
    struct remu_lt_matmul_data data={0};
    size_t width=query.arg[1];
    uint64_t mode=query.arg[0];
    if (!width || width>sizeof(data.alpha)) return CUBLAS_STATUS_NOT_SUPPORTED;
    struct remu_compat_call call={.operation=LT_MATMUL,.arg={id(handle),id(op),id(a),id(a_desc),id(b),id(b_desc),
        id(c),id(c_desc),id(d),id(d_desc),id(workspace),workspace_size,id(stream),algo!=NULL,0,0,width,mode}};
    if (mode==CUBLASLT_POINTER_MODE_HOST) {
        memcpy(data.alpha,alpha,width); memcpy(data.beta,beta,width);
    } else if (mode==CUBLASLT_POINTER_MODE_DEVICE) {
        call.arg[14]=id(alpha); call.arg[15]=id(beta);
    } else return CUBLAS_STATUS_NOT_SUPPORTED;
    if (algo) data.algorithm=*algo;
    memcpy(call.payload,&data,sizeof(data));
    return invoke(&call,sizeof(data),1);
}
