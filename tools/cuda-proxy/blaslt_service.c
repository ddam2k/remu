/* cuBLASLt calls execute in the VM's native CUDA worker and share its CUDA
 * context/streams. The guest sees IDs for all allocated library objects. */
#include "blaslt_service.h"
#include "blaslt_compat.h"
#include "compat_service.h"
#include <dlfcn.h>
#include <limits.h>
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
    int used_context, reported, reported_bias;
#if CUDA_VERSION < 11000
    void *driver;
    CUmodule bias_module;
    CUfunction bias_kernel;
#endif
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

#if CUDA_VERSION < 11000
/* CUDA 10.2 exposes the BIAS descriptor attribute even on devices that only
 * implement plain GEMM. Plan the same operation using a plain, in-place Lt
 * GEMM and a stream-ordered device epilogue. Keep the guest descriptor intact. */
struct bias_layout {
    uint64_t rows, cols;
    int64_t ld;
};
struct bias_plan {
    cublasLtMatmulDesc_t plain;
    const void *bias;
    struct bias_layout c, d;
};

static cublasStatus_t bias_layout(struct remu_blaslt_session *s,void *layout,struct bias_layout *out)
{
    int type, order, batch;
    cublasStatus_t status;
#define GET(attr,value) do { \
    status=LT(cublasLtMatrixLayoutGetAttribute,layout,attr,&(value),sizeof(value),NULL); \
    if (status) return status; \
} while (0)
    GET(CUBLASLT_MATRIX_LAYOUT_TYPE,type);
    GET(CUBLASLT_MATRIX_LAYOUT_ORDER,order);
    GET(CUBLASLT_MATRIX_LAYOUT_BATCH_COUNT,batch);
    GET(CUBLASLT_MATRIX_LAYOUT_ROWS,out->rows);
    GET(CUBLASLT_MATRIX_LAYOUT_COLS,out->cols);
    GET(CUBLASLT_MATRIX_LAYOUT_LD,out->ld);
#undef GET
    if (type!=CUDA_R_32F || order!=CUBLASLT_ORDER_COL || batch!=1 || !out->rows || !out->cols ||
        out->rows>INT_MAX || out->cols>INT_MAX || out->ld<(int64_t)out->rows ||
        (uint64_t)out->ld>UINT64_MAX/sizeof(float)/out->cols)
        return CUBLAS_STATUS_NOT_SUPPORTED;
    return CUBLAS_STATUS_SUCCESS;
}

static cublasStatus_t prepare_bias(struct remu_blaslt_session *s,void *desc,void *c,void *d,struct bias_plan *plan)
{
    cublasLtEpilogue_t epilogue;
    int compute, scale, trans_c, fill;
    cublasStatus_t status;
#define GET(attr,value) do { \
    status=LT(cublasLtMatmulDescGetAttribute,desc,attr,&(value),sizeof(value),NULL); \
    if (status) return status; \
} while (0)
    GET(CUBLASLT_MATMUL_DESC_EPILOGUE,epilogue);
    if (epilogue!=CUBLASLT_EPILOGUE_BIAS) return CUBLAS_STATUS_SUCCESS;
    GET(CUBLASLT_MATMUL_DESC_COMPUTE_TYPE,compute);
    GET(CUBLASLT_MATMUL_DESC_SCALE_TYPE,scale);
    GET(CUBLASLT_MATMUL_DESC_TRANSC,trans_c);
    GET(CUBLASLT_MATMUL_DESC_FILL_MODE,fill);
    GET(CUBLASLT_MATMUL_DESC_BIAS_POINTER,plan->bias);
    if (compute!=CUDA_R_32F || scale!=CUDA_R_32F || trans_c!=CUBLAS_OP_N || fill!=CUBLAS_FILL_MODE_FULL)
        return CUBLAS_STATUS_SUCCESS;
    status=bias_layout(s,d,&plan->d);
    if (status==CUBLAS_STATUS_NOT_SUPPORTED) return CUBLAS_STATUS_SUCCESS;
    if (status) return status;
    if (c) {
        status=bias_layout(s,c,&plan->c);
        if (status==CUBLAS_STATUS_NOT_SUPPORTED) return CUBLAS_STATUS_SUCCESS;
        if (status) return status;
        if (plan->c.rows!=plan->d.rows || plan->c.cols!=plan->d.cols) return CUBLAS_STATUS_INVALID_VALUE;
    }
    int values[3];
    GET(CUBLASLT_MATMUL_DESC_POINTER_MODE,values[0]);
    GET(CUBLASLT_MATMUL_DESC_TRANSA,values[1]);
    GET(CUBLASLT_MATMUL_DESC_TRANSB,values[2]);
#undef GET
    status=LT(cublasLtMatmulDescCreate,&plan->plain,CUDA_R_32F);
    if (status) return status;
    const cublasLtMatmulDescAttributes_t attrs[]={CUBLASLT_MATMUL_DESC_POINTER_MODE,
        CUBLASLT_MATMUL_DESC_TRANSA,CUBLASLT_MATMUL_DESC_TRANSB};
    for (size_t i=0;i<sizeof(attrs)/sizeof(attrs[0]);++i) {
        status=LT(cublasLtMatmulDescSetAttribute,plan->plain,attrs[i],&values[i],sizeof(values[i]));
        if (status) { LT(cublasLtMatmulDescDestroy,plan->plain); plan->plain=NULL; return status; }
    }
    return CUBLAS_STATUS_SUCCESS;
}

/* Each thread handles a row and walks columns if the matrix exceeds the
 * grid's Y limit. src_ld=0 broadcasts the bias vector; add=0 copies C to D. */
static const char bias_ptx[]=
    ".version 6.4\n.target sm_53\n.address_size 64\n"
    ".visible .entry remu_lt_bias(\n"
    ".param .u64 dst, .param .u64 src, .param .u32 rows, .param .u32 cols,\n"
    ".param .u64 dst_ld, .param .u64 src_ld, .param .u32 add) {\n"
    ".reg .pred %p<3>; .reg .b32 %r<12>; .reg .b64 %rd<12>; .reg .f32 %f<3>;\n"
    "ld.param.u64 %rd0,[dst]; ld.param.u64 %rd1,[src];\n"
    "ld.param.u32 %r0,[rows]; ld.param.u32 %r1,[cols];\n"
    "ld.param.u64 %rd2,[dst_ld]; ld.param.u64 %rd3,[src_ld]; ld.param.u32 %r2,[add];\n"
    "mov.u32 %r3,%ctaid.x; mov.u32 %r4,%ntid.x; mov.u32 %r5,%tid.x;\n"
    "mad.lo.u32 %r6,%r3,%r4,%r5; setp.ge.u32 %p0,%r6,%r0; @%p0 ret;\n"
    "mov.u32 %r7,%ctaid.y; mov.u32 %r8,%nctaid.y; cvt.u64.u32 %rd4,%r6;\n"
    "setp.eq.u32 %p1,%r2,0;\n"
    "LOOP: setp.ge.u32 %p2,%r7,%r1; @%p2 ret; cvt.u64.u32 %rd5,%r7;\n"
    "mad.lo.u64 %rd6,%rd5,%rd2,%rd4; shl.b64 %rd6,%rd6,2; add.u64 %rd7,%rd0,%rd6;\n"
    "mad.lo.u64 %rd8,%rd5,%rd3,%rd4; shl.b64 %rd8,%rd8,2; add.u64 %rd9,%rd1,%rd8;\n"
    "ld.global.f32 %f0,[%rd9]; @%p1 bra STORE;\n"
    "ld.global.f32 %f1,[%rd7]; add.rn.f32 %f0,%f0,%f1;\n"
    "STORE: st.global.f32 [%rd7],%f0; add.u32 %r7,%r7,%r8; bra LOOP;\n}\n";

#define DRIVER(name,...) ({ __typeof__(&name) fn=dlsym(s->driver,#name); fn?fn(__VA_ARGS__):CUDA_ERROR_NOT_SUPPORTED; })
static cublasStatus_t apply_bias(struct remu_blaslt_session *s,const struct bias_layout *layout,
    uint64_t dst,uint64_t src,int64_t src_ld,unsigned add,void *stream)
{
    if (!s->bias_kernel) {
        CUresult rc=DRIVER(cuModuleLoadData,&s->bias_module,bias_ptx);
        if (rc) return CUBLAS_STATUS_EXECUTION_FAILED;
        rc=DRIVER(cuModuleGetFunction,&s->bias_kernel,s->bias_module,"remu_lt_bias");
        if (rc) { DRIVER(cuModuleUnload,s->bias_module); s->bias_module=NULL; return CUBLAS_STATUS_EXECUTION_FAILED; }
    }
    unsigned rows=(unsigned)layout->rows,cols=(unsigned)layout->cols;
    int64_t dst_ld=layout->ld;
    void *args[]={&dst,&src,&rows,&cols,&dst_ld,&src_ld,&add};
    CUresult rc=DRIVER(cuLaunchKernel,s->bias_kernel,(rows+127)/128,cols<65535?cols:65535,1,
        128,1,1,0,(CUstream)stream,args,NULL);
    return rc?CUBLAS_STATUS_EXECUTION_FAILED:CUBLAS_STATUS_SUCCESS;
}

static cublasStatus_t bias_matmul(struct remu_blaslt_session *s,struct remu_compat_call *call,
    const struct bias_plan *plan,void *handle,void *a,void *b,void *d,void *stream,
    const void *alpha,const void *beta,cublasLtPointerMode_t mode,const cublasLtMatmulAlgo_t *algo)
{
    if (!plan->bias || !ARG(8) || (ARG(6) && !plan->c.rows) ||
        (ARG(6)==ARG(8) && plan->c.ld!=plan->d.ld)) return CUBLAS_STATUS_INVALID_VALUE;
    float host_beta=0;
    if (mode==CUBLASLT_POINTER_MODE_HOST) memcpy(&host_beta,beta,sizeof(host_beta));
    if (mode==CUBLASLT_POINTER_MODE_DEVICE || host_beta!=0) {
        if (!ARG(6)) return CUBLAS_STATUS_INVALID_VALUE;
        if (ARG(6)!=ARG(8)) {
            cublasStatus_t status=apply_bias(s,&plan->d,ARG(8),ARG(6),plan->c.ld,0,stream);
            if (status) return status;
        }
    }
    cublasStatus_t status=LT(cublasLtMatmul,handle,plan->plain,alpha,PTR(2),a,PTR(4),b,beta,PTR(8),d,
        PTR(8),d,algo,PTR(10),ARG(11),stream);
    if (!status) status=apply_bias(s,&plan->d,ARG(8),(uintptr_t)plan->bias,0,1,stream);
    return status;
}
#endif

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
    const cublasLtMatmulAlgo_t *algo=ARG(13)?&data.algorithm:NULL;
#if CUDA_VERSION < 11000
    struct bias_plan plan={0};
    call->result=prepare_bias(s,desc,c,d,&plan);
    if (call->result) return 0;
    if (plan.plain) {
        call->result=bias_matmul(s,call,&plan,handle,a,b,d,stream,alpha,beta,mode,algo);
        LT(cublasLtMatmulDescDestroy,plan.plain);
        if (!call->result && !s->reported_bias) {
            fprintf(stderr,"REMu cuBLASLt bias epilogue compatibility completed\n"); s->reported_bias=1;
        }
    } else
#endif
    {
        call->result=LT(cublasLtMatmul,handle,desc,alpha,PTR(2),a,PTR(4),b,beta,PTR(6),c,PTR(8),d,
            algo,PTR(10),ARG(11),stream);
        cublasLtEpilogue_t epilogue;
        if (!call->result && !s->reported_bias &&
            !LT(cublasLtMatmulDescGetAttribute,desc,CUBLASLT_MATMUL_DESC_EPILOGUE,&epilogue,sizeof(epilogue),NULL) &&
            epilogue==CUBLASLT_EPILOGUE_BIAS) {
            fprintf(stderr,"REMu cuBLASLt native bias epilogue completed\n"); s->reported_bias=1;
        }
    }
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
#if CUDA_VERSION < 11000
        struct bias_plan plan={0};
        call->result=prepare_bias(s,desc,c,d,&plan);
        if (call->result) return 0;
        unsigned mask, plain_mask=CUBLASLT_EPILOGUE_DEFAULT;
        if (plan.plain) {
            call->result=LT(cublasLtMatmulPreferenceGetAttribute,pref,CUBLASLT_MATMUL_PREF_EPILOGUE_MASK,&mask,sizeof(mask),NULL);
            if (!call->result) call->result=LT(cublasLtMatmulPreferenceSetAttribute,pref,CUBLASLT_MATMUL_PREF_EPILOGUE_MASK,&plain_mask,sizeof(plain_mask));
            if (call->result) { LT(cublasLtMatmulDescDestroy,plan.plain); return 0; }
            desc=plan.plain; c=d;
        }
#endif
        call->result=LT(cublasLtMatmulAlgoGetHeuristic,handle,desc,a,b,c,d,pref,(int)ARG(7),
            (cublasLtMatmulHeuristicResult_t *)call->payload,&count);
#if CUDA_VERSION < 11000
        if (plan.plain) {
            cublasStatus_t restore=LT(cublasLtMatmulPreferenceSetAttribute,pref,CUBLASLT_MATMUL_PREF_EPILOGUE_MASK,&mask,sizeof(mask));
            LT(cublasLtMatmulDescDestroy,plan.plain);
            if (!call->result) call->result=restore;
        }
#endif
        if (!call->result) ARG(0)=count;
        return 0;
    }
    cublasLtMatmulHeuristicResult_t result={0};
    if (payload!=sizeof(result)) return 0;
    memcpy(&algo,call->payload,sizeof(algo));
#if CUDA_VERSION < 11000
    struct bias_plan plan={0};
    call->result=prepare_bias(s,desc,c,d,&plan);
    if (call->result) return 0;
    if (plan.plain) { desc=plan.plain; c=d; }
#endif
    call->result=LT(cublasLtMatmulAlgoCheck,handle,desc,a,b,c,d,&algo,&result);
#if CUDA_VERSION < 11000
    if (plan.plain) LT(cublasLtMatmulDescDestroy,plan.plain);
#endif
    if (!call->result) memcpy(call->payload,&result,sizeof(result));
    return 0;
}

int remu_blaslt_dispatch(struct remu_blaslt_session **session,struct remu_compat_session *compat,
    struct remu_compat_call *call,size_t payload,int has_context,void *driver)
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
#if CUDA_VERSION < 11000
    s->driver=driver;
#else
    (void)driver;
#endif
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
#if CUDA_VERSION < 11000
    if (s->bias_module) DRIVER(cuModuleUnload,s->bias_module);
#endif
    dlclose(s->library); free(s); *session=NULL;
}
