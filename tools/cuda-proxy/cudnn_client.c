/* cuDNN convolution training interposition. Device pointers keep their CUDA
 * proxy values; cuDNN handles and descriptors are worker-owned identifiers. */
#define _GNU_SOURCE
#include "compat_protocol.h"
#include "cudnn_backend.h"
#include <cudnn.h>
#include <dlfcn.h>
#include <string.h>
#include <stdio.h>
#include <stdlib.h>

cudaError_t remu_runtime_ensure_context(void);

static cudnnStatus_t invoke(struct remu_compat_call *call,size_t payload,int context)
{
    if (context && remu_runtime_ensure_context()!=cudaSuccess) return CUDNN_STATUS_NOT_INITIALIZED;
    return remu_cuda_compat_rpc(call,payload)?CUDNN_STATUS_INTERNAL_ERROR:(cudnnStatus_t)call->result;
}

static uint64_t id(const void *pointer) { return (uintptr_t)pointer; }

size_t CUDNNWINAPI cudnnGetVersion(void)
{
    struct remu_compat_call call={.operation=DNN_VERSION};
    return invoke(&call,0,0)==CUDNN_STATUS_SUCCESS?(size_t)call.arg[0]:0;
}
size_t CUDNNWINAPI cudnnGetCudartVersion(void)
{
    struct remu_compat_call call={.operation=DNN_CUDART_VERSION};
    return invoke(&call,0,0)==CUDNN_STATUS_SUCCESS?(size_t)call.arg[0]:0;
}
cudnnStatus_t CUDNNWINAPI cudnnGetProperty(libraryPropertyType property,int *value)
{
    if (!value) return CUDNN_STATUS_BAD_PARAM;
    struct remu_compat_call call={.operation=DNN_PROPERTY,.arg={property}};
    cudnnStatus_t result=invoke(&call,0,0);
    if (!result) *value=(int)call.arg[0];
    return result;
}
const char *CUDNNWINAPI cudnnGetErrorString(cudnnStatus_t status)
{
    switch (status) {
    case CUDNN_STATUS_SUCCESS: return "CUDNN_STATUS_SUCCESS";
    case CUDNN_STATUS_NOT_INITIALIZED: return "CUDNN_STATUS_NOT_INITIALIZED";
    case CUDNN_STATUS_ALLOC_FAILED: return "CUDNN_STATUS_ALLOC_FAILED";
    case CUDNN_STATUS_BAD_PARAM: return "CUDNN_STATUS_BAD_PARAM";
    case CUDNN_STATUS_INTERNAL_ERROR: return "CUDNN_STATUS_INTERNAL_ERROR";
    case CUDNN_STATUS_INVALID_VALUE: return "CUDNN_STATUS_INVALID_VALUE";
    case CUDNN_STATUS_ARCH_MISMATCH: return "CUDNN_STATUS_ARCH_MISMATCH";
    case CUDNN_STATUS_MAPPING_ERROR: return "CUDNN_STATUS_MAPPING_ERROR";
    case CUDNN_STATUS_EXECUTION_FAILED: return "CUDNN_STATUS_EXECUTION_FAILED";
    case CUDNN_STATUS_NOT_SUPPORTED: return "CUDNN_STATUS_NOT_SUPPORTED";
    default: return "cuDNN proxy error";
    }
}

#define OBJECT(create,destroy,type,kind) \
cudnnStatus_t CUDNNWINAPI create(type *descriptor) \
{ \
    if (!descriptor) return CUDNN_STATUS_BAD_PARAM; \
    struct remu_compat_call call={.operation=DNN_CREATE,.arg={kind}}; \
    cudnnStatus_t result=invoke(&call,0,1); \
    if (!result) *descriptor=(type)(uintptr_t)call.arg[0]; \
    return result; \
} \
cudnnStatus_t CUDNNWINAPI destroy(type descriptor) \
{ \
    struct remu_compat_call call={.operation=DNN_DESTROY,.arg={id(descriptor),kind}}; \
    return invoke(&call,0,1); \
}
OBJECT(cudnnCreate,cudnnDestroy,cudnnHandle_t,DNN_HANDLE)
OBJECT(cudnnCreateTensorDescriptor,cudnnDestroyTensorDescriptor,cudnnTensorDescriptor_t,DNN_TENSOR)
OBJECT(cudnnCreateFilterDescriptor,cudnnDestroyFilterDescriptor,cudnnFilterDescriptor_t,DNN_FILTER)
OBJECT(cudnnCreateConvolutionDescriptor,cudnnDestroyConvolutionDescriptor,cudnnConvolutionDescriptor_t,DNN_CONV)
#undef OBJECT

cudnnStatus_t CUDNNWINAPI cudnnBackendCreateDescriptor(cudnnBackendDescriptorType_t type,cudnnBackendDescriptor_t *descriptor)
{
    if (!descriptor) return CUDNN_STATUS_BAD_PARAM;
    struct remu_compat_call call={.operation=DNN_CREATE,.arg={DNN_BACKEND,type}};
    cudnnStatus_t result=invoke(&call,0,1);
    if (!result) *descriptor=(cudnnBackendDescriptor_t)(uintptr_t)call.arg[0];
    return result;
}
cudnnStatus_t CUDNNWINAPI cudnnBackendDestroyDescriptor(cudnnBackendDescriptor_t descriptor)
{
    struct remu_compat_call call={.operation=DNN_DESTROY,.arg={id(descriptor),DNN_BACKEND}};
    return invoke(&call,0,1);
}
cudnnStatus_t CUDNNWINAPI cudnnBackendInitialize(cudnnBackendDescriptor_t descriptor)
{
    struct remu_compat_call call={.operation=DNN_BACKEND_INITIALIZE,.arg={id(descriptor)}};
    return invoke(&call,0,1);
}
cudnnStatus_t CUDNNWINAPI cudnnBackendFinalize(cudnnBackendDescriptor_t descriptor)
{
    struct remu_compat_call call={.operation=DNN_BACKEND_FINALIZE,.arg={id(descriptor)}};
    return invoke(&call,0,1);
}
cudnnStatus_t CUDNNWINAPI cudnnBackendSetAttribute(cudnnBackendDescriptor_t descriptor,
    cudnnBackendAttributeName_t name,cudnnBackendAttributeType_t type,int64_t count,const void *values)
{
    size_t width=remu_backend_element_size(type);
    if (!width || (type==CUDNN_TYPE_VOID_PTR && !remu_backend_device_pointer_attr(name))) {
        if (getenv("REMU_CUDNN_TRACE")) fprintf(stderr,"REMu cuDNN unsupported set attribute %d type %d\n",name,type);
        return CUDNN_STATUS_NOT_SUPPORTED;
    }
    if (count<0 || (uint64_t)count>REMU_COMPAT_PAYLOAD/width || (count && !values)) {
        if (getenv("REMU_CUDNN_TRACE")) fprintf(stderr,"REMu cuDNN invalid set attribute %d type %d count %lld\n",name,type,(long long)count);
        return CUDNN_STATUS_BAD_PARAM;
    }
    size_t bytes=(size_t)count*width;
    struct remu_compat_call call={.operation=DNN_BACKEND_SET,.arg={id(descriptor),name,type,count}};
    if (bytes) memcpy(call.payload,values,bytes);
    return invoke(&call,bytes,1);
}
cudnnStatus_t CUDNNWINAPI cudnnBackendGetAttribute(const cudnnBackendDescriptor_t descriptor,
    cudnnBackendAttributeName_t name,cudnnBackendAttributeType_t type,int64_t requested,int64_t *count,void *values)
{
    size_t width=remu_backend_element_size(type);
    if (!width || (type==CUDNN_TYPE_VOID_PTR && !remu_backend_device_pointer_attr(name))) {
        if (getenv("REMU_CUDNN_TRACE")) fprintf(stderr,"REMu cuDNN unsupported get attribute %d type %d\n",name,type);
        return CUDNN_STATUS_NOT_SUPPORTED;
    }
    if ((!count && !values) || requested<0 || (values && (uint64_t)requested>REMU_COMPAT_PAYLOAD/width)) {
        if (getenv("REMU_CUDNN_TRACE")) fprintf(stderr,"REMu cuDNN invalid get attribute %d type %d count %lld\n",name,type,(long long)requested);
        return CUDNN_STATUS_BAD_PARAM;
    }
    size_t bytes=values?(size_t)requested*width:0;
    struct remu_compat_call call={.operation=DNN_BACKEND_GET,.arg={id(descriptor),name,type,values?requested:0}};
    if (bytes && type==CUDNN_TYPE_BACKEND_DESCRIPTOR) memcpy(call.payload,values,bytes);
    cudnnStatus_t result=invoke(&call,bytes,1);
    if (!result) {
        if (call.arg[0]>INT64_MAX) return CUDNN_STATUS_INTERNAL_ERROR;
        if (count) *count=(int64_t)call.arg[0];
        size_t returned=call.arg[0]<(uint64_t)requested?(size_t)call.arg[0]:(size_t)requested;
        if (values && returned) memcpy(values,call.payload,returned*width);
    }
    return result;
}
cudnnStatus_t CUDNNWINAPI cudnnBackendExecute(cudnnHandle_t handle,cudnnBackendDescriptor_t plan,cudnnBackendDescriptor_t variant)
{
    struct remu_compat_call call={.operation=DNN_BACKEND_EXECUTE,.arg={id(handle),id(plan),id(variant)}};
    return invoke(&call,0,1);
}

cudnnStatus_t CUDNNWINAPI cudnnSetStream(cudnnHandle_t handle,cudaStream_t stream)
{
    struct remu_compat_call call={.operation=DNN_SET_STREAM,.arg={id(handle),id(stream)}};
    return invoke(&call,0,1);
}
cudnnStatus_t CUDNNWINAPI cudnnGetStream(cudnnHandle_t handle,cudaStream_t *stream)
{
    if (!stream) return CUDNN_STATUS_BAD_PARAM;
    struct remu_compat_call call={.operation=DNN_GET_STREAM,.arg={id(handle)}};
    cudnnStatus_t result=invoke(&call,0,1);
    if (!result) *stream=(cudaStream_t)(uintptr_t)call.arg[0];
    return result;
}

static cudnnStatus_t set_dims(unsigned operation,const void *descriptor,cudnnDataType_t type,int count,
    unsigned mode,const int *first,const int *second,const int *third)
{
    if (!first || count<=0 || count>REMU_DNN_MAX_DIMS) return CUDNN_STATUS_BAD_PARAM;
    struct remu_dnn_dims dims={0};
    memcpy(dims.first,first,count*sizeof(int));
    if (second) memcpy(dims.second,second,count*sizeof(int));
    if (third) memcpy(dims.third,third,count*sizeof(int));
    struct remu_compat_call call={.operation=operation,.arg={id(descriptor),type,count,mode}};
    memcpy(call.payload,&dims,sizeof(dims));
    return invoke(&call,sizeof(dims),1);
}
cudnnStatus_t CUDNNWINAPI cudnnSetTensorNdDescriptor(cudnnTensorDescriptor_t descriptor,cudnnDataType_t type,
    int count,const int dims[],const int strides[])
{
    if (!strides) return CUDNN_STATUS_BAD_PARAM;
    return set_dims(DNN_SET_TENSOR,descriptor,type,count,0,dims,strides,NULL);
}
cudnnStatus_t CUDNNWINAPI cudnnSetTensorNdDescriptorEx(cudnnTensorDescriptor_t descriptor,cudnnTensorFormat_t format,
    cudnnDataType_t type,int count,const int dims[])
{ return set_dims(DNN_SET_TENSOR,descriptor,type,count,format+1,dims,NULL,NULL); }
cudnnStatus_t CUDNNWINAPI cudnnSetTensor4dDescriptor(cudnnTensorDescriptor_t descriptor,cudnnTensorFormat_t format,
    cudnnDataType_t type,int n,int c,int h,int w)
{
    int dims[]={n,c,h,w};
    return cudnnSetTensorNdDescriptorEx(descriptor,format,type,4,dims);
}
cudnnStatus_t CUDNNWINAPI cudnnSetTensor4dDescriptorEx(cudnnTensorDescriptor_t descriptor,cudnnDataType_t type,
    int n,int c,int h,int w,int ns,int cs,int hs,int ws)
{
    int dims[]={n,c,h,w}, strides[]={ns,cs,hs,ws};
    return cudnnSetTensorNdDescriptor(descriptor,type,4,dims,strides);
}
cudnnStatus_t CUDNNWINAPI cudnnSetFilterNdDescriptor(cudnnFilterDescriptor_t descriptor,cudnnDataType_t type,
    cudnnTensorFormat_t format,int count,const int dims[])
{ return set_dims(DNN_SET_FILTER,descriptor,type,count,format,dims,NULL,NULL); }
cudnnStatus_t CUDNNWINAPI cudnnSetFilter4dDescriptor(cudnnFilterDescriptor_t descriptor,cudnnDataType_t type,
    cudnnTensorFormat_t format,int k,int c,int h,int w)
{
    int dims[]={k,c,h,w};
    return cudnnSetFilterNdDescriptor(descriptor,type,format,4,dims);
}
cudnnStatus_t CUDNNWINAPI cudnnGetTensorNdDescriptor(const cudnnTensorDescriptor_t descriptor,int requested,
    cudnnDataType_t *type,int *count,int dims[],int strides[])
{
    if (!type || !count || !dims || !strides || requested<=0 || requested>REMU_DNN_MAX_DIMS) return CUDNN_STATUS_BAD_PARAM;
    struct remu_compat_call call={.operation=DNN_GET_TENSOR,.arg={id(descriptor),requested}};
    struct remu_dnn_dims values;
    cudnnStatus_t result=invoke(&call,sizeof(values),1);
    if (!result) {
        *type=call.arg[0]; *count=call.arg[1]; memcpy(&values,call.payload,sizeof(values));
        memcpy(dims,values.first,requested*sizeof(int)); memcpy(strides,values.second,requested*sizeof(int));
    }
    return result;
}
cudnnStatus_t CUDNNWINAPI cudnnGetFilterNdDescriptor(const cudnnFilterDescriptor_t descriptor,int requested,
    cudnnDataType_t *type,cudnnTensorFormat_t *format,int *count,int dims[])
{
    if (!type || !format || !count || !dims || requested<=0 || requested>REMU_DNN_MAX_DIMS) return CUDNN_STATUS_BAD_PARAM;
    struct remu_compat_call call={.operation=DNN_GET_FILTER,.arg={id(descriptor),requested}};
    struct remu_dnn_dims values;
    cudnnStatus_t result=invoke(&call,sizeof(values),1);
    if (!result) {
        *type=call.arg[0]; *count=call.arg[1]; *format=call.arg[2]; memcpy(&values,call.payload,sizeof(values));
        memcpy(dims,values.first,requested*sizeof(int));
    }
    return result;
}
cudnnStatus_t CUDNNWINAPI cudnnSetConvolutionNdDescriptor(cudnnConvolutionDescriptor_t descriptor,int count,
    const int padding[],const int strides[],const int dilation[],cudnnConvolutionMode_t mode,cudnnDataType_t type)
{
    if (!strides || !dilation) return CUDNN_STATUS_BAD_PARAM;
    return set_dims(DNN_SET_CONVOLUTION,descriptor,type,count,mode,padding,strides,dilation);
}
cudnnStatus_t CUDNNWINAPI cudnnSetConvolution2dDescriptor(cudnnConvolutionDescriptor_t descriptor,
    int ph,int pw,int sh,int sw,int dh,int dw,cudnnConvolutionMode_t mode,cudnnDataType_t type)
{
    int padding[]={ph,pw}, strides[]={sh,sw}, dilation[]={dh,dw};
    return cudnnSetConvolutionNdDescriptor(descriptor,2,padding,strides,dilation,mode,type);
}
cudnnStatus_t CUDNNWINAPI cudnnSetConvolutionGroupCount(cudnnConvolutionDescriptor_t descriptor,int count)
{
    struct remu_compat_call call={.operation=DNN_SET_GROUP,.arg={id(descriptor),count}};
    return invoke(&call,0,1);
}
cudnnStatus_t CUDNNWINAPI cudnnSetConvolutionMathType(cudnnConvolutionDescriptor_t descriptor,cudnnMathType_t math)
{
    struct remu_compat_call call={.operation=DNN_SET_MATH,.arg={id(descriptor),math}};
    return invoke(&call,0,1);
}
cudnnStatus_t CUDNNWINAPI cudnnGetConvolutionMathType(cudnnConvolutionDescriptor_t descriptor,cudnnMathType_t *math)
{
    if (!math) return CUDNN_STATUS_BAD_PARAM;
    struct remu_compat_call call={.operation=DNN_GET_MATH,.arg={id(descriptor)}};
    cudnnStatus_t result=invoke(&call,0,1);
    if (!result) *math=call.arg[0];
    return result;
}

static cudnnStatus_t scaling(struct remu_compat_call *call,const void *descriptor,const void *alpha,const void *beta)
{
    if (!alpha || !beta) return CUDNN_STATUS_BAD_PARAM;
    struct remu_compat_call query={.operation=DNN_SCALE_SIZE,.arg={id(descriptor)}};
    cudnnStatus_t result=invoke(&query,0,1);
    if (result) return result;
    size_t size=query.arg[0];
    if (size!=sizeof(float) && size!=sizeof(double)) return CUDNN_STATUS_NOT_SUPPORTED;
    memcpy(call->payload,alpha,size); memcpy(call->payload+size,beta,size);
    return invoke(call,2*size,1);
}

/* The three convolution directions share an identical wire shape but use
 * distinct native algorithm and descriptor types. */
#define CONVOLUTION(direction,countfn,algfn,workspacefn,execfn,algo_type,perf_type,a_type,b_type,c_type) \
cudnnStatus_t CUDNNWINAPI countfn(cudnnHandle_t handle,int *count) \
{ \
    if (!count) return CUDNN_STATUS_BAD_PARAM; \
    struct remu_compat_call call={.operation=DNN_ALGORITHM_COUNT,.arg={id(handle),direction}}; \
    cudnnStatus_t result=invoke(&call,0,1); if (!result) *count=(int)call.arg[0]; return result; \
} \
cudnnStatus_t CUDNNWINAPI algfn(cudnnHandle_t handle,const a_type a,const b_type b, \
    const cudnnConvolutionDescriptor_t conv,const c_type c,int requested,int *returned,perf_type *perf) \
{ \
    if (!returned || !perf || requested<=0 || (unsigned)requested>REMU_COMPAT_PAYLOAD/sizeof(*perf)) return CUDNN_STATUS_BAD_PARAM; \
    struct remu_compat_call call={.operation=DNN_ALGORITHMS,.arg={id(handle),direction,id(a),id(b),id(conv),id(c),requested}}; \
    cudnnStatus_t result=invoke(&call,requested*sizeof(*perf),1); \
    if (!result) { if (call.arg[0]>(uint64_t)requested) return CUDNN_STATUS_INTERNAL_ERROR; \
        *returned=(int)call.arg[0]; memcpy(perf,call.payload,*returned*sizeof(*perf)); } return result; \
} \
cudnnStatus_t CUDNNWINAPI workspacefn(cudnnHandle_t handle,const a_type a,const b_type b, \
    const cudnnConvolutionDescriptor_t conv,const c_type c,algo_type algo,size_t *size) \
{ \
    if (!size) return CUDNN_STATUS_BAD_PARAM; \
    struct remu_compat_call call={.operation=DNN_WORKSPACE,.arg={id(handle),direction,id(a),id(b),id(conv),id(c),algo}}; \
    cudnnStatus_t result=invoke(&call,0,1); if (!result) *size=call.arg[0]; return result; \
} \
cudnnStatus_t CUDNNWINAPI execfn(cudnnHandle_t handle,const void *alpha,const a_type a,const void *ap, \
    const b_type b,const void *bp,const cudnnConvolutionDescriptor_t conv,algo_type algo,void *workspace, \
    size_t size,const void *beta,const c_type c,void *cp) \
{ \
    struct remu_compat_call call={.operation=DNN_CONVOLUTION,.arg={id(handle),direction,id(a),id(b),id(conv),id(c),algo,id(ap),id(bp),id(cp),id(workspace),size}}; \
    return scaling(&call,c,alpha,beta); \
}

CONVOLUTION(DNN_FORWARD,cudnnGetConvolutionForwardAlgorithmMaxCount,cudnnGetConvolutionForwardAlgorithm_v7,
    cudnnGetConvolutionForwardWorkspaceSize,cudnnConvolutionForward,cudnnConvolutionFwdAlgo_t,cudnnConvolutionFwdAlgoPerf_t,
    cudnnTensorDescriptor_t,cudnnFilterDescriptor_t,cudnnTensorDescriptor_t)
CONVOLUTION(DNN_BACKWARD_DATA,cudnnGetConvolutionBackwardDataAlgorithmMaxCount,cudnnGetConvolutionBackwardDataAlgorithm_v7,
    cudnnGetConvolutionBackwardDataWorkspaceSize,cudnnConvolutionBackwardData,cudnnConvolutionBwdDataAlgo_t,cudnnConvolutionBwdDataAlgoPerf_t,
    cudnnFilterDescriptor_t,cudnnTensorDescriptor_t,cudnnTensorDescriptor_t)
CONVOLUTION(DNN_BACKWARD_FILTER,cudnnGetConvolutionBackwardFilterAlgorithmMaxCount,cudnnGetConvolutionBackwardFilterAlgorithm_v7,
    cudnnGetConvolutionBackwardFilterWorkspaceSize,cudnnConvolutionBackwardFilter,cudnnConvolutionBwdFilterAlgo_t,cudnnConvolutionBwdFilterAlgoPerf_t,
    cudnnTensorDescriptor_t,cudnnTensorDescriptor_t,cudnnFilterDescriptor_t)
#undef CONVOLUTION

cudnnStatus_t CUDNNWINAPI cudnnAddTensor(cudnnHandle_t handle,const void *alpha,const cudnnTensorDescriptor_t a,
    const void *ap,const void *beta,const cudnnTensorDescriptor_t b,void *bp)
{
    struct remu_compat_call call={.operation=DNN_BIAS,.arg={id(handle),0,id(a),id(b),id(ap),id(bp)}};
    return scaling(&call,b,alpha,beta);
}
cudnnStatus_t CUDNNWINAPI cudnnConvolutionBackwardBias(cudnnHandle_t handle,const void *alpha,const cudnnTensorDescriptor_t a,
    const void *ap,const void *beta,const cudnnTensorDescriptor_t b,void *bp)
{
    struct remu_compat_call call={.operation=DNN_BIAS,.arg={id(handle),1,id(a),id(b),id(ap),id(bp)}};
    return scaling(&call,b,alpha,beta);
}
cudnnStatus_t CUDNNWINAPI cudnnTransformTensor(cudnnHandle_t handle,const void *alpha,const cudnnTensorDescriptor_t a,
    const void *ap,const void *beta,const cudnnTensorDescriptor_t b,void *bp)
{
    struct remu_compat_call call={.operation=DNN_BIAS,.arg={id(handle),2,id(a),id(b),id(ap),id(bp)}};
    return scaling(&call,b,alpha,beta);
}

static cudnnStatus_t bn_scalars(uint64_t descriptor,const void *alpha,const void *beta,unsigned char *a,unsigned char *b)
{
    if (!alpha || !beta) return CUDNN_STATUS_BAD_PARAM;
    struct remu_compat_call query={.operation=DNN_SCALE_SIZE,.arg={descriptor}};
    cudnnStatus_t result=invoke(&query,0,1);
    if (result) return result;
    size_t width=query.arg[0];
    if (width!=sizeof(float) && width!=sizeof(double)) return CUDNN_STATUS_NOT_SUPPORTED;
    memcpy(a,alpha,width); memcpy(b,beta,width);
    return CUDNN_STATUS_SUCCESS;
}
static cudnnStatus_t bn_call(unsigned operation,const struct remu_dnn_bn *bn,size_t *size)
{
    struct remu_compat_call call={.operation=operation};
    memcpy(call.payload,bn,sizeof(*bn));
    cudnnStatus_t result=invoke(&call,sizeof(*bn),1);
    if (!result && size) *size=call.arg[0];
    return result;
}
static cudnnStatus_t bn_forward(unsigned operation,struct remu_dnn_bn *bn,const void *alpha,const void *beta)
{
    cudnnStatus_t result=bn_scalars(bn->y_desc,alpha,beta,bn->alpha,bn->beta);
    return result?result:bn_call(operation,bn,NULL);
}
static cudnnStatus_t bn_backward(unsigned operation,struct remu_dnn_bn *bn,const void *alpha,const void *beta,
    const void *alpha_param,const void *beta_param)
{
    cudnnStatus_t result=bn_scalars(bn->dx_desc,alpha,beta,bn->alpha,bn->beta);
    if (!result) result=bn_scalars(bn->param_desc,alpha_param,beta_param,bn->alpha_param,bn->beta_param);
    return result?result:bn_call(operation,bn,NULL);
}

cudnnStatus_t CUDNNWINAPI cudnnDeriveBNTensorDescriptor(cudnnTensorDescriptor_t derived,
    const cudnnTensorDescriptor_t x,cudnnBatchNormMode_t mode)
{
    struct remu_compat_call call={.operation=DNN_BN_DERIVE,.arg={id(derived),id(x),mode}};
    return invoke(&call,0,1);
}
cudnnStatus_t CUDNNWINAPI cudnnBatchNormalizationForwardTraining(cudnnHandle_t handle,cudnnBatchNormMode_t mode,
    const void *alpha,const void *beta,const cudnnTensorDescriptor_t x_desc,const void *x,
    const cudnnTensorDescriptor_t y_desc,void *y,const cudnnTensorDescriptor_t param_desc,const void *scale,const void *bias,
    double average,void *running_mean,void *running_variance,double epsilon,void *saved_mean,void *saved_inv_variance)
{
    struct remu_dnn_bn bn={.handle=id(handle),.mode=mode,.x_desc=id(x_desc),.x=id(x),.y_desc=id(y_desc),.y=id(y),
        .param_desc=id(param_desc),.scale=id(scale),.bias=id(bias),.average=average,.running_mean=id(running_mean),
        .running_variance=id(running_variance),.epsilon=epsilon,.saved_mean=id(saved_mean),.saved_inv_variance=id(saved_inv_variance)};
    return bn_forward(DNN_BN_FORWARD,&bn,alpha,beta);
}
cudnnStatus_t CUDNNWINAPI cudnnBatchNormalizationForwardInference(cudnnHandle_t handle,cudnnBatchNormMode_t mode,
    const void *alpha,const void *beta,const cudnnTensorDescriptor_t x_desc,const void *x,
    const cudnnTensorDescriptor_t y_desc,void *y,const cudnnTensorDescriptor_t param_desc,const void *scale,const void *bias,
    const void *estimated_mean,const void *estimated_variance,double epsilon)
{
    struct remu_dnn_bn bn={.handle=id(handle),.mode=mode,.x_desc=id(x_desc),.x=id(x),.y_desc=id(y_desc),.y=id(y),
        .param_desc=id(param_desc),.scale=id(scale),.bias=id(bias),.running_mean=id(estimated_mean),
        .running_variance=id(estimated_variance),.epsilon=epsilon};
    return bn_forward(DNN_BN_INFERENCE,&bn,alpha,beta);
}
cudnnStatus_t CUDNNWINAPI cudnnBatchNormalizationBackward(cudnnHandle_t handle,cudnnBatchNormMode_t mode,
    const void *alpha,const void *beta,const void *alpha_param,const void *beta_param,
    const cudnnTensorDescriptor_t x_desc,const void *x,const cudnnTensorDescriptor_t dy_desc,const void *dy,
    const cudnnTensorDescriptor_t dx_desc,void *dx,const cudnnTensorDescriptor_t param_desc,const void *scale,
    void *dscale,void *dbias,double epsilon,const void *saved_mean,const void *saved_inv_variance)
{
    struct remu_dnn_bn bn={.handle=id(handle),.mode=mode,.x_desc=id(x_desc),.x=id(x),.dy_desc=id(dy_desc),.dy=id(dy),
        .dx_desc=id(dx_desc),.dx=id(dx),.param_desc=id(param_desc),.scale=id(scale),.dscale=id(dscale),.dbias=id(dbias),
        .epsilon=epsilon,.saved_mean=id(saved_mean),.saved_inv_variance=id(saved_inv_variance)};
    return bn_backward(DNN_BN_BACKWARD,&bn,alpha,beta,alpha_param,beta_param);
}
cudnnStatus_t CUDNNWINAPI cudnnGetBatchNormalizationForwardTrainingExWorkspaceSize(cudnnHandle_t handle,
    cudnnBatchNormMode_t mode,cudnnBatchNormOps_t ops,const cudnnTensorDescriptor_t x_desc,
    const cudnnTensorDescriptor_t z_desc,const cudnnTensorDescriptor_t y_desc,const cudnnTensorDescriptor_t param_desc,
    const cudnnActivationDescriptor_t activation,size_t *size)
{
    (void)z_desc; (void)activation;
    if (ops!=CUDNN_BATCHNORM_OPS_BN) return CUDNN_STATUS_NOT_SUPPORTED;
    if (!size) return CUDNN_STATUS_BAD_PARAM;
    struct remu_dnn_bn bn={.handle=id(handle),.mode=mode,.ops=ops,.x_desc=id(x_desc),.y_desc=id(y_desc),.param_desc=id(param_desc)};
    return bn_call(DNN_BN_FORWARD_WORKSPACE,&bn,size);
}
cudnnStatus_t CUDNNWINAPI cudnnGetBatchNormalizationBackwardExWorkspaceSize(cudnnHandle_t handle,
    cudnnBatchNormMode_t mode,cudnnBatchNormOps_t ops,const cudnnTensorDescriptor_t x_desc,
    const cudnnTensorDescriptor_t y_desc,const cudnnTensorDescriptor_t dy_desc,const cudnnTensorDescriptor_t dz_desc,
    const cudnnTensorDescriptor_t dx_desc,const cudnnTensorDescriptor_t param_desc,const cudnnActivationDescriptor_t activation,size_t *size)
{
    (void)dz_desc; (void)activation;
    if (ops!=CUDNN_BATCHNORM_OPS_BN) return CUDNN_STATUS_NOT_SUPPORTED;
    if (!size) return CUDNN_STATUS_BAD_PARAM;
    struct remu_dnn_bn bn={.handle=id(handle),.mode=mode,.ops=ops,.x_desc=id(x_desc),.y_desc=id(y_desc),
        .dy_desc=id(dy_desc),.dx_desc=id(dx_desc),.param_desc=id(param_desc)};
    return bn_call(DNN_BN_BACKWARD_WORKSPACE,&bn,size);
}
cudnnStatus_t CUDNNWINAPI cudnnGetBatchNormalizationTrainingExReserveSpaceSize(cudnnHandle_t handle,
    cudnnBatchNormMode_t mode,cudnnBatchNormOps_t ops,const cudnnActivationDescriptor_t activation,
    const cudnnTensorDescriptor_t x_desc,size_t *size)
{
    (void)activation;
    if (ops!=CUDNN_BATCHNORM_OPS_BN) return CUDNN_STATUS_NOT_SUPPORTED;
    if (!size) return CUDNN_STATUS_BAD_PARAM;
    struct remu_dnn_bn bn={.handle=id(handle),.mode=mode,.ops=ops,.x_desc=id(x_desc)};
    return bn_call(DNN_BN_RESERVE_SIZE,&bn,size);
}
cudnnStatus_t CUDNNWINAPI cudnnBatchNormalizationForwardTrainingEx(cudnnHandle_t handle,cudnnBatchNormMode_t mode,
    cudnnBatchNormOps_t ops,const void *alpha,const void *beta,const cudnnTensorDescriptor_t x_desc,const void *x,
    const cudnnTensorDescriptor_t z_desc,const void *z,const cudnnTensorDescriptor_t y_desc,void *y,
    const cudnnTensorDescriptor_t param_desc,const void *scale,const void *bias,double average,void *running_mean,
    void *running_variance,double epsilon,void *saved_mean,void *saved_inv_variance,cudnnActivationDescriptor_t activation,
    void *workspace,size_t workspace_size,void *reserve,size_t reserve_size)
{
    (void)z_desc; (void)z; (void)activation;
    if (ops!=CUDNN_BATCHNORM_OPS_BN) return CUDNN_STATUS_NOT_SUPPORTED;
    struct remu_dnn_bn bn={.handle=id(handle),.mode=mode,.ops=ops,.x_desc=id(x_desc),.x=id(x),.y_desc=id(y_desc),.y=id(y),
        .param_desc=id(param_desc),.scale=id(scale),.bias=id(bias),.average=average,.running_mean=id(running_mean),
        .running_variance=id(running_variance),.epsilon=epsilon,.saved_mean=id(saved_mean),.saved_inv_variance=id(saved_inv_variance),
        .workspace=id(workspace),.workspace_size=workspace_size,.reserve=id(reserve),.reserve_size=reserve_size};
    return bn_forward(DNN_BN_FORWARD_EX,&bn,alpha,beta);
}
cudnnStatus_t CUDNNWINAPI cudnnBatchNormalizationBackwardEx(cudnnHandle_t handle,cudnnBatchNormMode_t mode,
    cudnnBatchNormOps_t ops,const void *alpha,const void *beta,const void *alpha_param,const void *beta_param,
    const cudnnTensorDescriptor_t x_desc,const void *x,const cudnnTensorDescriptor_t y_desc,const void *y,
    const cudnnTensorDescriptor_t dy_desc,const void *dy,const cudnnTensorDescriptor_t dz_desc,void *dz,
    const cudnnTensorDescriptor_t dx_desc,void *dx,const cudnnTensorDescriptor_t param_desc,const void *scale,
    const void *bias,void *dscale,void *dbias,double epsilon,const void *saved_mean,const void *saved_inv_variance,
    cudnnActivationDescriptor_t activation,void *workspace,size_t workspace_size,void *reserve,size_t reserve_size)
{
    (void)dz_desc; (void)dz; (void)activation;
    if (ops!=CUDNN_BATCHNORM_OPS_BN) return CUDNN_STATUS_NOT_SUPPORTED;
    struct remu_dnn_bn bn={.handle=id(handle),.mode=mode,.ops=ops,.x_desc=id(x_desc),.x=id(x),.y_desc=id(y_desc),.y=id(y),
        .dy_desc=id(dy_desc),.dy=id(dy),.dx_desc=id(dx_desc),.dx=id(dx),.param_desc=id(param_desc),.scale=id(scale),.bias=id(bias),
        .dscale=id(dscale),.dbias=id(dbias),.epsilon=epsilon,.saved_mean=id(saved_mean),.saved_inv_variance=id(saved_inv_variance),
        .workspace=id(workspace),.workspace_size=workspace_size,.reserve=id(reserve),.reserve_size=reserve_size};
    return bn_backward(DNN_BN_BACKWARD_EX,&bn,alpha,beta,alpha_param,beta_param);
}
