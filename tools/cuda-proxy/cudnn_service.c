/* Native cuDNN objects are owned by a single CUDA worker. Guest handles are
 * session-local identifiers. Only GPU addresses and fixed-width data cross RPC. */
#include "cudnn_service.h"
#include "cudnn_backend.h"
#include <cudnn.h>
#include <dlfcn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define MAX_OBJECTS 4096
struct dnn_object {
    uint64_t id, stream;
    enum remu_dnn_object_kind kind;
    void *native;
    cudnnDataType_t data_type;
    cudnnBackendDescriptorType_t backend_type;
    struct dnn_object *next;
};
struct remu_cudnn_session {
    void *library;
    struct dnn_object *objects;
    uint64_t next_id;
    unsigned count, reported;
};

#define DNN(name, ...) ({ __typeof__(&name) fn=dlsym(s->library,#name); \
    fn ? fn(__VA_ARGS__) : CUDNN_STATUS_NOT_SUPPORTED; })
#define RETURN(name, ...) do { call->result=DNN(name,__VA_ARGS__); return 0; } while (0)
#define ARG(i) call->arg[i]
#define PTR(i) ((void *)(uintptr_t)ARG(i))

static struct dnn_object *find(struct remu_cudnn_session *s,uint64_t id,enum remu_dnn_object_kind kind)
{
    for (struct dnn_object *object=s->objects;object;object=object->next)
        if (object->id==id && (!kind || object->kind==kind)) return object;
    return NULL;
}

static cudnnStatus_t create_object(struct remu_cudnn_session *s,struct dnn_object *object)
{
#define CREATE(kind,type,fn) case kind: { type native=NULL; cudnnStatus_t status=DNN(fn,&native); object->native=native; return status; }
    switch (object->kind) {
    CREATE(DNN_HANDLE,cudnnHandle_t,cudnnCreate)
    CREATE(DNN_TENSOR,cudnnTensorDescriptor_t,cudnnCreateTensorDescriptor)
    CREATE(DNN_FILTER,cudnnFilterDescriptor_t,cudnnCreateFilterDescriptor)
    CREATE(DNN_CONV,cudnnConvolutionDescriptor_t,cudnnCreateConvolutionDescriptor)
    case DNN_BACKEND: {
        cudnnBackendDescriptor_t native=NULL;
        cudnnStatus_t status=DNN(cudnnBackendCreateDescriptor,object->backend_type,&native);
        object->native=native;
        return status;
    }
    default: return CUDNN_STATUS_BAD_PARAM;
    }
#undef CREATE
}

static cudnnStatus_t destroy_object(struct remu_cudnn_session *s,struct dnn_object *object)
{
    switch (object->kind) {
    case DNN_HANDLE: return DNN(cudnnDestroy,object->native);
    case DNN_TENSOR: return DNN(cudnnDestroyTensorDescriptor,object->native);
    case DNN_FILTER: return DNN(cudnnDestroyFilterDescriptor,object->native);
    case DNN_CONV: return DNN(cudnnDestroyConvolutionDescriptor,object->native);
    case DNN_BACKEND: return DNN(cudnnBackendDestroyDescriptor,object->native);
    default: return CUDNN_STATUS_BAD_PARAM;
    }
}

static unsigned scale_size(const struct dnn_object *object)
{
    switch (object->data_type) {
    case CUDNN_DATA_DOUBLE: return sizeof(double);
    case CUDNN_DATA_FLOAT: case CUDNN_DATA_HALF: case CUDNN_DATA_BFLOAT16: return sizeof(float);
    default: return 0;
    }
}

static uint64_t native_id(struct remu_cudnn_session *s,void *pointer,enum remu_dnn_object_kind kind)
{
    for (struct dnn_object *object=s->objects;object;object=object->next)
        if (object->native==pointer && object->kind==kind) return object->id;
    return 0;
}

static int backend_attribute(struct remu_cudnn_session *s,struct dnn_object *object,
    struct remu_compat_call *call,size_t payload)
{
    cudnnBackendAttributeName_t name=ARG(1);
    cudnnBackendAttributeType_t type=ARG(2);
    uint64_t count=ARG(3);
    size_t width=remu_backend_element_size(type);
    if (!width || count>REMU_COMPAT_PAYLOAD/width || payload!=count*width) return 0;
    if (type==CUDNN_TYPE_VOID_PTR && !remu_backend_device_pointer_attr(name)) {
        call->result=CUDNN_STATUS_NOT_SUPPORTED; return 0;
    }
    enum remu_dnn_object_kind kind=type==CUDNN_TYPE_HANDLE?DNN_HANDLE:
        type==CUDNN_TYPE_BACKEND_DESCRIPTOR?DNN_BACKEND:0;
    /* Native getAttribute expects pre-created output descriptors for descriptor
     * arrays. Translate those IDs as well as all input handle arrays. */
    union { void *pointers[REMU_COMPAT_PAYLOAD/sizeof(void *)]; unsigned char bytes[REMU_COMPAT_PAYLOAD]; } values;
    memcpy(values.bytes,call->payload,payload);
    if (kind && (call->operation==DNN_BACKEND_SET || kind==DNN_BACKEND)) {
        for (size_t i=0;i<count;++i) {
            uint64_t id;
            memcpy(&id,call->payload+i*sizeof(id),sizeof(id));
            struct dnn_object *child=find(s,id,kind);
            if (!child) return 0;
            values.pointers[i]=child->native;
        }
    }
    if (call->operation==DNN_BACKEND_SET)
        RETURN(cudnnBackendSetAttribute,object->native,name,type,(int64_t)count,count?values.bytes:NULL);
    int64_t actual=0;
    call->result=DNN(cudnnBackendGetAttribute,object->native,name,type,(int64_t)count,&actual,count?values.bytes:NULL);
    if (call->result) return 0;
    if (actual<0) { call->result=CUDNN_STATUS_INTERNAL_ERROR; return 0; }
    size_t returned=(uint64_t)actual<count?(size_t)actual:(size_t)count;
    if (kind) {
        for (size_t i=0;i<returned;++i) {
            uint64_t id=native_id(s,values.pointers[i],kind);
            if (!id && values.pointers[i]) { call->result=CUDNN_STATUS_NOT_SUPPORTED; return 0; }
            memcpy(call->payload+i*sizeof(id),&id,sizeof(id));
        }
    } else memcpy(call->payload,values.bytes,returned*width);
    ARG(0)=actual;
    return 0;
}

static int batchnorm(struct remu_cudnn_session *s,struct remu_compat_call *call,size_t payload)
{
    struct remu_dnn_bn bn;
    if (payload!=sizeof(bn)) return 0;
    memcpy(&bn,call->payload,sizeof(bn));
    if (bn.ops!=CUDNN_BATCHNORM_OPS_BN) { call->result=CUDNN_STATUS_NOT_SUPPORTED; return 0; }
    struct dnn_object *handle=find(s,bn.handle,DNN_HANDLE),*x=find(s,bn.x_desc,DNN_TENSOR);
    struct dnn_object *y=find(s,bn.y_desc,DNN_TENSOR),*dy=find(s,bn.dy_desc,DNN_TENSOR);
    struct dnn_object *dx=find(s,bn.dx_desc,DNN_TENSOR),*param=find(s,bn.param_desc,DNN_TENSOR);
    if (!handle || !x || (bn.y_desc && !y) || (bn.dy_desc && !dy) || (bn.dx_desc && !dx) ||
        (bn.param_desc && !param)) return 0;
    void *h=handle->native,*xd=x->native,*yd=y?y->native:NULL,*dyd=dy?dy->native:NULL;
    void *dxd=dx?dx->native:NULL,*pd=param?param->native:NULL;
    cudnnBatchNormMode_t mode=bn.mode;
    cudnnBatchNormOps_t ops=bn.ops;
    size_t size;
#define P(field) ((void *)(uintptr_t)bn.field)
    switch (call->operation) {
    case DNN_BN_FORWARD_WORKSPACE:
        if (!yd || !pd) return 0;
        call->result=DNN(cudnnGetBatchNormalizationForwardTrainingExWorkspaceSize,h,mode,ops,xd,NULL,yd,pd,NULL,&size);
        if (!call->result) ARG(0)=size;
        return 0;
    case DNN_BN_BACKWARD_WORKSPACE:
        if (!dyd || !dxd || !pd) return 0;
        call->result=DNN(cudnnGetBatchNormalizationBackwardExWorkspaceSize,h,mode,ops,xd,yd,dyd,NULL,dxd,pd,NULL,&size);
        if (!call->result) ARG(0)=size;
        return 0;
    case DNN_BN_RESERVE_SIZE:
        call->result=DNN(cudnnGetBatchNormalizationTrainingExReserveSpaceSize,h,mode,ops,NULL,xd,&size);
        if (!call->result) ARG(0)=size;
        return 0;
    case DNN_BN_FORWARD:
        if (!yd || !pd) return 0;
        call->result=DNN(cudnnBatchNormalizationForwardTraining,h,mode,bn.alpha,bn.beta,xd,P(x),yd,P(y),pd,
            P(scale),P(bias),bn.average,P(running_mean),P(running_variance),bn.epsilon,P(saved_mean),P(saved_inv_variance));
        break;
    case DNN_BN_FORWARD_EX:
        if (!yd || !pd) return 0;
        call->result=DNN(cudnnBatchNormalizationForwardTrainingEx,h,mode,ops,bn.alpha,bn.beta,xd,P(x),NULL,NULL,yd,P(y),pd,
            P(scale),P(bias),bn.average,P(running_mean),P(running_variance),bn.epsilon,P(saved_mean),P(saved_inv_variance),
            NULL,P(workspace),bn.workspace_size,P(reserve),bn.reserve_size);
        break;
    case DNN_BN_INFERENCE:
        if (!yd || !pd) return 0;
        call->result=DNN(cudnnBatchNormalizationForwardInference,h,mode,bn.alpha,bn.beta,xd,P(x),yd,P(y),pd,
            P(scale),P(bias),P(running_mean),P(running_variance),bn.epsilon);
        break;
    case DNN_BN_BACKWARD:
        if (!dyd || !dxd || !pd) return 0;
        call->result=DNN(cudnnBatchNormalizationBackward,h,mode,bn.alpha,bn.beta,bn.alpha_param,bn.beta_param,
            xd,P(x),dyd,P(dy),dxd,P(dx),pd,P(scale),P(dscale),P(dbias),bn.epsilon,P(saved_mean),P(saved_inv_variance));
        break;
    case DNN_BN_BACKWARD_EX:
        if (!dyd || !dxd || !pd) return 0;
        call->result=DNN(cudnnBatchNormalizationBackwardEx,h,mode,ops,bn.alpha,bn.beta,bn.alpha_param,bn.beta_param,
            xd,P(x),yd,P(y),dyd,P(dy),NULL,NULL,dxd,P(dx),pd,P(scale),P(bias),P(dscale),P(dbias),
            bn.epsilon,P(saved_mean),P(saved_inv_variance),NULL,P(workspace),bn.workspace_size,P(reserve),bn.reserve_size);
        break;
    }
#undef P
    if (!call->result) {
        unsigned bit=call->operation==DNN_BN_INFERENCE?128u:
            (call->operation==DNN_BN_BACKWARD || call->operation==DNN_BN_BACKWARD_EX)?64u:32u;
        if (!(s->reported&bit)) {
            fprintf(stderr,"REMu cuDNN BatchNorm %s completed\n",bit==128u?"inference":bit==64u?"backward":"forward-training");
            s->reported|=bit;
        }
    }
    return 0;
}

static int convolution(struct remu_cudnn_session *s,struct remu_compat_call *call,size_t payload)
{
    unsigned direction=ARG(1);
    if (direction<DNN_FORWARD || direction>DNN_BACKWARD_FILTER) return 0;
    struct dnn_object *handle=find(s,ARG(0),DNN_HANDLE);
    struct dnn_object *a=find(s,ARG(2),direction==DNN_BACKWARD_DATA?DNN_FILTER:DNN_TENSOR);
    struct dnn_object *b=find(s,ARG(3),direction==DNN_FORWARD?DNN_FILTER:DNN_TENSOR);
    struct dnn_object *conv=find(s,ARG(4),DNN_CONV);
    struct dnn_object *c=find(s,ARG(5),direction==DNN_BACKWARD_FILTER?DNN_FILTER:DNN_TENSOR);
    if (!handle || !a || !b || !conv || !c) return 0;
    int returned=0;
    size_t bytes;
    if (call->operation==DNN_ALGORITHMS) {
#define ALG(dir,type,fn) case dir: \
        if (!ARG(6) || ARG(6)>REMU_COMPAT_PAYLOAD/sizeof(type) || payload!=ARG(6)*sizeof(type)) return 0; \
        call->result=DNN(fn,handle->native,a->native,b->native,conv->native,c->native,(int)ARG(6),&returned,(type *)call->payload); break
        switch (direction) {
        ALG(DNN_FORWARD,cudnnConvolutionFwdAlgoPerf_t,cudnnGetConvolutionForwardAlgorithm_v7);
        ALG(DNN_BACKWARD_DATA,cudnnConvolutionBwdDataAlgoPerf_t,cudnnGetConvolutionBackwardDataAlgorithm_v7);
        ALG(DNN_BACKWARD_FILTER,cudnnConvolutionBwdFilterAlgoPerf_t,cudnnGetConvolutionBackwardFilterAlgorithm_v7);
        }
#undef ALG
        if (!call->result) ARG(0)=returned;
        return 0;
    }
    if (call->operation==DNN_WORKSPACE) {
        if (direction==DNN_FORWARD) call->result=DNN(cudnnGetConvolutionForwardWorkspaceSize,
            handle->native,a->native,b->native,conv->native,c->native,(cudnnConvolutionFwdAlgo_t)ARG(6),&bytes);
        else if (direction==DNN_BACKWARD_DATA) call->result=DNN(cudnnGetConvolutionBackwardDataWorkspaceSize,
            handle->native,a->native,b->native,conv->native,c->native,(cudnnConvolutionBwdDataAlgo_t)ARG(6),&bytes);
        else call->result=DNN(cudnnGetConvolutionBackwardFilterWorkspaceSize,
            handle->native,a->native,b->native,conv->native,c->native,(cudnnConvolutionBwdFilterAlgo_t)ARG(6),&bytes);
        if (!call->result) ARG(0)=bytes;
        return 0;
    }
    unsigned scalar=scale_size(c);
    if (!scalar || payload!=2*scalar) return 0;
    const void *alpha=call->payload,*beta=call->payload+scalar;
    if (direction==DNN_FORWARD) call->result=DNN(cudnnConvolutionForward,handle->native,alpha,
        a->native,PTR(7),b->native,PTR(8),conv->native,(cudnnConvolutionFwdAlgo_t)ARG(6),PTR(10),ARG(11),beta,c->native,PTR(9));
    else if (direction==DNN_BACKWARD_DATA) call->result=DNN(cudnnConvolutionBackwardData,handle->native,alpha,
        a->native,PTR(7),b->native,PTR(8),conv->native,(cudnnConvolutionBwdDataAlgo_t)ARG(6),PTR(10),ARG(11),beta,c->native,PTR(9));
    else call->result=DNN(cudnnConvolutionBackwardFilter,handle->native,alpha,
        a->native,PTR(7),b->native,PTR(8),conv->native,(cudnnConvolutionBwdFilterAlgo_t)ARG(6),PTR(10),ARG(11),beta,c->native,PTR(9));
    if (!call->result && !(s->reported & (1u<<direction))) {
        static const char *names[]={NULL,"forward","backward-data","backward-filter"};
        fprintf(stderr,"REMu cuDNN convolution %s completed\n",names[direction]);
        s->reported|=1u<<direction;
    }
    return 0;
}

int remu_cudnn_dispatch(struct remu_cudnn_session **session,struct remu_compat_session *compat,
    struct remu_compat_call *call,size_t payload,int has_context)
{
    call->result=CUDNN_STATUS_BAD_PARAM;
    if (!*session) {
        const char *path=getenv("REMU_CUDNN_LIBRARY");
        if (!path || !*path) { call->result=CUDNN_STATUS_NOT_INITIALIZED; return 0; }
        struct remu_cudnn_session *s=calloc(1,sizeof(*s));
        if (!s) { call->result=CUDNN_STATUS_ALLOC_FAILED; return 0; }
        s->library=dlopen(path,RTLD_NOW|RTLD_LOCAL);
        if (!s->library) {
            fprintf(stderr,"REMu cuDNN library: %s\n",dlerror()); free(s);
            call->result=CUDNN_STATUS_NOT_INITIALIZED; return 0;
        }
        *session=s;
    }
    struct remu_cudnn_session *s=*session;
    if (call->operation==DNN_VERSION || call->operation==DNN_CUDART_VERSION) {
        size_t (*fn)(void)=dlsym(s->library,call->operation==DNN_VERSION?"cudnnGetVersion":"cudnnGetCudartVersion");
        call->result=fn?CUDNN_STATUS_SUCCESS:CUDNN_STATUS_NOT_SUPPORTED;
        if (fn) ARG(0)=fn();
        return 0;
    }
    if (call->operation==DNN_PROPERTY) {
        int value;
        call->result=DNN(cudnnGetProperty,(libraryPropertyType)ARG(0),&value);
        if (!call->result) ARG(0)=value;
        return 0;
    }
    if (!has_context) { call->result=CUDNN_STATUS_NOT_INITIALIZED; return 0; }
    if (call->operation==DNN_CREATE) {
        if (s->count>=MAX_OBJECTS || s->next_id==UINT64_MAX) { call->result=CUDNN_STATUS_ALLOC_FAILED; return 0; }
        struct dnn_object *object=calloc(1,sizeof(*object));
        if (!object) { call->result=CUDNN_STATUS_ALLOC_FAILED; return 0; }
        object->kind=ARG(0);
        object->backend_type=ARG(1);
        call->result=create_object(s,object);
        if (call->result) free(object);
        else { object->id=++s->next_id; object->next=s->objects; s->objects=object; ++s->count; ARG(0)=object->id; }
        return 0;
    }
    if (call->operation==DNN_DESTROY) {
        struct dnn_object **link=&s->objects;
        while (*link && (*link)->id!=ARG(0)) link=&(*link)->next;
        if (!*link || (*link)->kind!=ARG(1)) return 0;
        struct dnn_object *object=*link;
        call->result=destroy_object(s,object);
        if (!call->result) { *link=object->next; free(object); --s->count; }
        return 0;
    }
    if (call->operation==DNN_ALGORITHMS || call->operation==DNN_WORKSPACE || call->operation==DNN_CONVOLUTION)
        return convolution(s,call,payload);
    if (call->operation>=DNN_BN_FORWARD && call->operation<=DNN_BN_RESERVE_SIZE)
        return batchnorm(s,call,payload);
    struct dnn_object *object=find(s,ARG(0),0);
    if (!object) return 0;
    struct remu_dnn_dims dims;
    int count;
    cudnnDataType_t type;
    cudnnTensorFormat_t format;
    switch (call->operation) {
    case DNN_BN_DERIVE: {
        struct dnn_object *input=find(s,ARG(1),DNN_TENSOR);
        if (object->kind!=DNN_TENSOR || !input) return 0;
        call->result=DNN(cudnnDeriveBNTensorDescriptor,object->native,input->native,(cudnnBatchNormMode_t)ARG(2));
        if (!call->result) {
            struct remu_dnn_dims values;
            call->result=DNN(cudnnGetTensorNdDescriptor,object->native,REMU_DNN_MAX_DIMS,&type,&count,values.first,values.second);
            if (!call->result) object->data_type=type;
        }
        return 0;
    }
    case DNN_BACKEND_INITIALIZE:
        if (object->kind==DNN_BACKEND) RETURN(cudnnBackendInitialize,object->native);
        return 0;
    case DNN_BACKEND_FINALIZE:
        if (object->kind==DNN_BACKEND) RETURN(cudnnBackendFinalize,object->native);
        return 0;
    case DNN_BACKEND_SET:
    case DNN_BACKEND_GET:
        if (object->kind==DNN_BACKEND) return backend_attribute(s,object,call,payload);
        return 0;
    case DNN_BACKEND_EXECUTE: {
        struct dnn_object *plan=find(s,ARG(1),DNN_BACKEND),*variant=find(s,ARG(2),DNN_BACKEND);
        if (object->kind!=DNN_HANDLE || !plan || !variant) return 0;
        call->result=DNN(cudnnBackendExecute,object->native,plan->native,variant->native);
        if (!call->result && !(s->reported & 16u)) {
            fprintf(stderr,"REMu cuDNN graph execution completed\n"); s->reported|=16u;
        }
        return 0;
    }
    case DNN_SET_STREAM: {
        void *stream;
        if (object->kind!=DNN_HANDLE || !remu_compat_stream(compat,ARG(1),&stream)) return 0;
        call->result=DNN(cudnnSetStream,object->native,stream);
        if (!call->result) object->stream=ARG(1);
        return 0;
    }
    case DNN_GET_STREAM:
        if (object->kind==DNN_HANDLE) { call->result=CUDNN_STATUS_SUCCESS; ARG(0)=object->stream; }
        return 0;
    case DNN_SET_TENSOR:
    case DNN_SET_FILTER:
    case DNN_SET_CONVOLUTION:
        if (payload!=sizeof(dims) || !ARG(2) || ARG(2)>REMU_DNN_MAX_DIMS) return 0;
        memcpy(&dims,call->payload,sizeof(dims));
        if (call->operation==DNN_SET_TENSOR && object->kind==DNN_TENSOR) {
            if (ARG(3)) call->result=DNN(cudnnSetTensorNdDescriptorEx,object->native,(cudnnTensorFormat_t)(ARG(3)-1),
                (cudnnDataType_t)ARG(1),(int)ARG(2),dims.first);
            else call->result=DNN(cudnnSetTensorNdDescriptor,object->native,(cudnnDataType_t)ARG(1),(int)ARG(2),dims.first,dims.second);
        } else if (call->operation==DNN_SET_FILTER && object->kind==DNN_FILTER)
            call->result=DNN(cudnnSetFilterNdDescriptor,object->native,(cudnnDataType_t)ARG(1),(cudnnTensorFormat_t)ARG(3),(int)ARG(2),dims.first);
        else if (call->operation==DNN_SET_CONVOLUTION && object->kind==DNN_CONV)
            call->result=DNN(cudnnSetConvolutionNdDescriptor,object->native,(int)ARG(2),dims.first,dims.second,dims.third,(cudnnConvolutionMode_t)ARG(3),(cudnnDataType_t)ARG(1));
        if (!call->result) object->data_type=ARG(1);
        return 0;
    case DNN_GET_TENSOR:
    case DNN_GET_FILTER:
        if (payload!=sizeof(dims) || !ARG(1) || ARG(1)>REMU_DNN_MAX_DIMS) return 0;
        memset(&dims,0,sizeof(dims));
        if (call->operation==DNN_GET_TENSOR && object->kind==DNN_TENSOR)
            call->result=DNN(cudnnGetTensorNdDescriptor,object->native,(int)ARG(1),&type,&count,dims.first,dims.second);
        else if (call->operation==DNN_GET_FILTER && object->kind==DNN_FILTER) {
            call->result=DNN(cudnnGetFilterNdDescriptor,object->native,(int)ARG(1),&type,&format,&count,dims.first);
            if (!call->result) ARG(2)=format;
        }
        if (!call->result) { ARG(0)=type; ARG(1)=count; memcpy(call->payload,&dims,sizeof(dims)); }
        return 0;
    case DNN_SET_GROUP:
        if (object->kind==DNN_CONV) RETURN(cudnnSetConvolutionGroupCount,object->native,(int)ARG(1));
        return 0;
    case DNN_SET_MATH:
        if (object->kind==DNN_CONV) RETURN(cudnnSetConvolutionMathType,object->native,(cudnnMathType_t)ARG(1));
        return 0;
    case DNN_GET_MATH: {
        if (object->kind!=DNN_CONV) return 0;
        cudnnMathType_t math;
        call->result=DNN(cudnnGetConvolutionMathType,object->native,&math);
        if (!call->result) ARG(0)=math;
        return 0;
    }
    case DNN_ALGORITHM_COUNT:
        if (object->kind!=DNN_HANDLE) return 0;
        if (ARG(1)==DNN_FORWARD) call->result=DNN(cudnnGetConvolutionForwardAlgorithmMaxCount,object->native,&count);
        else if (ARG(1)==DNN_BACKWARD_DATA) call->result=DNN(cudnnGetConvolutionBackwardDataAlgorithmMaxCount,object->native,&count);
        else if (ARG(1)==DNN_BACKWARD_FILTER) call->result=DNN(cudnnGetConvolutionBackwardFilterAlgorithmMaxCount,object->native,&count);
        if (!call->result) ARG(0)=count;
        return 0;
    case DNN_SCALE_SIZE:
        if (object->kind==DNN_TENSOR || object->kind==DNN_FILTER) {
            ARG(0)=scale_size(object);
            call->result=ARG(0)?CUDNN_STATUS_SUCCESS:CUDNN_STATUS_NOT_SUPPORTED;
        }
        return 0;
    case DNN_BIAS: {
        struct dnn_object *a=find(s,ARG(2),DNN_TENSOR),*b=find(s,ARG(3),DNN_TENSOR);
        if (object->kind!=DNN_HANDLE || !a || !b) return 0;
        unsigned scalar=scale_size(b);
        if (!scalar || payload!=2*scalar) return 0;
        if (ARG(1)==0) RETURN(cudnnAddTensor,object->native,call->payload,a->native,PTR(4),call->payload+scalar,b->native,PTR(5));
        if (ARG(1)==1) RETURN(cudnnConvolutionBackwardBias,object->native,call->payload,a->native,PTR(4),call->payload+scalar,b->native,PTR(5));
        if (ARG(1)==2) RETURN(cudnnTransformTensor,object->native,call->payload,a->native,PTR(4),call->payload+scalar,b->native,PTR(5));
        return 0;
    }
    default: call->result=CUDNN_STATUS_NOT_SUPPORTED; return 0;
    }
}

void remu_cudnn_reset(struct remu_cudnn_session **session)
{
    struct remu_cudnn_session *s=*session;
    if (!s) return;
    while (s->objects) {
        struct dnn_object *object=s->objects;
        s->objects=object->next;
        destroy_object(s,object);
        free(object);
    }
    dlclose(s->library);
    free(s); *session=NULL;
}
