/* Compare the same CUDA Driver API workloads through DXG and CUDA Proxy. */
#define _POSIX_C_SOURCE 200809L
#include <dlfcn.h>
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

static int (*cuInit)(unsigned);
static int (*cuDeviceGetName)(char *, int, int);
static int (*cuDevicePrimaryCtxRetain)(void **, int);
static int (*cuCtxSetCurrent)(void *);
static int (*cuCtxSynchronize)(void);
static int (*cuMemAlloc_v2)(uint64_t *, size_t);
static int (*cuMemFree_v2)(uint64_t);
static int (*cuMemcpyHtoD_v2)(uint64_t, const void *, size_t);
static int (*cuMemcpyDtoH_v2)(void *, uint64_t, size_t);
static int (*cuMemcpyDtoD_v2)(uint64_t, uint64_t, size_t);
static int (*cuMemsetD32_v2)(uint64_t, unsigned, size_t);
static int (*cuModuleLoadData)(void **, const void *);
static int (*cuModuleGetFunction)(void **, void *, const char *);
static int (*cuModuleUnload)(void *);
static int (*cuLaunchKernel)(void *, unsigned, unsigned, unsigned, unsigned, unsigned,
                            unsigned, unsigned, void *, void **, void **);

#define CHECK(call) do { int rc = (call); if (rc) { \
    fprintf(stderr, "FAIL %s: CUDA error %d\n", #call, rc); exit(1); } } while (0)
#define LOAD(name) do { name = dlsym(driver, #name); if (!name) { \
    fprintf(stderr, "missing %s\n", #name); exit(1); } } while (0)

static double timestamp(void)
{
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts)) exit(1);
    return ts.tv_sec + ts.tv_nsec / 1e9;
}

static void report(const char *name, size_t amount, unsigned iterations, double elapsed)
{
    printf("BENCH %s %zu %u %.9f\n", name, amount, iterations, elapsed);
    fflush(stdout);
}

static void launch(void *kernel, uint64_t ptr, uint32_t scalar, unsigned blocks,
                   unsigned threads, int packed)
{
    void *args[] = {&ptr, &scalar};
    unsigned char buffer[sizeof(ptr) + sizeof(scalar)];
    memcpy(buffer, &ptr, sizeof(ptr));
    memcpy(buffer + sizeof(ptr), &scalar, sizeof(scalar));
    size_t size = sizeof(buffer);
    void *extra[] = {(void *)1, buffer, (void *)2, &size, NULL};
    CHECK(cuLaunchKernel(kernel, blocks, 1, 1, threads, 1, 1, 0, NULL,
                         packed ? NULL : args, packed ? extra : NULL));
}

static void transfers(uint64_t first, uint64_t second, unsigned char *source, unsigned char *dest)
{
    static const size_t sizes[] = {4096, 256 * 1024, 4 * 1024 * 1024, 16 * 1024 * 1024};
    static const unsigned loops[] = {500, 200, 32, 8};
    for (unsigned s = 0; s < sizeof(sizes) / sizeof(sizes[0]); ++s) {
        size_t bytes = sizes[s];
        unsigned n = loops[s];
        CHECK(cuMemcpyHtoD_v2(first, source, bytes));
        CHECK(cuMemcpyDtoH_v2(dest, first, bytes));
        CHECK(cuCtxSynchronize());
        if (memcmp(source, dest, bytes)) exit(2);
        double start = timestamp();
        for (unsigned i = 0; i < n; ++i) CHECK(cuMemcpyHtoD_v2(first, source, bytes));
        CHECK(cuCtxSynchronize());
        report("h2d", bytes, n, timestamp() - start);
        start = timestamp();
        for (unsigned i = 0; i < n; ++i) CHECK(cuMemcpyDtoH_v2(dest, first, bytes));
        CHECK(cuCtxSynchronize());
        report("d2h", bytes, n, timestamp() - start);
        if (memcmp(source, dest, bytes)) exit(2);
        CHECK(cuMemcpyDtoD_v2(second, first, bytes));
        CHECK(cuCtxSynchronize());
        start = timestamp();
        for (unsigned i = 0; i < n; ++i) CHECK(cuMemcpyDtoD_v2(second, first, bytes));
        CHECK(cuCtxSynchronize());
        report("d2d", bytes, n, timestamp() - start);
        CHECK(cuMemcpyDtoH_v2(dest, second, bytes));
        if (memcmp(source, dest, bytes)) exit(2);
    }
}

static void latency(void *kernel, uint64_t ptr)
{
    const unsigned n = 400;
    for (int packed = 0; packed < 2; ++packed) {
        CHECK(cuMemsetD32_v2(ptr, 0, 1));
        for (unsigned i = 0; i < 20; ++i) {
            launch(kernel, ptr, 1, 1, 1, packed);
            CHECK(cuCtxSynchronize());
        }
        double start = timestamp();
        for (unsigned i = 0; i < n; ++i) {
            launch(kernel, ptr, 1, 1, 1, packed);
            CHECK(cuCtxSynchronize());
        }
        report(packed ? "launch_sync_packed" : "launch_sync_params", 0, n, timestamp() - start);
        uint32_t value;
        CHECK(cuMemcpyDtoH_v2(&value, ptr, sizeof(value)));
        if (value != n + 20) exit(3);
        start = timestamp();
        for (unsigned i = 0; i < n; ++i) launch(kernel, ptr, 1, 1, 1, packed);
        CHECK(cuCtxSynchronize());
        report(packed ? "launch_batch_packed" : "launch_batch_params", 0, n, timestamp() - start);
        CHECK(cuMemcpyDtoH_v2(&value, ptr, sizeof(value)));
        if (value != 2 * n + 20) exit(3);
    }
}

static void compute(void *kernel, uint64_t ptr, float *dest)
{
    const unsigned blocks = 1024, threads = 256, fmas = 2048, n = 30;
    for (unsigned i = 0; i < 5; ++i) launch(kernel, ptr, fmas, blocks, threads, 1);
    CHECK(cuCtxSynchronize());
    double start = timestamp();
    for (unsigned i = 0; i < n; ++i) launch(kernel, ptr, fmas, blocks, threads, 1);
    CHECK(cuCtxSynchronize());
    report("fp32_fma", (size_t)blocks * threads * fmas * 2, n, timestamp() - start);
    CHECK(cuMemcpyDtoH_v2(dest, ptr, blocks * threads * sizeof(float)));
    float expected = 1.0f;
    for (unsigned i = 0; i < fmas; ++i) expected = fmaf(expected, 0x1.000002p+0f, 0x1p-20f);
    for (unsigned i = 0; i < blocks * threads; ++i) {
        if (dest[i] != expected) {
            fprintf(stderr, "FMA result differs at %u: %f != %f\n", i, dest[i], expected);
            exit(4);
        }
    }
}

int main(int argc, char **argv)
{
    if (argc != 2) return 2;
    void *driver = dlopen(argv[1], RTLD_NOW);
    if (!driver) { fprintf(stderr, "%s\n", dlerror()); return 1; }
    LOAD(cuInit); LOAD(cuDeviceGetName); LOAD(cuDevicePrimaryCtxRetain); LOAD(cuCtxSetCurrent);
    LOAD(cuCtxSynchronize); LOAD(cuMemAlloc_v2); LOAD(cuMemFree_v2); LOAD(cuMemcpyHtoD_v2);
    LOAD(cuMemcpyDtoH_v2); LOAD(cuMemcpyDtoD_v2); LOAD(cuMemsetD32_v2); LOAD(cuModuleLoadData);
    LOAD(cuModuleGetFunction); LOAD(cuModuleUnload); LOAD(cuLaunchKernel);
    CHECK(cuInit(0));
    char device[256] = {0};
    CHECK(cuDeviceGetName(device, sizeof(device), 0));
    printf("GPU %s\n", device);
    void *context = NULL;
    CHECK(cuDevicePrimaryCtxRetain(&context, 0));
    CHECK(cuCtxSetCurrent(context));
    const size_t bytes = 16 * 1024 * 1024;
    unsigned char *source = malloc(bytes), *dest = malloc(bytes);
    if (!source || !dest) return 1;
    for (size_t i = 0; i < bytes; ++i) source[i] = (unsigned char)(i * 17 + i / 4096);
    memset(dest, 0, bytes);
    uint64_t first, second;
    CHECK(cuMemAlloc_v2(&first, bytes));
    CHECK(cuMemAlloc_v2(&second, bytes));
    const char *ptx =
        ".version 6.4\n.target sm_52\n.address_size 64\n"
        ".visible .entry bump(.param .u64 a, .param .u32 delta) {\n"
        ".reg .u64 %p; .reg .u32 %v, %d; ld.param.u64 %p,[a]; ld.param.u32 %d,[delta];\n"
        "ld.global.u32 %v,[%p]; add.u32 %v,%v,%d; st.global.u32 [%p],%v; ret; }\n"
        ".visible .entry fmas(.param .u64 a, .param .u32 loops) {\n"
        ".reg .pred %done; .reg .u64 %p,%o; .reg .u32 %t,%b,%i,%n; .reg .f32 %x;\n"
        "ld.param.u64 %p,[a]; ld.param.u32 %n,[loops]; mov.u32 %t,%tid.x; mov.u32 %b,%ctaid.x;\n"
        "mad.lo.u32 %i,%b,256,%t; mul.wide.u32 %o,%i,4; add.u64 %p,%p,%o; mov.f32 %x,0f3f800000;\n"
        "L: fma.rn.f32 %x,%x,0f3f800001,0f35800000; sub.u32 %n,%n,1; setp.ne.u32 %done,%n,0; @%done bra L;\n"
        "st.global.f32 [%p],%x; ret; }\n";
    void *module = NULL, *bump = NULL, *fmas = NULL;
    CHECK(cuModuleLoadData(&module, ptx));
    CHECK(cuModuleGetFunction(&bump, module, "bump"));
    CHECK(cuModuleGetFunction(&fmas, module, "fmas"));
    latency(bump, first);
    transfers(first, second, source, dest);
    compute(fmas, first, (float *)dest);
    CHECK(cuModuleUnload(module));
    CHECK(cuMemFree_v2(first));
    CHECK(cuMemFree_v2(second));
    puts("BENCH_PASS checked GPU output");
    free(source); free(dest);
    return 0;
}
