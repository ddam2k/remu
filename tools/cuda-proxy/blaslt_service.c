/* cuBLASLt calls execute in the VM's native CUDA worker and share its CUDA
 * context/streams. The guest sees IDs for all allocated library objects. */
#include "blaslt_service.h"
#include "blaslt_compat.h"
#include "compat_service.h"
#include <dlfcn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define MAX_OBJECTS 4096
struct lt_object {
    uint64_t id;
    enum remu_lt_object_kind kind;
    void *native;
    struct lt_object *next;
};
struct remu_blaslt_session {
    void *library;
    struct lt_object *objects;
    uint64_t next_id;
    unsigned count;
    int used_context, reported;
};

#define LT(name,...) ({ __typeof__(&name) fn=dlsym(s->library,#name); fn?fn(__VA_ARGS__):CUBLAS_STATUS_NOT_SUPPORTED; })
#define ARG(i) call->arg[i]
#define PTR(i) ((void *)(uintptr_t)ARG(i))

static struct lt_object *find(struct remu_blaslt_session *s,uint64_t id,enum remu_lt_object_kind kind)
{
    for (struct lt_object *object=s->objects;object;object=object->next)
        if (object->id==id && object->kind==kind) return object;
    return NULL;
}
static void *native(struct remu_blaslt_session *s,uint64_t id,enum remu_lt_object_kind kind)
{
    struct lt_object *object=find(s,id,kind);
    return object?object->native:NULL;
}
static void *lt_handle(struct remu_blaslt_session *s,struct remu_compat_session *compat,uint64_t id)
{
    /* PyTorch uses its ordinary cuBLAS handle as a cuBLASLt handle. Preserve
     * that native library ABI, while explicit LtCreate handles use their own IDs. */
    return id<REMU_LT_ID_BASE?remu_compat_blas_handle(compat,id):native(s,id,LT_HANDLE);
}

static cublasStatus_t create(struct remu_blaslt_session *s,struct lt_object *object,struct remu_compat_call *call)
{
    cublasStatus_t status;
    switch (object->kind) {
    case LT_HANDLE: {
        cublasLtHandle_t handle=NULL;
        status=LT(cublasLtCreate,&handle); object->native=handle; break;
    }
    case LT_MATRIX: {
        cublasLtMatrixLayout_t layout=NULL;
        status=LT(cublasLtMatrixLayoutCreate,&layout,(cudaDataType)ARG(1),ARG(2),ARG(3),(int64_t)ARG(4));
        object->native=layout; break;
    }
    case LT_DESC: {
        cublasLtMatmulDesc_t desc=NULL;
#if CUDA_VERSION >= 11000
        status=LT(cublasLtMatmulDescCreate,&desc,(remu_lt_compute_t)ARG(1),(cudaDataType)ARG(2));
#else
        status=LT(cublasLtMatmulDescCreate,&desc,(remu_lt_compute_t)ARG(1));
#endif
        object->native=desc; break;
    }
    case LT_PREF: {
        cublasLtMatmulPreference_t pref=NULL;
        status=LT(cublasLtMatmulPreferenceCreate,&pref); object->native=pref; break;
    }
    default: return CUBLAS_STATUS_INVALID_VALUE;
    }
    return status;
}
static cublasStatus_t destroy(struct remu_blaslt_session *s,struct lt_object *object)
{
    switch (object->kind) {
    case LT_HANDLE: return LT(cublasLtDestroy,object->native);
    case LT_MATRIX: return LT(cublasLtMatrixLayoutDestroy,object->native);
    case LT_DESC: return LT(cublasLtMatmulDescDestroy,object->native);
    case LT_PREF: return LT(cublasLtMatmulPreferenceDestroy,object->native);
    default: return CUBLAS_STATUS_INVALID_VALUE;
    }
}
static cublasStatus_t descriptor_attr(struct remu_blaslt_session *s,struct lt_object *object,uint64_t attribute,
    void *buffer,size_t bytes,size_t *written,int set)
{
    if (!remu_lt_attribute_supported(object->kind,attribute)) return CUBLAS_STATUS_NOT_SUPPORTED;
    switch (object->kind) {
    case LT_MATRIX:
        return set?LT(cublasLtMatrixLayoutSetAttribute,object->native,(cublasLtMatrixLayoutAttribute_t)attribute,buffer,bytes):
            LT(cublasLtMatrixLayoutGetAttribute,object->native,(cublasLtMatrixLayoutAttribute_t)attribute,buffer,bytes,written);
    case LT_DESC:
        return set?LT(cublasLtMatmulDescSetAttribute,object->native,(cublasLtMatmulDescAttributes_t)attribute,buffer,bytes):
            LT(cublasLtMatmulDescGetAttribute,object->native,(cublasLtMatmulDescAttributes_t)attribute,buffer,bytes,written);
    case LT_PREF:
        return set?LT(cublasLtMatmulPreferenceSetAttribute,object->native,(cublasLtMatmulPreferenceAttributes_t)attribute,buffer,bytes):
            LT(cublasLtMatmulPreferenceGetAttribute,object->native,(cublasLtMatmulPreferenceAttributes_t)attribute,buffer,bytes,written);
    default: return CUBLAS_STATUS_INVALID_VALUE;
    }
}
static cublasStatus_t scalar_info(struct remu_blaslt_session *s,void *desc,cublasLtPointerMode_t *mode,size_t *width)
{
    cudaDataType type;
    cublasStatus_t status=LT(cublasLtMatmulDescGetAttribute,desc,CUBLASLT_MATMUL_DESC_POINTER_MODE,mode,sizeof(*mode),NULL);
    if (!status) status=LT(cublasLtMatmulDescGetAttribute,desc,CUBLASLT_MATMUL_DESC_SCALE_TYPE,&type,sizeof(type),NULL);
    if (status) return status;
    *width=remu_lt_scalar_size(type);
    return *width && (*mode==CUBLASLT_POINTER_MODE_HOST || *mode==CUBLASLT_POINTER_MODE_DEVICE)?
        CUBLAS_STATUS_SUCCESS:CUBLAS_STATUS_NOT_SUPPORTED;
}

static int matmul(struct remu_blaslt_session *s,struct remu_compat_session *compat,struct remu_compat_call *call,size_t payload)
{
    void *handle=lt_handle(s,compat,ARG(0)),*desc=native(s,ARG(1),LT_DESC);
    void *a=native(s,ARG(3),LT_MATRIX),*b=native(s,ARG(5),LT_MATRIX),*c=native(s,ARG(7),LT_MATRIX),*d=native(s,ARG(9),LT_MATRIX),*stream;
    if (!handle || !desc || !a || !b || (ARG(7)&&!c) || !d || !remu_compat_stream(compat,ARG(12),&stream) ||
        payload!=sizeof(struct remu_lt_matmul_data)) return 0;
    struct remu_lt_matmul_data data;
    memcpy(&data,call->payload,sizeof(data));
    size_t width;
    cublasLtPointerMode_t mode;
    call->result=scalar_info(s,desc,&mode,&width);
    if (call->result) return 0;
    if (ARG(16)!=width || ARG(17)!=(uint64_t)mode) { call->result=CUBLAS_STATUS_INVALID_VALUE; return 0; }
    const void *alpha=mode==CUBLASLT_POINTER_MODE_DEVICE?PTR(14):data.alpha;
    const void *beta=mode==CUBLASLT_POINTER_MODE_DEVICE?PTR(15):data.beta;
    call->result=LT(cublasLtMatmul,handle,desc,alpha,PTR(2),a,PTR(4),b,beta,PTR(6),c,PTR(8),d,
        ARG(13)?&data.algorithm:NULL,PTR(10),ARG(11),stream);
    if (!call->result && !s->reported) {
        fprintf(stderr,"REMu cuBLASLt matmul completed\n"); s->reported=1;
    }
    return 0;
}

static int algorithms(struct remu_blaslt_session *s,struct remu_compat_session *compat,struct remu_compat_call *call,size_t payload)
{
    void *handle=lt_handle(s,compat,ARG(0));
    if (!handle) return 0;
    cublasLtMatmulAlgo_t algo;
    int count=0;
    if (call->operation==LT_ALGO_IDS) {
        if (!ARG(7) || ARG(7)>REMU_COMPAT_PAYLOAD/sizeof(int) || payload!=ARG(7)*sizeof(int)) return 0;
        call->result=LT(cublasLtMatmulAlgoGetIds,handle,(remu_lt_compute_t)ARG(1),(cudaDataType)ARG(2),
            (cudaDataType)ARG(3),(cudaDataType)ARG(4),(cudaDataType)ARG(5),(cudaDataType)ARG(6),(int)ARG(7),(int *)call->payload,&count);
        if (!call->result) ARG(0)=count;
        return 0;
    }
    if (call->operation==LT_ALGO_INIT) {
        if (payload!=sizeof(algo)) return 0;
        memset(&algo,0,sizeof(algo));
        call->result=LT(cublasLtMatmulAlgoInit,handle,(remu_lt_compute_t)ARG(1),(cudaDataType)ARG(2),
            (cudaDataType)ARG(3),(cudaDataType)ARG(4),(cudaDataType)ARG(5),(cudaDataType)ARG(6),(int)ARG(7),&algo);
        if (!call->result) memcpy(call->payload,&algo,sizeof(algo));
        return 0;
    }
    void *desc=native(s,ARG(1),LT_DESC),*a=native(s,ARG(2),LT_MATRIX),*b=native(s,ARG(3),LT_MATRIX);
    void *c=native(s,ARG(4),LT_MATRIX),*d=native(s,ARG(5),LT_MATRIX);
    if (!desc || !a || !b || (ARG(4)&&!c) || !d) return 0;
    if (call->operation==LT_HEURISTIC) {
        void *pref=native(s,ARG(6),LT_PREF);
        if (!pref || !ARG(7) || ARG(7)>REMU_COMPAT_PAYLOAD/sizeof(cublasLtMatmulHeuristicResult_t) ||
            payload!=ARG(7)*sizeof(cublasLtMatmulHeuristicResult_t)) return 0;
        call->result=LT(cublasLtMatmulAlgoGetHeuristic,handle,desc,a,b,c,d,pref,(int)ARG(7),
            (cublasLtMatmulHeuristicResult_t *)call->payload,&count);
        if (!call->result) ARG(0)=count;
        return 0;
    }
    cublasLtMatmulHeuristicResult_t result={0};
    if (payload!=sizeof(result)) return 0;
    memcpy(&algo,call->payload,sizeof(algo));
    call->result=LT(cublasLtMatmulAlgoCheck,handle,desc,a,b,c,d,&algo,&result);
    if (!call->result) memcpy(call->payload,&result,sizeof(result));
    return 0;
}

int remu_blaslt_dispatch(struct remu_blaslt_session **session,struct remu_compat_session *compat,
    struct remu_compat_call *call,size_t payload,int has_context)
{
    call->result=CUBLAS_STATUS_INVALID_VALUE;
    if (!*session) {
        struct remu_blaslt_session *s=calloc(1,sizeof(*s));
        if (!s) { call->result=CUBLAS_STATUS_ALLOC_FAILED; return 0; }
        const char *path=getenv("REMU_CUBLASLT_LIBRARY");
#if CUDA_VERSION >= 11000
        if (!path || !*path) path="libcublasLt.so.13";
#else
        if (!path || !*path) path="libcublasLt.so.10";
#endif
        s->library=dlopen(path,RTLD_NOW|RTLD_LOCAL);
        if (!s->library) { fprintf(stderr,"REMu cuBLASLt library: %s\n",dlerror()); free(s); call->result=CUBLAS_STATUS_NOT_INITIALIZED; return 0; }
        s->next_id=REMU_LT_ID_BASE;
        *session=s;
    }
    struct remu_blaslt_session *s=*session;
    if (call->operation==LT_VERSION || call->operation==LT_CUDART_VERSION) {
        size_t (*fn)(void)=dlsym(s->library,call->operation==LT_VERSION?"cublasLtGetVersion":"cublasLtGetCudartVersion");
        call->result=fn?CUBLAS_STATUS_SUCCESS:CUBLAS_STATUS_NOT_SUPPORTED;
        if (fn) ARG(0)=fn();
        return 0;
    }
    if (call->operation==LT_PROPERTY) {
        int value;
        call->result=LT(cublasLtGetProperty,(libraryPropertyType)ARG(0),&value);
        if (!call->result) ARG(0)=value;
        return 0;
    }
    if (!has_context) { call->result=CUBLAS_STATUS_NOT_INITIALIZED; return 0; }
    s->used_context=1;
    if (call->operation==LT_CREATE) {
        if (s->count>=MAX_OBJECTS || s->next_id==UINT64_MAX) { call->result=CUBLAS_STATUS_ALLOC_FAILED; return 0; }
        struct lt_object *object=calloc(1,sizeof(*object));
        if (!object) { call->result=CUBLAS_STATUS_ALLOC_FAILED; return 0; }
        object->kind=ARG(0);
        call->result=create(s,object,call);
        if (call->result) free(object);
        else { object->id=++s->next_id; object->next=s->objects; s->objects=object; ++s->count; ARG(0)=object->id; }
        return 0;
    }
    if (call->operation==LT_DESTROY) {
        struct lt_object **link=&s->objects;
        while (*link && (*link)->id!=ARG(0)) link=&(*link)->next;
        if (!*link || (*link)->kind!=ARG(1)) return 0;
        struct lt_object *object=*link;
        call->result=destroy(s,object);
        if (!call->result) { *link=object->next; free(object); --s->count; }
        return 0;
    }
    if (call->operation>=LT_HEURISTIC && call->operation<=LT_ALGO_CHECK)
        return algorithms(s,compat,call,payload);
    if (call->operation>=LT_ALGO_SET && call->operation<=LT_ALGO_CAP) {
        cublasLtMatmulAlgo_t algo;
        if (payload<sizeof(algo) || ARG(1)!=payload-sizeof(algo)) return 0;
        memcpy(&algo,call->payload,sizeof(algo));
        void *buffer=ARG(1)?call->payload+sizeof(algo):NULL;
        size_t written=0;
        if (call->operation==LT_ALGO_SET) {
            call->result=LT(cublasLtMatmulAlgoConfigSetAttribute,&algo,(cublasLtMatmulAlgoConfigAttributes_t)ARG(0),buffer,ARG(1));
            if (!call->result) memcpy(call->payload,&algo,sizeof(algo));
        } else if (call->operation==LT_ALGO_GET)
            call->result=LT(cublasLtMatmulAlgoConfigGetAttribute,&algo,(cublasLtMatmulAlgoConfigAttributes_t)ARG(0),buffer,ARG(1),&written);
        else call->result=LT(cublasLtMatmulAlgoCapGetAttribute,&algo,(cublasLtMatmulAlgoCapAttributes_t)ARG(0),buffer,ARG(1),&written);
        if (!call->result) ARG(0)=written;
        return 0;
    }
    if (call->operation==LT_MATMUL) return matmul(s,compat,call,payload);
    if (call->operation==LT_SCALARS) {
        void *desc=native(s,ARG(0),LT_DESC);
        if (!desc) return 0;
        size_t width;
        cublasLtPointerMode_t mode;
        call->result=scalar_info(s,desc,&mode,&width);
        if (!call->result) { ARG(0)=mode; ARG(1)=width; }
        return 0;
    }
    if (call->operation==LT_GET_ATTR || call->operation==LT_SET_ATTR) {
        struct lt_object *object=find(s,ARG(0),ARG(1));
        if (!object || ARG(3)!=payload) return 0;
        size_t written=0;
        call->result=descriptor_attr(s,object,ARG(2),payload?call->payload:NULL,payload,&written,call->operation==LT_SET_ATTR);
        if (!call->result) ARG(0)=written;
    }
    return 0;
}

int remu_blaslt_snapshot_supported(const struct remu_blaslt_session *s)
{ return !s || !s->used_context; }

void remu_blaslt_reset(struct remu_blaslt_session **session)
{
    struct remu_blaslt_session *s=*session;
    if (!s) return;
    while (s->objects) {
        struct lt_object *object=s->objects;
        s->objects=object->next;
        destroy(s,object); free(object);
    }
    dlclose(s->library); free(s); *session=NULL;
}
