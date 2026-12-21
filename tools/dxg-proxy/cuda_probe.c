/* Exercise the WSL CUDA driver through REMu's DXG transport. */
#include <dlfcn.h>
#include <stdio.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

int main(void)
{
    const char *library = getenv("REMU_CUDA_LIBRARY");
    void *driver = dlopen(library ? library : "/usr/lib/wsl/lib/libcuda.so.1", RTLD_NOW);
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
    if (getenv("REMU_CUDA_LIBRARY")) {
        int (*version_get)(int *) = dlsym(driver, "cuDriverGetVersion");
        int (*get_proc)(const char *, void **, int, uint64_t, int *) = dlsym(driver, "cuGetProcAddress_v2");
        int version = 0, status = -1;
        void *entry = NULL;
        if (!version_get || !get_proc || version_get(&version) ||
            get_proc("cuMemAlloc", &entry, version, 0, &status) || status || entry != (void *)alloc ||
            get_proc("cuRemuUnsupportedTest", &entry, version, 0, &status) || status != 1 || entry)
            return 1;
        printf("PASS: pre-init driver version and supported entry point query\n"); fflush(stdout);
    }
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
    if (getenv("REMU_CUDA_HOLD_SECONDS"))
        sleep((unsigned)atoi(getenv("REMU_CUDA_HOLD_SECONDS")));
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
        ".version 6.4\n.target sm_52\n.address_size 64\n"
        ".visible .entry add_one(.param .u64 p, .param .u32 delta) {\n"
        ".reg .u64 %a; .reg .u32 %v, %d; .reg .u32 %i; .reg .u64 %o;\n"
        "ld.param.u64 %a,[p]; mov.u32 %i,%tid.x; mul.wide.u32 %o,%i,4;\n"
        "ld.param.u32 %d,[delta]; add.u64 %a,%a,%o; ld.global.u32 %v,[%a]; add.u32 %v,%v,%d;\n"
        "st.global.u32 [%a],%v; ret; }\n";
    void *module=NULL,*kernel=NULL;
    result = load_module(&module, ptx);
    printf("cuModuleLoadData=%d\n",result); fflush(stdout);
    if(result) return 1;
    result = function(&kernel,module,"add_one");
    printf("cuModuleGetFunction=%d\n",result); fflush(stdout);
    if(result) return 1;
    uint32_t delta = 1;
    void *args[]={&ptr, &delta};
    unsigned char parameters[sizeof(ptr) + sizeof(delta)];
    memcpy(parameters, &ptr, sizeof(ptr));
    memcpy(parameters + sizeof(ptr), &delta, sizeof(delta));
    size_t parameter_size = sizeof(parameters);
    void *extra[] = {(void *)1, parameters, (void *)2, &parameter_size, NULL};
    result = launch(kernel,1,1,1,1024,1,1,0,NULL,
                    getenv("REMU_CUDA_PACKED_ARGS") ? NULL : args,
                    getenv("REMU_CUDA_PACKED_ARGS") ? extra : NULL);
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
    if (result) return 1;
    /* Larger-than-frame transfers exercise the CUDA proxy's chunking. */
    if (getenv("REMU_CUDA_LIBRARY")) {
        size_t bytes = 768 * 1024;
        unsigned char *src = malloc(bytes), *dst = malloc(bytes);
        int (*d2d)(uint64_t, uint64_t, size_t) = dlsym(driver, "cuMemcpyDtoD_v2");
        int (*info)(size_t *, size_t *) = dlsym(driver, "cuMemGetInfo_v2");
        int (*total_mem)(size_t *, int) = dlsym(driver, "cuDeviceTotalMem_v2");
        int (*attribute)(int *, int, int) = dlsym(driver, "cuDeviceGetAttribute");
        size_t available, total, device_bytes;
        int capability;
        const int compute_capability_major = 75;
        if (!d2d || !info || !total_mem || !attribute ||
            info(&available, &total) || total_mem(&device_bytes, 0) ||
            attribute(&capability, compute_capability_major, 0) || !total || !device_bytes || capability <= 0)
            return 5;
        if (!src || !dst) return 5;
        for (size_t i = 0; i < bytes; ++i) src[i] = (unsigned char)(i * 17 + i / 4096);
        uint64_t second = 0;
        if (alloc(&ptr, bytes) || alloc(&second, bytes) || h2d(ptr, src, bytes) ||
            d2d(second, ptr, bytes) || d2h(dst, second, bytes)) return 6;
        for (size_t i = 0; i < bytes; ++i) if (src[i] != dst[i]) return 7;
        if (free_gpu(ptr) || free_gpu(second)) return 8;
        free(src);
        free(dst);
        puts("PASS: 768 KiB CUDA roundtrip");
        /* Exercise a transfer which crosses the 32 MiB staging boundary. */
        bytes = 40 * 1024 * 1024 + 17;
        src = malloc(bytes);
        dst = malloc(bytes);
        if (!src || !dst) return 5;
        for (size_t i = 0; i < bytes; ++i) src[i] = (unsigned char)(i * 13 + i / 4096);
        if (alloc(&ptr, bytes) || h2d(ptr, src, bytes) || d2h(dst, ptr, bytes)) return 6;
        if (memcmp(src, dst, bytes)) return 7;
        if (getenv("REMU_CUDA_SNAPSHOT_PROBE")) {
            int (*save)(const char *) = dlsym(driver, "remu_cuda_snapshot_save");
            int (*restore)(const char *) = dlsym(driver, "remu_cuda_snapshot_restore");
            const char *path = "/tmp/remu-vram.snapshot";
            if (!save || !restore || save(path)) return 10;
            memset(dst, 0, bytes);
            if (h2d(ptr, dst, bytes) || restore(path) || d2h(dst, ptr, bytes) ||
                memcmp(src, dst, bytes) || unlink(path)) return 10;
            puts("PASS: 40 MiB legacy CUDA VRAM snapshot restored");
        }
        if (free_gpu(ptr)) return 7;
        free(src);
        free(dst);
        puts("PASS: 40 MiB CUDA staging boundary roundtrip");
        int (*unload)(void *) = dlsym(driver, "cuModuleUnload");
        int (*release)(int) = dlsym(driver, "cuDevicePrimaryCtxRelease_v2");
        if (!unload || !release || unload(module) ||
            launch(kernel, 1, 1, 1, 1, 1, 1, 0, NULL, args, NULL) != 400 || release(0)) return 9;
        puts("PASS: CUDA module and context released");
    }
    return 0;
}
