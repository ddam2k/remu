/* Exercise the WSL CUDA driver through REMu's DXG transport. */
#include <dlfcn.h>
#include <stdio.h>
#include <stdint.h>
#include <stdlib.h>

int main(void)
{
    void *driver = dlopen("/usr/lib/wsl/lib/libcuda.so.1", RTLD_NOW);
    if (!driver) {
        fprintf(stderr, "dlopen: %s\n", dlerror());
        return 1;
    }
    int (*init)(unsigned) = dlsym(driver, "cuInit");
    int (*count)(int *) = dlsym(driver, "cuDeviceGetCount");
    int (*name)(char *, int, int) = dlsym(driver, "cuDeviceGetName");
    int (*primary)(void **, int) = dlsym(driver, "cuDevicePrimaryCtxRetain");
    int (*current)(void *) = dlsym(driver, "cuCtxSetCurrent");
    int (*alloc)(uint64_t *, size_t) = dlsym(driver, "cuMemAlloc_v2");
    int (*free_gpu)(uint64_t) = dlsym(driver, "cuMemFree_v2");
    int (*h2d)(uint64_t, const void *, size_t) = dlsym(driver, "cuMemcpyHtoD_v2");
    int (*d2h)(void *, uint64_t, size_t) = dlsym(driver, "cuMemcpyDtoH_v2");
    int (*memset32)(uint64_t, unsigned, size_t) = dlsym(driver, "cuMemsetD32_v2");
    int (*sync)(void) = dlsym(driver, "cuCtxSynchronize");
    int (*load_module)(void **, const void *) = dlsym(driver, "cuModuleLoadData");
    int (*function)(void **, void *, const char *) = dlsym(driver, "cuModuleGetFunction");
    int (*launch)(void *, unsigned, unsigned, unsigned, unsigned, unsigned, unsigned,
                  unsigned, void *, void **, void **) = dlsym(driver,"cuLaunchKernel");
    int result = init(0), devices = 0;
    printf("cuInit=%d\n", result); fflush(stdout);
    if (result) return 1;
    result = count(&devices);
    printf("cuDeviceGetCount=%d count=%d\n", result, devices); fflush(stdout);
    if (result || !devices) return 1;
    char device_name[256] = {0};
    result = name(device_name, sizeof(device_name), 0);
    printf("cuDeviceGetName=%d name=%s\n", result, device_name); fflush(stdout);
    if (result) return 1;
    void *ctx = NULL;
    result = primary(&ctx, 0);
    printf("cuDevicePrimaryCtxRetain=%d\n",result); fflush(stdout);
    if (result) return 1;
    result = current(ctx);
    printf("cuCtxSetCurrent=%d\n",result); fflush(stdout);
    if (result) return 1;
    uint64_t ptr = 0;
    result = alloc(&ptr, 4096);
    printf("cuMemAlloc=%d\n",result); fflush(stdout);
    if (result) return 1;
    uint32_t input[1024], output[1024];
    for (unsigned i=0; i<1024; i++) input[i]=i*37+5;
    result = h2d(ptr, input, sizeof(input));
    printf("cuMemcpyHtoD=%d\n",result); fflush(stdout);
    if(result) return 1;
    result = d2h(output, ptr, sizeof(output));
    printf("cuMemcpyDtoH=%d\n",result); fflush(stdout);
    if(result) return 1;
    for (unsigned i=0; i<1024; i++) if(input[i]!=output[i]) return 2;
    result = memset32(ptr, 0x12345678, 1024);
    printf("cuMemsetD32=%d\n",result); fflush(stdout);
    if(result) return 1;
    result = sync();
    printf("cuCtxSynchronize=%d\n",result); fflush(stdout);
    if(result) return 1;
    result = d2h(output, ptr, sizeof(output));
    printf("cuMemcpyDtoH after memset=%d\n",result); fflush(stdout);
    if(result) return 1;
    for(unsigned i=0;i<1024;i++) if(output[i]!=0x12345678) return 3;
    printf("PASS: real CUDA transfers and GPU memset\n"); fflush(stdout);
    const char *ptx =
        ".version 7.0\n.target sm_52\n.address_size 64\n"
        ".visible .entry add_one(.param .u64 p) {\n"
        ".reg .u64 %a; .reg .u32 %v; .reg .u32 %i; .reg .u64 %o;\n"
        "ld.param.u64 %a,[p]; mov.u32 %i,%tid.x; mul.wide.u32 %o,%i,4;\n"
        "add.u64 %a,%a,%o; ld.global.u32 %v,[%a]; add.u32 %v,%v,1;\n"
        "st.global.u32 [%a],%v; ret; }\n";
    void *module=NULL,*kernel=NULL;
    result = load_module(&module, ptx);
    printf("cuModuleLoadData=%d\n",result); fflush(stdout);
    if(result) return 1;
    result = function(&kernel,module,"add_one");
    printf("cuModuleGetFunction=%d\n",result); fflush(stdout);
    if(result) return 1;
    void *args[]={&ptr};
    result = launch(kernel,1,1,1,1024,1,1,0,NULL,args,NULL);
    printf("cuLaunchKernel=%d\n",result); fflush(stdout);
    if(result) return 1;
    result = sync();
    printf("cuCtxSynchronize after kernel=%d\n",result); fflush(stdout);
    if(result) return 1;
    result = d2h(output, ptr, sizeof(output));
    printf("cuMemcpyDtoH after kernel=%d\n",result); fflush(stdout);
    if(result) return 1;
    for(unsigned i=0;i<1024;i++) if(output[i]!=0x12345679) return 4;
    printf("PASS: CUDA GPU kernel executed and results verified\n"); fflush(stdout);
    result = free_gpu(ptr);
    printf("cuMemFree=%d\n", result);
    fflush(stdout);
    return result ? 1 : 0;
}
