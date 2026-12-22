/* Driver API additions required by CUDA tensor allocators. */
#include "compat_protocol.h"
#include <cuda.h>
#include <string.h>

static CUresult driver_call(struct remu_compat_call *call, size_t payload)
{
    int result = remu_cuda_compat_rpc(call, payload);
    return result ? (CUresult)result : (CUresult)call->result;
}
CUresult CUDAAPI cuDevicePrimaryCtxGetState(CUdevice device, unsigned *flags, int *active)
{
    if (!flags || !active) return CUDA_ERROR_INVALID_VALUE;
    struct remu_compat_call call={.operation=DRV_PRIMARY_STATE,.arg={(uint64_t)device}};
    CUresult result=driver_call(&call,0);
    if (!result) { *flags=(unsigned)call.arg[0]; *active=(int)call.arg[1]; }
    return result;
}
CUresult CUDAAPI cuDevicePrimaryCtxSetFlags_v2(CUdevice device, unsigned flags)
{
    struct remu_compat_call call={.operation=DRV_PRIMARY_FLAGS,.arg={(uint64_t)device,flags}};
    return driver_call(&call,0);
}
#if CUDA_VERSION < 11000
CUresult CUDAAPI cuDevicePrimaryCtxSetFlags(CUdevice device, unsigned flags)
{ return cuDevicePrimaryCtxSetFlags_v2(device, flags); }
#endif
CUresult CUDAAPI cuMemGetAddressRange_v2(CUdeviceptr *base, size_t *size, CUdeviceptr pointer)
{
    struct remu_compat_call call={.operation=DRV_ADDRESS_RANGE,.arg={pointer}};
    CUresult result=driver_call(&call,0);
    if (!result) { if(base) *base=call.arg[0]; if(size) *size=call.arg[1]; }
    return result;
}
#if CUDA_VERSION >= 11000
CUresult CUDAAPI cuMemAddressReserve(CUdeviceptr *pointer, size_t size, size_t alignment, CUdeviceptr address, unsigned long long flags)
{
    if (!pointer) return CUDA_ERROR_INVALID_VALUE;
    struct remu_compat_call call={.operation=DRV_ADDRESS_RESERVE,.arg={size,alignment,address,flags}};
    CUresult result=driver_call(&call,0);
    if (!result) *pointer=call.arg[0];
    return result;
}
CUresult CUDAAPI cuMemAddressFree(CUdeviceptr pointer, size_t size)
{
    struct remu_compat_call call={.operation=DRV_ADDRESS_FREE,.arg={pointer,size}};
    return driver_call(&call,0);
}
CUresult CUDAAPI cuMemCreate(CUmemGenericAllocationHandle *handle, size_t size, const CUmemAllocationProp *prop, unsigned long long flags)
{
    if (!handle || !prop || prop->win32HandleMetaData || sizeof(*prop)>REMU_COMPAT_PAYLOAD) return CUDA_ERROR_INVALID_VALUE;
    struct remu_compat_call call={.operation=DRV_MEM_CREATE,.arg={size,flags}};
    memcpy(call.payload,prop,sizeof(*prop));
    CUresult result=driver_call(&call,sizeof(*prop));
    if (!result) *handle=call.arg[0];
    return result;
}
CUresult CUDAAPI cuMemRelease(CUmemGenericAllocationHandle handle)
{
    struct remu_compat_call call={.operation=DRV_MEM_RELEASE,.arg={handle}};
    return driver_call(&call,0);
}
CUresult CUDAAPI cuMemMap(CUdeviceptr pointer, size_t size, size_t offset, CUmemGenericAllocationHandle handle, unsigned long long flags)
{
    struct remu_compat_call call={.operation=DRV_MEM_MAP,.arg={pointer,size,offset,handle,flags}};
    return driver_call(&call,0);
}
CUresult CUDAAPI cuMemUnmap(CUdeviceptr pointer, size_t size)
{
    struct remu_compat_call call={.operation=DRV_MEM_UNMAP,.arg={pointer,size}};
    return driver_call(&call,0);
}
CUresult CUDAAPI cuMemSetAccess(CUdeviceptr pointer, size_t size, const CUmemAccessDesc *desc, size_t count)
{
    if (!desc || !count || count>REMU_COMPAT_PAYLOAD/sizeof(*desc)) return CUDA_ERROR_INVALID_VALUE;
    struct remu_compat_call call={.operation=DRV_MEM_SET_ACCESS,.arg={pointer,size,count}};
    memcpy(call.payload,desc,count*sizeof(*desc));
    return driver_call(&call,count*sizeof(*desc));
}
CUresult CUDAAPI cuMemGetAllocationGranularity(size_t *granularity, const CUmemAllocationProp *prop, CUmemAllocationGranularity_flags option)
{
    if (!granularity || !prop || prop->win32HandleMetaData) return CUDA_ERROR_INVALID_VALUE;
    struct remu_compat_call call={.operation=DRV_MEM_GRANULARITY,.arg={option}};
    memcpy(call.payload,prop,sizeof(*prop));
    CUresult result=driver_call(&call,sizeof(*prop));
    if (!result) *granularity=call.arg[0];
    return result;
}
CUresult CUDAAPI cuMemRetainAllocationHandle(CUmemGenericAllocationHandle *handle, void *address)
{
    if (!handle) return CUDA_ERROR_INVALID_VALUE;
    struct remu_compat_call call={.operation=DRV_MEM_RETAIN,.arg={(uintptr_t)address}};
    CUresult result=driver_call(&call,0);
    if (!result) *handle=call.arg[0];
    return result;
}
CUresult CUDAAPI cuMemGetAllocationPropertiesFromHandle(CUmemAllocationProp *prop, CUmemGenericAllocationHandle handle)
{
    if (!prop) return CUDA_ERROR_INVALID_VALUE;
    struct remu_compat_call call={.operation=DRV_MEM_PROPERTIES,.arg={handle}};
    CUresult result=driver_call(&call,sizeof(*prop));
    if (!result) memcpy(prop,call.payload,sizeof(*prop));
    return result;
}
/* A host OS handle cannot be returned as a guest OS handle. */
CUresult CUDAAPI cuMemExportToShareableHandle(void *out, CUmemGenericAllocationHandle handle, CUmemAllocationHandleType type, unsigned long long flags)
{ (void)out; (void)handle; (void)type; (void)flags; return CUDA_ERROR_NOT_SUPPORTED; }
CUresult CUDAAPI cuMemImportFromShareableHandle(CUmemGenericAllocationHandle *handle, void *os_handle, CUmemAllocationHandleType type)
{ (void)handle; (void)os_handle; (void)type; return CUDA_ERROR_NOT_SUPPORTED; }
#endif
CUresult CUDAAPI cuMemsetD32Async(CUdeviceptr pointer, unsigned value, size_t count, CUstream stream)
{
    struct remu_compat_call call={.operation=DRV_MEMSET32_ASYNC,.arg={pointer,value,count,(uintptr_t)stream}};
    return driver_call(&call,0);
}
CUresult CUDAAPI cuStreamWriteValue32_v2(CUstream stream, CUdeviceptr pointer, cuuint32_t value, unsigned flags)
{
    struct remu_compat_call call={.operation=DRV_STREAM_WRITE32,.arg={(uintptr_t)stream,pointer,value,flags}};
    return driver_call(&call,0);
}
#if CUDA_VERSION < 11000
CUresult CUDAAPI cuStreamWriteValue32(CUstream stream, CUdeviceptr pointer, cuuint32_t value, unsigned flags)
{ return cuStreamWriteValue32_v2(stream, pointer, value, flags); }
#endif
static _Thread_local CUcontext context_stack[64];
static _Thread_local unsigned stack_depth;
CUresult CUDAAPI cuCtxPushCurrent_v2(CUcontext context)
{
    if (!context || stack_depth == 64) return CUDA_ERROR_INVALID_CONTEXT;
    CUcontext old;
    CUresult result=cuCtxGetCurrent(&old);
    if (!result) result=cuCtxSetCurrent(context);
    if (!result) context_stack[stack_depth++]=old;
    return result;
}
CUresult CUDAAPI cuCtxPopCurrent_v2(CUcontext *context)
{
    if (!context || !stack_depth) return CUDA_ERROR_INVALID_CONTEXT;
    CUresult result=cuCtxGetCurrent(context);
    if (!result) result=cuCtxSetCurrent(context_stack[stack_depth-1]);
    if (!result) --stack_depth;
    return result;
}

void *remu_driver_compat_lookup(const char *name, int version, uint64_t flags)
{
#define LOOK(symbol, func, minimum, legacy) \
    if (!strcmp(name,#symbol) && version >= minimum && (flags != 2 || !legacy)) return (void *)func
    LOOK(cuDevicePrimaryCtxGetState,cuDevicePrimaryCtxGetState,7000,0);
    LOOK(cuDevicePrimaryCtxSetFlags,cuDevicePrimaryCtxSetFlags_v2,7000,0);
    LOOK(cuMemGetAddressRange,cuMemGetAddressRange_v2,3020,0);
#if CUDA_VERSION >= 11000
    LOOK(cuMemAddressReserve,cuMemAddressReserve,10020,0);
    LOOK(cuMemAddressFree,cuMemAddressFree,10020,0);
    LOOK(cuMemCreate,cuMemCreate,10020,0);
    LOOK(cuMemRelease,cuMemRelease,10020,0);
    LOOK(cuMemMap,cuMemMap,10020,0);
    LOOK(cuMemUnmap,cuMemUnmap,10020,0);
    LOOK(cuMemSetAccess,cuMemSetAccess,10020,0);
    LOOK(cuMemGetAllocationGranularity,cuMemGetAllocationGranularity,10020,0);
    LOOK(cuMemRetainAllocationHandle,cuMemRetainAllocationHandle,11000,0);
    LOOK(cuMemGetAllocationPropertiesFromHandle,cuMemGetAllocationPropertiesFromHandle,10020,0);
    LOOK(cuMemExportToShareableHandle,cuMemExportToShareableHandle,10020,0);
    LOOK(cuMemImportFromShareableHandle,cuMemImportFromShareableHandle,10020,0);
#endif
    LOOK(cuMemsetD32Async,cuMemsetD32Async,3020,1);
    LOOK(cuStreamWriteValue32,cuStreamWriteValue32_v2,8000,1);
    LOOK(cuCtxPushCurrent,cuCtxPushCurrent_v2,4000,0);
    LOOK(cuCtxPopCurrent,cuCtxPopCurrent_v2,4000,0);
#undef LOOK
    return NULL;
}
