/* Lazy CUDA compiler fatbin registration and public Runtime kernel launches. */
#define _GNU_SOURCE
#include "compat_protocol.h"
#include <cuda.h>
#include <cuda_runtime_api.h>
#include <fatbinary_section.h>
#include <dlfcn.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#if CUDA_VERSION < 11000
#include "legacy_params.h"
#endif

cudaError_t remu_runtime_ensure_context(void);
cudaError_t remu_runtime_driver_result(CUresult result);
cudaError_t remu_runtime_error(cudaError_t result);

struct image_registration {
    void **native_handle;
    const unsigned char *image;
    size_t size;
    CUmodule module;
    struct image_registration *next;
};
struct function_registration {
    const void *key;
    char *name;
    struct image_registration *image;
    CUfunction function;
#if CUDA_VERSION < 11000
    struct remu_legacy_layout *layout;
#endif
    struct function_registration *next;
};
#define REGISTRY_BUCKETS 8192
static struct function_registration *functions[REGISTRY_BUCKETS];
static struct image_registration *images;
static pthread_mutex_t registry_lock = PTHREAD_MUTEX_INITIALIZER;

static size_t bucket(const void *key)
{
    uintptr_t value = (uintptr_t)key;
    return ((value >> 4) ^ (value >> 17)) % REGISTRY_BUCKETS;
}
static struct image_registration *find_image(void **handle)
{
    for (struct image_registration *image=images; image; image=image->next)
        if (image->native_handle==handle) return image;
    return NULL;
}
static struct function_registration *find_function(const void *key)
{
    for (struct function_registration *function=functions[bucket(key)]; function; function=function->next)
        if (function->key==key) return function;
    return NULL;
}

/* Retain the native guest runtime's registration bookkeeping as well. GPU
 * images themselves are uploaded to the local GPU worker only on first use. */
void **__cudaRegisterFatBinary(void *fatbin)
{
    void **(*native)(void *)=dlsym(RTLD_NEXT,"__cudaRegisterFatBinary");
    if (!native) return NULL;
    void **handle=native(fatbin);
    const __fatBinC_Wrapper_t *wrapper=fatbin;
    if (!handle || !wrapper || wrapper->magic!=FATBINC_MAGIC || !wrapper->data) return handle;
    const unsigned char *data=(const void *)wrapper->data;
    uint32_t magic; uint16_t header; uint64_t size;
    memcpy(&magic,data,4); memcpy(&header,data+6,2); memcpy(&size,data+8,8);
    if (magic!=0xba55ed50 || header<16 || size>(512u<<20)-header) return handle;
    struct image_registration *entry=calloc(1,sizeof(*entry));
    if (!entry) return handle;
    entry->native_handle=handle; entry->image=data; entry->size=header+size;
    pthread_mutex_lock(&registry_lock);
    entry->next=images; images=entry;
    pthread_mutex_unlock(&registry_lock);
    return handle;
}
void __cudaRegisterFatBinaryEnd(void **handle)
{
    void (*native)(void **)=dlsym(RTLD_NEXT,"__cudaRegisterFatBinaryEnd");
    if (native) native(handle);
}
void __cudaRegisterFunction(void **handle, const char *host_fun, char *device_fun,
    const char *device_name, int limit, uint3 *tid, uint3 *bid, dim3 *block, dim3 *grid, int *warp)
{
    void (*native)(void **,const char *,char *,const char *,int,uint3 *,uint3 *,dim3 *,dim3 *,int *)
        =dlsym(RTLD_NEXT,"__cudaRegisterFunction");
    if (native) native(handle,host_fun,device_fun,device_name,limit,tid,bid,block,grid,warp);
    if (!host_fun || !device_name) return;
    struct function_registration *entry=calloc(1,sizeof(*entry));
    if (!entry) return;
    entry->name=strdup(device_name);
    if (!entry->name) { free(entry); return; }
    pthread_mutex_lock(&registry_lock);
    entry->image=find_image(handle);
    if (entry->image && !find_function(host_fun)) {
        size_t index=bucket(host_fun);
        entry->key=host_fun; entry->next=functions[index]; functions[index]=entry;
        entry=NULL;
    }
    pthread_mutex_unlock(&registry_lock);
    if (entry) { free(entry->name); free(entry); }
}
void __cudaUnregisterFatBinary(void **handle)
{
    pthread_mutex_lock(&registry_lock);
    struct image_registration **link=&images;
    while (*link && (*link)->native_handle!=handle) link=&(*link)->next;
    struct image_registration *image=*link;
    if (image) {
        for (size_t i=0;i<REGISTRY_BUCKETS;++i) {
            struct function_registration **function=&functions[i];
            while (*function) {
                if ((*function)->image==image) {
                    struct function_registration *found=*function;
                    *function=found->next; free(found->name);
#if CUDA_VERSION < 11000
                    free(found->layout);
#endif
                    free(found);
                } else function=&(*function)->next;
            }
        }
        *link=image->next;
        if (image->module) cuModuleUnload(image->module);
        free(image);
    }
    pthread_mutex_unlock(&registry_lock);
    void (*native)(void **)=dlsym(RTLD_NEXT,"__cudaUnregisterFatBinary");
    if (native) native(handle);
}

static cudaError_t resolve_function(const void *key, CUfunction *function)
{
    cudaError_t status=remu_runtime_ensure_context();
    if (status!=cudaSuccess) return status;
    /* Kernel handles returned by this shim are driver proxy identifiers. */
    if ((uintptr_t)key>0 && (uintptr_t)key<=4096) { *function=(CUfunction)key; return cudaSuccess; }
    pthread_mutex_lock(&registry_lock);
    struct function_registration *entry=find_function(key);
    CUresult result=CUDA_ERROR_INVALID_HANDLE;
    if (entry) {
        result=CUDA_SUCCESS;
        if (!entry->image->module) {
            result=remu_cuda_load_image(entry->image->image,entry->image->size,(void **)&entry->image->module);
            if (result) fprintf(stderr,"REMu CUDA fatbin load failed: %d (%zu bytes)\n",result,entry->image->size);
        }
        if (!result && !entry->function) {
            result=cuModuleGetFunction(&entry->function,entry->image->module,entry->name);
            if (result) fprintf(stderr,"REMu CUDA kernel lookup failed: %d (%s)\n",result,entry->name);
        }
        if (!result) *function=entry->function;
    }
    pthread_mutex_unlock(&registry_lock);
    return remu_runtime_driver_result(result);
}

#if CUDA_VERSION >= 11000
cudaError_t __cudaGetKernel(cudaKernel_t *kernel,const void *function)
{
    if (!kernel) return remu_runtime_error(cudaErrorInvalidValue);
    CUfunction handle;
    cudaError_t result=resolve_function(function,&handle);
    if (!result) *kernel=(cudaKernel_t)handle;
    return result;
}
static cudaError_t launch_function(CUfunction function,dim3 grid,dim3 block,void **args,size_t shared,cudaStream_t stream)
{
    if (shared>UINT32_MAX) return remu_runtime_error(cudaErrorInvalidValue);
    cudaError_t status=remu_runtime_ensure_context();
    if (status) return status;
    return remu_runtime_driver_result(cuLaunchKernel(function,grid.x,grid.y,grid.z,block.x,block.y,block.z,(unsigned)shared,(CUstream)stream,args,NULL));
}
cudaError_t __cudaLaunchKernel(cudaKernel_t kernel,dim3 grid,dim3 block,void **args,size_t shared,cudaStream_t stream)
{ return launch_function((CUfunction)kernel,grid,block,args,shared,stream); }
cudaError_t __cudaLaunchKernel_ptsz(cudaKernel_t kernel,dim3 grid,dim3 block,void **args,size_t shared,cudaStream_t stream)
{ return launch_function((CUfunction)kernel,grid,block,args,shared,stream?stream:cudaStreamPerThread); }
#endif
cudaError_t cudaLaunchKernel(const void *key,dim3 grid,dim3 block,void **args,size_t shared,cudaStream_t stream)
{
    CUfunction function;
    cudaError_t status=resolve_function(key,&function);
    if (status) return status;
#if CUDA_VERSION < 11000
    if (shared > UINT32_MAX) return remu_runtime_error(cudaErrorInvalidValue);
    unsigned char packed[REMU_LEGACY_MAX_BYTES];
    size_t size;
    pthread_mutex_lock(&registry_lock);
    struct function_registration *entry=find_function(key);
    CUresult result=CUDA_ERROR_INVALID_HANDLE;
    if (entry) {
        if (!entry->layout) {
            int device, major, minor;
            result=cuCtxGetDevice(&device);
            if (!result) result=cuDeviceGetAttribute(&major,CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MAJOR,device);
            if (!result) result=cuDeviceGetAttribute(&minor,CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MINOR,device);
            if (!result) {
                entry->layout=remu_legacy_read_layout(entry->image->image,entry->image->size,entry->name,major,minor);
                if (!entry->layout) result=CUDA_ERROR_NOT_SUPPORTED;
            }
        } else result=CUDA_SUCCESS;
        if (!result) result=remu_legacy_pack(entry->layout,args,packed,&size);
    }
    pthread_mutex_unlock(&registry_lock);
    if (result) return remu_runtime_driver_result(result);
    void *extra[]={CU_LAUNCH_PARAM_BUFFER_POINTER,packed,CU_LAUNCH_PARAM_BUFFER_SIZE,&size,CU_LAUNCH_PARAM_END};
    return remu_runtime_driver_result(cuLaunchKernel(function,grid.x,grid.y,grid.z,block.x,block.y,block.z,(unsigned)shared,(CUstream)stream,NULL,extra));
#else
    return launch_function(function,grid,block,args,shared,stream);
#endif
}
#if CUDA_VERSION >= 11000
cudaError_t cudaLaunchKernelExC(const cudaLaunchConfig_t *config,const void *key,void **args)
{
    if (!config || config->numAttrs) return remu_runtime_error(cudaErrorNotSupported);
    return cudaLaunchKernel(key,config->gridDim,config->blockDim,args,config->dynamicSmemBytes,config->stream);
}
#endif
struct launch_config { dim3 grid, block; size_t shared; cudaStream_t stream; };
static _Thread_local struct launch_config configs[16];
static _Thread_local unsigned config_depth;
unsigned __cudaPushCallConfiguration(dim3 grid,dim3 block,size_t shared,cudaStream_t stream)
{
    if (config_depth==16) return cudaErrorInvalidConfiguration;
    configs[config_depth++]=(struct launch_config){grid,block,shared,stream};
    return cudaSuccess;
}
cudaError_t __cudaPopCallConfiguration(dim3 *grid,dim3 *block,size_t *shared,void *stream)
{
    if (!config_depth || !grid || !block || !shared || !stream) return remu_runtime_error(cudaErrorInvalidConfiguration);
    struct launch_config config=configs[--config_depth];
    *grid=config.grid; *block=config.block; *shared=config.shared; *(cudaStream_t *)stream=config.stream;
    return cudaSuccess;
}
cudaError_t cudaFuncSetAttribute(const void *key,enum cudaFuncAttribute attribute,int value)
{
    CUfunction function; cudaError_t result=resolve_function(key,&function);
    return result?result:remu_runtime_driver_result(cuFuncSetAttribute(function,(CUfunction_attribute)attribute,value));
}
#if CUDA_VERSION >= 11000
cudaError_t cudaKernelSetAttributeForDevice(cudaKernel_t kernel,enum cudaFuncAttribute attribute,int value,int device)
{
    int current; cudaError_t result=cudaGetDevice(&current);
    if (result) return result;
    if (current!=device) return remu_runtime_error(cudaErrorInvalidDevice);
    return cudaFuncSetAttribute(kernel,attribute,value);
}
#endif
cudaError_t cudaFuncGetAttributes(struct cudaFuncAttributes *attributes,const void *key)
{
    if (!attributes) return remu_runtime_error(cudaErrorInvalidValue);
    CUfunction function; cudaError_t result=resolve_function(key,&function);
    if (result) return result;
    memset(attributes,0,sizeof(*attributes));
    int value; CUresult rc;
#define ATTRIBUTE(field, attr) do { rc=cuFuncGetAttribute(&value,attr,function); if(rc)return remu_runtime_driver_result(rc); attributes->field=value; } while(0)
    ATTRIBUTE(sharedSizeBytes,CU_FUNC_ATTRIBUTE_SHARED_SIZE_BYTES);
    ATTRIBUTE(constSizeBytes,CU_FUNC_ATTRIBUTE_CONST_SIZE_BYTES);
    ATTRIBUTE(localSizeBytes,CU_FUNC_ATTRIBUTE_LOCAL_SIZE_BYTES);
    ATTRIBUTE(maxThreadsPerBlock,CU_FUNC_ATTRIBUTE_MAX_THREADS_PER_BLOCK);
    ATTRIBUTE(numRegs,CU_FUNC_ATTRIBUTE_NUM_REGS);
    ATTRIBUTE(ptxVersion,CU_FUNC_ATTRIBUTE_PTX_VERSION);
    ATTRIBUTE(binaryVersion,CU_FUNC_ATTRIBUTE_BINARY_VERSION);
    ATTRIBUTE(cacheModeCA,CU_FUNC_ATTRIBUTE_CACHE_MODE_CA);
    ATTRIBUTE(maxDynamicSharedSizeBytes,CU_FUNC_ATTRIBUTE_MAX_DYNAMIC_SHARED_SIZE_BYTES);
    ATTRIBUTE(preferredShmemCarveout,CU_FUNC_ATTRIBUTE_PREFERRED_SHARED_MEMORY_CARVEOUT);
#undef ATTRIBUTE
    return cudaSuccess;
}
cudaError_t cudaOccupancyMaxActiveBlocksPerMultiprocessorWithFlags(int *blocks,const void *key,int block,size_t shared,unsigned flags)
{
    CUfunction function; cudaError_t result=resolve_function(key,&function);
    return result?result:remu_runtime_driver_result(cuOccupancyMaxActiveBlocksPerMultiprocessorWithFlags(blocks,function,block,shared,flags));
}
