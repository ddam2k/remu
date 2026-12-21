/* Guest-side CUDA Driver API proxy. */
#define _GNU_SOURCE
#include "protocol.h"
#include "driver.h"
#include "compat_protocol.h"
#include "snapshot.h"
#include <fcntl.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_mutex_t context_lock = PTHREAD_MUTEX_INITIALIZER;
static int fd = -1;
static pid_t owner;
static unsigned retains;
static CUdevice retained_device;
static uintptr_t context_id;
static _Thread_local CUcontext current;
static unsigned char *staging;
static uint64_t mailbox_sequence;
static _Atomic int incomplete_snapshot_restore;
static _Thread_local int restoring_snapshot;

static uint64_t monotonic_ns(void)
{
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return (uint64_t)now.tv_sec * 1000000000 + now.tv_nsec;
}

static void cpu_relax(void)
{
#if defined(__x86_64__)
    __asm__ volatile("pause" ::: "memory");
#elif defined(__aarch64__)
    __asm__ volatile("yield" ::: "memory");
#else
    atomic_signal_fence(memory_order_seq_cst);
#endif
}

/* The caller holds the transport lock. A request is submitted exactly once:
 * either the ready worker accepts the mailbox, or we use the normal ioctl.
 * A slow accepted request is waited on through WAIT_SHARED, never replayed. */
static int mailbox_exchange(unsigned char *packet, size_t total, CUresult *result)
{
    uint32_t command = read32(packet);
    if (!staging || (command != LAUNCH && command != SYNC)) return 0;
    struct cuda_mailbox *mailbox = (void *)(staging + CUDA_TRANSFER_SIZE);
    if (total > sizeof(mailbox->packet) ||
        atomic_load_explicit(&mailbox->state, memory_order_acquire) != MAILBOX_READY) return 0;
    uint64_t sequence = ++mailbox_sequence;
    if (!sequence) sequence = ++mailbox_sequence;
    memcpy(mailbox->packet, packet, total);
    atomic_store_explicit(&mailbox->sequence, sequence, memory_order_relaxed);
    uint32_t ready = MAILBOX_READY;
    if (!atomic_compare_exchange_strong_explicit(&mailbox->state, &ready, MAILBOX_REQUEST,
                                                memory_order_release, memory_order_relaxed)) return 0;
    uint64_t deadline = monotonic_ns() + 250000;
    while (atomic_load_explicit(&mailbox->completed, memory_order_acquire) != sequence) {
        if (monotonic_ns() >= deadline) {
            unsigned char wait[CUDA_HEADER_SIZE + 8] = {0};
            write32(wait, WAIT_SHARED);
            write32(wait + 4, 8);
            write32(wait + 12, CUDA_WIRE_VERSION);
            write64(wait + CUDA_HEADER_SIZE, sequence);
            if (ioctl(fd, CUDA_PACKET_IOCTL, wait) || read32(wait + 8) ||
                atomic_load_explicit(&mailbox->completed, memory_order_acquire) != sequence) {
                *result = CUDA_UNKNOWN;
                return 1;
            }
            break;
        }
        cpu_relax();
    }
    if (read32(mailbox->packet) != command || read32(mailbox->packet + 4) != total - CUDA_HEADER_SIZE ||
        read32(mailbox->packet + 12) != CUDA_WIRE_VERSION) {
        *result = CUDA_UNKNOWN;
        return 1;
    }
    memcpy(packet, mailbox->packet, total);
    *result = read32(packet + 8);
    return 1;
}

struct parameter { uint32_t offset, size; };
struct kernel_layout {
    uint32_t module;
    struct parameter *parameters;
    size_t count, size;
    int cached;
};
static struct kernel_layout layouts[CUDA_MAX_OBJECTS];

static void clear_layout(struct kernel_layout *layout)
{
    free(layout->parameters);
    memset(layout, 0, sizeof(*layout));
}

static int context_active(void)
{
    return retains && current == (CUcontext)context_id;
}

static CUresult exchange(uint32_t command, unsigned char *body, size_t size)
{
    if (atomic_load(&incomplete_snapshot_restore) && !restoring_snapshot && command != PRIMARY_RELEASE)
        return CUDA_INVALID_CONTEXT;
    if (size > CUDA_MAX_BODY) return CUDA_INVALID;
    unsigned char local[512];
    unsigned char *packet = CUDA_HEADER_SIZE + size <= sizeof(local) ? local : malloc(CUDA_HEADER_SIZE + size);
    if (!packet) return CUDA_OOM;
    write32(packet, command);
    write32(packet + 4, size);
    write32(packet + 8, 0);
    write32(packet + 12, CUDA_WIRE_VERSION);
    if (size) memcpy(packet + CUDA_HEADER_SIZE, body, size);
    pthread_mutex_lock(&lock);
    CUresult rc = CUDA_NOT_INITIALIZED;
    if (fd >= 0 && owner == getpid()) {
        if (!mailbox_exchange(packet, CUDA_HEADER_SIZE + size, &rc)) {
            int ret = ioctl(fd, CUDA_PACKET_IOCTL, packet);
            rc = ret ? CUDA_UNKNOWN : (CUresult)read32(packet + 8);
        }
    }
    pthread_mutex_unlock(&lock);
    if (!rc && size) memcpy(body, packet + CUDA_HEADER_SIZE, size);
    if (packet != local) free(packet);
    return rc;
}

/* context_lock is held by callers, including pre-initialization version queries. */
static CUresult open_transport(void)
{
    pthread_mutex_lock(&lock);
    if (fd < 0) {
        fd = open("/dev/dxg", O_RDWR | O_CLOEXEC);
        owner = getpid();
    }
    int initialized = fd >= 0 && owner == getpid();
    pthread_mutex_unlock(&lock);
    if (!initialized) return CUDA_NOT_INITIALIZED;
    CUresult rc = CUDA_OK;
    if (!staging) {
        void *mapping = mmap(NULL, CUDA_STAGING_SIZE, PROT_READ | PROT_WRITE,
                             MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (mapping == MAP_FAILED) rc = CUDA_OOM;
        else {
            madvise(mapping, CUDA_STAGING_SIZE, MADV_DONTFORK);
            madvise(mapping, CUDA_STAGING_SIZE, MADV_HUGEPAGE);
            memset(mapping, 0, CUDA_STAGING_SIZE);
            struct cuda_mailbox *mailbox = (void *)((unsigned char *)mapping + CUDA_TRANSFER_SIZE);
            atomic_init(&mailbox->state, MAILBOX_IDLE);
            atomic_init(&mailbox->sequence, 0);
            atomic_init(&mailbox->completed, 0);
            mailbox_sequence = 0;
            struct cuda_staging_user request = {(uintptr_t)mapping, CUDA_STAGING_SIZE};
            pthread_mutex_lock(&lock);
            int result = ioctl(fd, CUDA_STAGING_IOCTL, &request);
            pthread_mutex_unlock(&lock);
            if (result) {
                munmap(mapping, CUDA_STAGING_SIZE);
                rc = CUDA_UNKNOWN;
            } else staging = mapping;
        }
        if (rc) {
            /* Closing resets any partly initialized host session and drops its pins. */
            pthread_mutex_lock(&lock);
            close(fd);
            fd = -1;
            pthread_mutex_unlock(&lock);
        }
    }
    return rc;
}

CUresult cuInit(unsigned flags)
{
    pthread_mutex_lock(&context_lock);
    CUresult rc = open_transport();
    if (!rc) {
        unsigned char b[4];
        write32(b, flags);
        rc = exchange(INIT, b, sizeof(b));
    }
    pthread_mutex_unlock(&context_lock);
    return rc;
}
static CUresult integer_query(uint32_t command, int *value)
{
    if (!value) return CUDA_INVALID;
    unsigned char b[4] = {0};
    CUresult rc = exchange(command, b, sizeof(b));
    if (!rc) *value = read32(b);
    return rc;
}
CUresult cuDriverGetVersion(int *version)
{
    if (!version) return CUDA_INVALID;
    static int driver_version;
    pthread_mutex_lock(&context_lock);
    CUresult rc = CUDA_OK;
    if (!driver_version) {
        rc = open_transport();
        if (!rc) rc = integer_query(DRIVER_VERSION, &driver_version);
    }
    if (!rc) *version = driver_version;
    pthread_mutex_unlock(&context_lock);
    return rc;
}
CUresult cuDeviceGetCount(int *count) { return integer_query(DEVICE_COUNT, count); }
CUresult cuDeviceGet(CUdevice *device, int ordinal)
{
    int count;
    if (!device) return CUDA_INVALID;
    CUresult rc = cuDeviceGetCount(&count);
    if (rc) return rc;
    if (ordinal < 0 || ordinal >= count) return 101;
    *device = ordinal;
    return CUDA_OK;
}
CUresult cuDeviceGetName(char *name, int len, CUdevice device)
{
    if (!name || len <= 0 || len > 1024) return CUDA_INVALID;
    unsigned char b[1028] = {0};
    write32(b, device);
    CUresult rc = exchange(DEVICE_NAME, b, len + 4);
    if (!rc) memcpy(name, b + 4, len);
    return rc;
}
CUresult cuDeviceGetAttribute(int *value, int attribute, CUdevice device)
{
    if (!value) return CUDA_INVALID;
    unsigned char b[8];
    write32(b, device);
    write32(b + 4, attribute);
    CUresult rc = exchange(DEVICE_ATTRIBUTE, b, sizeof(b));
    if (!rc) *value = read32(b);
    return rc;
}
CUresult cuDeviceTotalMem_v2(size_t *size, CUdevice device)
{
    if (!size) return CUDA_INVALID;
    unsigned char b[8] = {0};
    write32(b, device);
    CUresult rc = exchange(DEVICE_TOTAL_MEM, b, sizeof(b));
    if (!rc) *size = read64(b);
    return rc;
}
CUresult cuDevicePrimaryCtxRetain(CUcontext *ctx, CUdevice device)
{
    if (!ctx) return CUDA_INVALID;
    unsigned char b[4];
    write32(b, device);
    pthread_mutex_lock(&context_lock);
    CUresult rc = exchange(PRIMARY_RETAIN, b, sizeof(b));
    if (!rc) {
        if (!retains) ++context_id;
        ++retains;
        retained_device = device;
        *ctx = (CUcontext)context_id;
    }
    pthread_mutex_unlock(&context_lock);
    return rc;
}
CUresult cuDevicePrimaryCtxRelease_v2(CUdevice device)
{
    unsigned char b[4];
    write32(b, device);
    pthread_mutex_lock(&context_lock);
    CUresult rc = CUDA_INVALID;
    if (retains && device == retained_device) {
        rc = exchange(PRIMARY_RELEASE, b, sizeof(b));
        if (!rc && !--retains) {
            current = NULL;
            atomic_store(&incomplete_snapshot_restore, 0);
            for (unsigned i = 0; i < CUDA_MAX_OBJECTS; ++i) clear_layout(&layouts[i]);
        }
    }
    pthread_mutex_unlock(&context_lock);
    return rc;
}
CUresult cuDevicePrimaryCtxRelease(CUdevice device) { return cuDevicePrimaryCtxRelease_v2(device); }
CUresult cuCtxSetCurrent(CUcontext ctx)
{
    pthread_mutex_lock(&context_lock);
    CUresult rc = ctx && (ctx != (CUcontext)context_id || !retains) ? CUDA_INVALID_CONTEXT : CUDA_OK;
    if (!rc) current = ctx;
    pthread_mutex_unlock(&context_lock);
    return rc;
}
CUresult cuCtxGetCurrent(CUcontext *ctx)
{
    if (!ctx) return CUDA_INVALID;
    pthread_mutex_lock(&context_lock);
    *ctx = retains && current == (CUcontext)context_id ? current : NULL;
    pthread_mutex_unlock(&context_lock);
    return CUDA_OK;
}
CUresult cuCtxGetDevice(CUdevice *device)
{
    if (!device) return CUDA_INVALID;
    pthread_mutex_lock(&context_lock);
    CUresult rc = retains && current == (CUcontext)context_id ? CUDA_OK : CUDA_INVALID_CONTEXT;
    if (!rc) *device = retained_device;
    pthread_mutex_unlock(&context_lock);
    return rc;
}
static CUresult in_context(uint32_t command, unsigned char *body, size_t size)
{
    pthread_mutex_lock(&context_lock);
    CUresult rc = CUDA_INVALID_CONTEXT;
    if (context_active()) rc = exchange(command, body, size);
    pthread_mutex_unlock(&context_lock);
    return rc;
}
CUresult cuCtxSynchronize(void) { return in_context(SYNC, NULL, 0); }
CUresult cuMemAlloc_v2(CUdeviceptr *ptr, size_t size)
{
    if (!ptr || !size) return CUDA_INVALID;
    unsigned char b[8];
    write64(b, size);
    CUresult rc = in_context(ALLOC, b, sizeof(b));
    if (!rc) *ptr = read64(b);
    return rc;
}
CUresult cuMemFree_v2(CUdeviceptr ptr)
{
    unsigned char b[8];
    write64(b, ptr);
    return in_context(FREE, b, sizeof(b));
}
static CUresult copy_host(uint32_t command, CUdeviceptr ptr, void *host, size_t size)
{
    if ((!host && size) || size > UINT64_MAX - ptr) return CUDA_INVALID;
    if (!size) return CUDA_OK;
    pthread_mutex_lock(&context_lock);
    if (!context_active() || !staging) {
        pthread_mutex_unlock(&context_lock);
        return CUDA_INVALID_CONTEXT;
    }
    unsigned char b[16];
    CUresult rc = CUDA_OK;
    unsigned char *bytes = host;
    while (size) {
        size_t chunk = size < CUDA_TRANSFER_SIZE ? size : CUDA_TRANSFER_SIZE;
        write64(b, ptr);
        write64(b + 8, chunk);
        if (command == H2D) memcpy(staging, bytes, chunk);
        rc = exchange(command, b, sizeof(b));
        if (rc) break;
        if (command == D2H) memcpy(bytes, staging, chunk);
        bytes += chunk;
        ptr += chunk;
        size -= chunk;
    }
    pthread_mutex_unlock(&context_lock);
    return rc;
}
CUresult cuMemcpyHtoD_v2(CUdeviceptr dst, const void *src, size_t size)
{ return copy_host(H2D, dst, (void *)src, size); }
CUresult cuMemcpyDtoH_v2(void *dst, CUdeviceptr src, size_t size)
{ return copy_host(D2H, src, dst, size); }

/* A checkpoint of all live cuMemAlloc allocations in the current proxy
 * session. The native context and CUDA objects stay live, keeping every
 * device address valid even on drivers without the CUDA VMM API. */
static const unsigned char snapshot_magic[8] = {'R','M','U','V','R','A','M',1};

struct snapshot_layout {
    unsigned char info[CUDA_SNAPSHOT_INFO_SIZE];
    unsigned char *entries;
    size_t count, bytes;
    uint64_t data_size;
};

static CUresult snapshot_inventory(struct snapshot_layout *layout)
{
    CUresult rc = exchange(SYNC, NULL, 0);
    if (rc) return rc;
    rc = exchange(SNAPSHOT_INFO, layout->info, sizeof(layout->info));
    if (rc) return rc;
    uint64_t count = read64(layout->info + 16);
    if (count > SIZE_MAX / CUDA_SNAPSHOT_ENTRY_SIZE) return CUDA_INVALID;
    layout->count = count;
    layout->bytes = layout->count * CUDA_SNAPSHOT_ENTRY_SIZE;
    layout->entries = malloc(layout->bytes ? layout->bytes : 1);
    if (!layout->entries) return CUDA_OOM;
    unsigned char batch[8 + CUDA_SNAPSHOT_BATCH * CUDA_SNAPSHOT_ENTRY_SIZE];
    for (size_t start = 0; start < layout->count;) {
        size_t take = layout->count - start;
        if (take > CUDA_SNAPSHOT_BATCH) take = CUDA_SNAPSHOT_BATCH;
        size_t bytes = take * CUDA_SNAPSHOT_ENTRY_SIZE;
        write64(batch, start);
        memset(batch + 8, 0, bytes);
        rc = exchange(SNAPSHOT_ALLOCATIONS, batch, 8 + bytes);
        if (rc) return rc;
        memcpy(layout->entries + start * CUDA_SNAPSHOT_ENTRY_SIZE, batch + 8, bytes);
        start += take;
    }
    for (size_t i = 0; i < layout->count; ++i) {
        const unsigned char *entry = layout->entries + i * CUDA_SNAPSHOT_ENTRY_SIZE;
        uint64_t address = read64(entry + 8), size = read64(entry + 16);
        if (!size || size > UINT64_MAX - address || size > UINT64_MAX - layout->data_size)
            return CUDA_INVALID;
        layout->data_size += size;
    }
    return CUDA_OK;
}

static uint64_t snapshot_checksum(uint64_t hash, const unsigned char *data, size_t size)
{
    for (size_t i = 0; i < size; ++i) {
        hash ^= data[i];
        hash *= UINT64_C(1099511628211);
    }
    return hash;
}

static int snapshot_write(FILE *file, const void *data, size_t size)
{
    return fwrite(data, 1, size, file) == size;
}

static int snapshot_read(FILE *file, void *data, size_t size)
{
    return fread(data, 1, size, file) == size;
}

static CUresult snapshot_transfer(FILE *file, const struct snapshot_layout *layout, int restore, uint64_t *hash)
{
    unsigned char request[16];
    for (size_t i = 0; i < layout->count; ++i) {
        const unsigned char *entry = layout->entries + i * CUDA_SNAPSHOT_ENTRY_SIZE;
        uint64_t address = read64(entry + 8), remaining = read64(entry + 16);
        while (remaining) {
            size_t chunk = remaining < CUDA_TRANSFER_SIZE ? remaining : CUDA_TRANSFER_SIZE;
            write64(request, address);
            write64(request + 8, chunk);
            if (restore) {
                if (!snapshot_read(file, staging, chunk)) return CUDA_INVALID;
                *hash = snapshot_checksum(*hash, staging, chunk);
                atomic_store(&incomplete_snapshot_restore, 1);
            }
            CUresult rc = exchange(restore ? H2D : D2H, request, sizeof(request));
            if (rc) return rc;
            if (!restore) {
                *hash = snapshot_checksum(*hash, staging, chunk);
                if (!snapshot_write(file, staging, chunk)) return CUDA_UNKNOWN;
            }
            address += chunk;
            remaining -= chunk;
        }
    }
    return CUDA_OK;
}

static CUresult snapshot_save_file(const char *path, const struct snapshot_layout *layout)
{
    size_t len = strlen(path);
    if (len > SIZE_MAX - sizeof(".XXXXXX")) return CUDA_INVALID;
    char *temporary = malloc(len + sizeof(".XXXXXX"));
    if (!temporary) return CUDA_OOM;
    memcpy(temporary, path, len);
    memcpy(temporary + len, ".XXXXXX", sizeof(".XXXXXX"));
    int descriptor = mkstemp(temporary);
    FILE *file = descriptor < 0 ? NULL : fdopen(descriptor, "wb");
    CUresult rc = CUDA_UNKNOWN;
    if (file) {
        if (snapshot_write(file, snapshot_magic, sizeof(snapshot_magic)) &&
            snapshot_write(file, layout->info, sizeof(layout->info)) &&
            snapshot_write(file, layout->entries, layout->bytes)) {
            uint64_t hash = UINT64_C(14695981039346656037);
            rc = snapshot_transfer(file, layout, 0, &hash);
            unsigned char footer[8];
            write64(footer, hash);
            if (!rc && (!snapshot_write(file, footer, sizeof(footer)) || fflush(file) || fsync(descriptor)))
                rc = CUDA_UNKNOWN;
        }
        if (fclose(file) && !rc) rc = CUDA_UNKNOWN;
        if (!rc && rename(temporary, path)) rc = CUDA_UNKNOWN;
    } else if (descriptor >= 0) close(descriptor);
    if (descriptor >= 0 && rc) unlink(temporary);
    free(temporary);
    return rc;
}

static CUresult snapshot_restore_file(const char *path, const struct snapshot_layout *layout)
{
    int descriptor = open(path, O_RDONLY | O_CLOEXEC | O_NONBLOCK);
    if (descriptor < 0) return CUDA_UNKNOWN;
    FILE *file = fdopen(descriptor, "rb");
    if (!file) { close(descriptor); return CUDA_UNKNOWN; }
    CUresult rc = CUDA_INVALID;
    unsigned char header[sizeof(snapshot_magic) + CUDA_SNAPSHOT_INFO_SIZE];
    struct stat info;
    uint64_t overhead = sizeof(header) + sizeof(uint64_t);
    if (layout->bytes > UINT64_MAX - overhead || layout->data_size > UINT64_MAX - overhead - layout->bytes ||
        fstat(descriptor, &info) || !S_ISREG(info.st_mode) || info.st_size < 0 ||
        (uint64_t)info.st_size != overhead + layout->bytes + layout->data_size ||
        !snapshot_read(file, header, sizeof(header)) || memcmp(header, snapshot_magic, sizeof(snapshot_magic)) ||
        memcmp(header + sizeof(snapshot_magic), layout->info, sizeof(layout->info))) goto done;
    /* Validate all allocation IDs, addresses and sizes before writing VRAM. */
    for (size_t offset = 0; offset < layout->bytes;) {
        size_t chunk = layout->bytes - offset;
        if (chunk > CUDA_TRANSFER_SIZE) chunk = CUDA_TRANSFER_SIZE;
        if (!snapshot_read(file, staging, chunk) || memcmp(staging, layout->entries + offset, chunk)) goto done;
        offset += chunk;
    }
    off_t payload = ftello(file);
    if (payload < 0) goto done;
    uint64_t remaining = layout->data_size, hash = UINT64_C(14695981039346656037);
    while (remaining) {
        size_t chunk = remaining < CUDA_TRANSFER_SIZE ? remaining : CUDA_TRANSFER_SIZE;
        if (!snapshot_read(file, staging, chunk)) goto done;
        hash = snapshot_checksum(hash, staging, chunk);
        remaining -= chunk;
    }
    unsigned char footer[8];
    if (!snapshot_read(file, footer, sizeof(footer)) || read64(footer) != hash || fseeko(file, payload, SEEK_SET)) goto done;
    uint64_t transferred_hash = UINT64_C(14695981039346656037);
    rc = snapshot_transfer(file, layout, 1, &transferred_hash);
    if (!rc && transferred_hash != hash) rc = CUDA_INVALID;
    if (!rc) rc = exchange(SYNC, NULL, 0);
    if (!rc) atomic_store(&incomplete_snapshot_restore, 0);
done:
    fclose(file);
    return rc;
}

static CUresult snapshot(const char *path, int restore)
{
    if (!path || !*path) return CUDA_INVALID;
    pthread_mutex_lock(&context_lock);
    CUresult rc = CUDA_INVALID_CONTEXT;
    struct snapshot_layout layout = {0};
    restoring_snapshot = restore;
    if (context_active() && staging) {
        rc = snapshot_inventory(&layout);
        if (!rc) rc = restore ? snapshot_restore_file(path, &layout) : snapshot_save_file(path, &layout);
    }
    restoring_snapshot = 0;
    free(layout.entries);
    pthread_mutex_unlock(&context_lock);
    return rc;
}

CUresult remu_cuda_snapshot_save(const char *path) { return snapshot(path, 0); }
CUresult remu_cuda_snapshot_restore(const char *path) { return snapshot(path, 1); }

CUresult cuMemcpyDtoD_v2(CUdeviceptr dst, CUdeviceptr src, size_t size)
{
    unsigned char b[24];
    write64(b, dst); write64(b + 8, src); write64(b + 16, size);
    return in_context(D2D, b, sizeof(b));
}
CUresult cuMemsetD32_v2(CUdeviceptr ptr, unsigned value, size_t count)
{
    unsigned char b[20];
    write64(b, ptr); write32(b + 8, value); write64(b + 12, count);
    return in_context(MEMSET32, b, sizeof(b));
}
CUresult cuMemGetInfo_v2(size_t *free_bytes, size_t *total)
{
    if (!free_bytes || !total) return CUDA_INVALID;
    unsigned char b[16] = {0};
    CUresult rc = in_context(MEM_INFO, b, sizeof(b));
    if (!rc) { *free_bytes = read64(b); *total = read64(b + 8); }
    return rc;
}
static CUresult get_object(uint32_t command, void **out, uint32_t parent, const char *text)
{
    if (!text || !out) return CUDA_INVALID;
    size_t size = strnlen(text, CUDA_MAX_BODY - 4);
    if (size == CUDA_MAX_BODY - 4) return CUDA_NOT_SUPPORTED;
    unsigned char *b = malloc(size + 5);
    if (!b) return CUDA_OOM;
    write32(b, parent);
    memcpy(b + 4, text, size + 1);
    pthread_mutex_lock(&context_lock);
    CUresult rc = context_active() ? exchange(command, b, size + 5) : CUDA_INVALID_CONTEXT;
    if (!rc) {
        uint32_t id = read32(b);
        if (!id || id > CUDA_MAX_OBJECTS) rc = CUDA_UNKNOWN;
        else {
            if (command == FUNCTION_GET) layouts[id - 1].module = parent;
            *out = (void *)(uintptr_t)id;
        }
    }
    pthread_mutex_unlock(&context_lock);
    free(b);
    return rc;
}
CUresult cuModuleLoadData(CUmodule *module, const void *ptx)
{
    /* Only textual PTX modules are supported by this protocol. */
    return get_object(MODULE_LOAD, module, 0, ptx);
}
int remu_cuda_load_image(const void *image, size_t size, void **module)
{
    if (!image || !module || size < 16 || size > (512u << 20)) return CUDA_INVALID;
    pthread_mutex_lock(&context_lock);
    CUresult rc = context_active() ? CUDA_OK : CUDA_INVALID_CONTEXT;
    if (!rc) {
        unsigned char b[16];
        write64(b, size);
        rc = exchange(IMAGE_BEGIN, b, 8);
        if (!rc) {
            for (size_t offset = 0; offset < size && !rc;) {
                size_t chunk = size - offset < CUDA_TRANSFER_SIZE ? size - offset : CUDA_TRANSFER_SIZE;
                memcpy(staging, (const unsigned char *)image + offset, chunk);
                write64(b, offset); write64(b + 8, chunk);
                rc = exchange(IMAGE_CHUNK, b, sizeof(b));
                offset += chunk;
            }
            if (!rc) {
                memset(b, 0, 4);
                rc = exchange(IMAGE_LOAD, b, 4);
                if (!rc) *module = (void *)(uintptr_t)read32(b);
            }
            if (rc) exchange(IMAGE_ABORT, NULL, 0);
        }
    }
    pthread_mutex_unlock(&context_lock);
    return rc;
}
CUresult cuModuleUnload(CUmodule module)
{
    uintptr_t id = (uintptr_t)module;
    if (!id || id > CUDA_MAX_OBJECTS) return CUDA_INVALID_HANDLE;
    unsigned char b[4];
    write32(b, id);
    pthread_mutex_lock(&context_lock);
    CUresult rc = context_active() ? exchange(MODULE_UNLOAD, b, sizeof(b)) : CUDA_INVALID_CONTEXT;
    if (!rc)
        for (unsigned i = 0; i < CUDA_MAX_OBJECTS; ++i)
            if (layouts[i].module == id) clear_layout(&layouts[i]);
    pthread_mutex_unlock(&context_lock);
    return rc;
}
CUresult cuModuleGetFunction(CUfunction *function, CUmodule module, const char *name)
{
    uintptr_t id = (uintptr_t)module;
    if (!id || id > CUDA_MAX_OBJECTS) return CUDA_INVALID_HANDLE;
    return get_object(FUNCTION_GET, function, id, name);
}

/* context_lock protects the layout table and prevents release/unload during a launch. */
static CUresult query_parameter(uint32_t function, size_t index, size_t *offset, size_t *size)
{
    unsigned char b[16] = {0};
    write32(b, function); write32(b + 4, index);
    CUresult rc = exchange(PARAM_INFO, b, sizeof(b));
    if (!rc) { *offset = read64(b); *size = read64(b + 8); }
    return rc;
}

static CUresult cache_layout(uint32_t function, struct kernel_layout *layout)
{
    struct parameter *parameters = NULL;
    size_t capacity = 0, count = 0, bytes = 0;
    CUresult rc;
    for (;;) {
        size_t offset, size;
        rc = query_parameter(function, count, &offset, &size);
        if (rc == CUDA_INVALID) {
            layout->parameters = parameters;
            layout->count = count;
            layout->size = bytes;
            layout->cached = 1;
            return CUDA_OK;
        }
        if (rc) break;
        if (!size || offset > CUDA_MAX_BODY - 36 || size > CUDA_MAX_BODY - 36 - offset || count >= CUDA_MAX_BODY - 36) {
            rc = CUDA_INVALID;
            break;
        }
        if (count == capacity) {
            size_t next = capacity ? capacity * 2 : 8;
            struct parameter *grown = realloc(parameters, next * sizeof(*parameters));
            if (!grown) { rc = CUDA_OOM; break; }
            parameters = grown;
            capacity = next;
        }
        parameters[count++] = (struct parameter){offset, size};
        if (offset + size > bytes) bytes = offset + size;
    }
    free(parameters);
    return rc;
}

CUresult cuFuncGetParamInfo(CUfunction function, size_t index, size_t *offset, size_t *size)
{
    if (!offset || !size || index > UINT32_MAX) return CUDA_INVALID;
    uintptr_t id = (uintptr_t)function;
    if (!id || id > CUDA_MAX_OBJECTS) return CUDA_INVALID_HANDLE;
    pthread_mutex_lock(&context_lock);
    struct kernel_layout *layout = &layouts[id - 1];
    CUresult rc = CUDA_OK;
    if (!context_active()) rc = CUDA_INVALID_CONTEXT;
    else if (!layout->module) rc = CUDA_INVALID_HANDLE;
    else if (!layout->cached) rc = query_parameter(id, index, offset, size);
    else if (index >= layout->count) rc = CUDA_INVALID;
    else {
        *offset = layout->parameters[index].offset;
        *size = layout->parameters[index].size;
    }
    pthread_mutex_unlock(&context_lock);
    return rc;
}

CUresult cuLaunchKernel(CUfunction function, unsigned gx, unsigned gy, unsigned gz,
    unsigned bx, unsigned by, unsigned bz, unsigned shared, CUstream stream,
    void **params, void **extra)
{
    if (params && extra) return CUDA_NOT_SUPPORTED;
#ifndef REMU_CUDA_COMPAT
    if (stream) return CUDA_NOT_SUPPORTED;
#endif
    size_t header = stream ? 44 : 36;
    uintptr_t id = (uintptr_t)function;
    if (!id || id > CUDA_MAX_OBJECTS) return CUDA_INVALID_HANDLE;
    pthread_mutex_lock(&context_lock);
    unsigned char local[512];
    unsigned char *b = NULL;
    size_t size = 0;
    const void *packed = NULL;
    CUresult rc = CUDA_OK;
    struct kernel_layout *layout = &layouts[id - 1];
    if (!context_active()) { rc = CUDA_INVALID_CONTEXT; goto out; }
    if (!layout->module) { rc = CUDA_INVALID_HANDLE; goto out; }
    if (extra) {
        /* Standard CUDA packed parameter buffer. No host pointer travels on wire. */
        const void *buffer = NULL;
        const size_t *length = NULL;
        unsigned i;
        for (i = 0; i < 4 && extra[i]; i += 2) {
            if (extra[i] == (void *)1) buffer = extra[i + 1];
            else if (extra[i] == (void *)2) length = extra[i + 1];
            else { rc = CUDA_INVALID; goto out; }
        }
        if (extra[i] || !length || (*length && !buffer) || *length > CUDA_MAX_BODY - header) {
            rc = CUDA_INVALID; goto out;
        }
        size = *length;
        packed = buffer;
    } else if (params) {
        if (!layout->cached) rc = cache_layout(id, layout);
        if (rc) goto out;
        size = layout->size;
    }
    if (size > CUDA_MAX_BODY - header) { rc = CUDA_INVALID; goto out; }
    b = size + header <= sizeof(local) ? local : malloc(size + header);
    if (!b) { rc = CUDA_OOM; goto out; }
    if (packed && size) memcpy(b + header, packed, size);
    else if (params) {
        memset(b + header, 0, size);
        for (size_t i = 0; i < layout->count; ++i) {
            if (!params[i]) { rc = CUDA_INVALID; goto out; }
            struct parameter p = layout->parameters[i];
            memcpy(b + header + p.offset, params[i], p.size);
        }
    }
    write32(b, id); write32(b + 4, gx); write32(b + 8, gy);
    write32(b + 12, gz); write32(b + 16, bx); write32(b + 20, by); write32(b + 24, bz);
    write32(b + 28, shared); write32(b + 32, size);
    if (stream) write64(b + 36, (uintptr_t)stream);
    rc = exchange(stream ? LAUNCH_STREAM : LAUNCH, b, size + header);
out:
    if (b != local) free(b);
    pthread_mutex_unlock(&context_lock);
    return rc;
}

CUresult cuFuncGetAttribute(int *value, int attribute, CUfunction function)
{
    if (!value) return CUDA_INVALID;
    unsigned char b[8];
    write32(b, (uintptr_t)function); write32(b + 4, attribute);
    CUresult rc = in_context(FUNCTION_GET_ATTRIBUTE, b, sizeof(b));
    if (!rc) *value = read32(b);
    return rc;
}
CUresult cuFuncSetAttribute(CUfunction function, int attribute, int value)
{
    unsigned char b[12];
    write32(b, (uintptr_t)function); write32(b + 4, attribute); write32(b + 8, value);
    return in_context(FUNCTION_SET_ATTRIBUTE, b, sizeof(b));
}
CUresult cuOccupancyMaxActiveBlocksPerMultiprocessorWithFlags(int *blocks, CUfunction function, int block_size, size_t shared, unsigned flags)
{
    if (!blocks) return CUDA_INVALID;
    unsigned char b[20];
    write32(b, (uintptr_t)function); write32(b + 4, block_size); write64(b + 8, shared); write32(b + 16, flags);
    CUresult rc = in_context(FUNCTION_OCCUPANCY, b, sizeof(b));
    if (!rc) *blocks = read32(b);
    return rc;
}

CUresult cuGetErrorName(CUresult error, const char **name)
{
    if (!name) return CUDA_INVALID;
    switch (error) {
    case CUDA_OK: *name = "CUDA_SUCCESS"; break;
    case CUDA_INVALID: *name = "CUDA_ERROR_INVALID_VALUE"; break;
    case CUDA_OOM: *name = "CUDA_ERROR_OUT_OF_MEMORY"; break;
    case CUDA_NOT_INITIALIZED: *name = "CUDA_ERROR_NOT_INITIALIZED"; break;
    case 101: *name = "CUDA_ERROR_INVALID_DEVICE"; break;
    case CUDA_INVALID_CONTEXT: *name = "CUDA_ERROR_INVALID_CONTEXT"; break;
    case CUDA_INVALID_HANDLE: *name = "CUDA_ERROR_INVALID_HANDLE"; break;
    case CUDA_NOT_FOUND: *name = "CUDA_ERROR_NOT_FOUND"; break;
    case CUDA_NOT_SUPPORTED: *name = "CUDA_ERROR_NOT_SUPPORTED"; break;
    case CUDA_UNKNOWN: *name = "CUDA_ERROR_UNKNOWN"; break;
    default: *name = NULL; return CUDA_INVALID;
    }
    return CUDA_OK;
}

CUresult cuGetErrorString(CUresult error, const char **message)
{
    if (!message) return CUDA_INVALID;
    switch (error) {
    case CUDA_OK: *message = "no error"; break;
    case CUDA_INVALID: *message = "invalid argument"; break;
    case CUDA_OOM: *message = "out of memory"; break;
    case CUDA_NOT_INITIALIZED: *message = "driver not initialized"; break;
    case 101: *message = "invalid device"; break;
    case CUDA_INVALID_CONTEXT: *message = "invalid context"; break;
    case CUDA_INVALID_HANDLE: *message = "invalid handle"; break;
    case CUDA_NOT_FOUND: *message = "entry point not found"; break;
    case CUDA_NOT_SUPPORTED: *message = "unsupported operation"; break;
    case CUDA_UNKNOWN: *message = "unknown CUDA proxy error"; break;
    default: *message = NULL; return CUDA_INVALID;
    }
    return CUDA_OK;
}

CUresult cuGetProcAddress(const char *name, void **address, int version, uint64_t flags);
CUresult cuGetProcAddress_v2(const char *name, void **address, int version, uint64_t flags, int *status);
#ifdef REMU_CUDA_COMPAT
void *remu_driver_compat_lookup(const char *name, int version, uint64_t flags);
#endif

/* CUDA runtime and libraries query the driver by ABI version, not by ELF
 * symbol spelling. Advertise only the ABI variants implemented by this proxy. */
struct entry_point {
    const char *name;
    void *address;
    int minimum_version;
    int legacy_stream;
};
#define ENTRY(name, since, legacy) {#name, (void *)(name), since, legacy}
#define VERSIONED(name, symbol, since, legacy) {#name, (void *)(symbol), since, legacy}
static const struct entry_point entry_points[] = {
    ENTRY(cuInit, 2000, 0), ENTRY(cuDriverGetVersion, 2020, 0),
    ENTRY(cuDeviceGet, 2000, 0), ENTRY(cuDeviceGetCount, 2000, 0),
    ENTRY(cuDeviceGetName, 2000, 0), ENTRY(cuDeviceGetAttribute, 2000, 0),
    VERSIONED(cuDeviceTotalMem, cuDeviceTotalMem_v2, 3020, 0),
    ENTRY(cuDevicePrimaryCtxRetain, 7000, 0), ENTRY(cuDevicePrimaryCtxRelease, 7000, 0),
    ENTRY(cuCtxSetCurrent, 4000, 0), ENTRY(cuCtxGetCurrent, 4000, 0),
    ENTRY(cuCtxGetDevice, 2000, 0), ENTRY(cuCtxSynchronize, 2000, 0),
    VERSIONED(cuMemAlloc, cuMemAlloc_v2, 3020, 0), VERSIONED(cuMemFree, cuMemFree_v2, 3020, 0),
    VERSIONED(cuMemcpyHtoD, cuMemcpyHtoD_v2, 3020, 1), VERSIONED(cuMemcpyDtoH, cuMemcpyDtoH_v2, 3020, 1),
    VERSIONED(cuMemcpyDtoD, cuMemcpyDtoD_v2, 3020, 1), VERSIONED(cuMemsetD32, cuMemsetD32_v2, 3020, 1),
    VERSIONED(cuMemGetInfo, cuMemGetInfo_v2, 3020, 0),
    ENTRY(cuModuleLoadData, 2000, 0), ENTRY(cuModuleUnload, 2000, 0),
    ENTRY(cuModuleGetFunction, 2000, 0), ENTRY(cuFuncGetParamInfo, 12040, 0),
    ENTRY(cuFuncGetAttribute, 2000, 0), ENTRY(cuFuncSetAttribute, 9000, 0),
    ENTRY(cuOccupancyMaxActiveBlocksPerMultiprocessorWithFlags, 7000, 0),
    ENTRY(cuLaunchKernel, 4000, 1), ENTRY(cuGetErrorName, 6000, 0), ENTRY(cuGetErrorString, 6000, 0),
};

CUresult cuGetProcAddress_v2(const char *name, void **address, int version, uint64_t flags, int *status)
{
    if (!name || !address || version < 0 || flags > 2) return CUDA_INVALID;
    *address = NULL;
    if (status) *status = 1;
    int driver_version;
    CUresult rc = cuDriverGetVersion(&driver_version);
    if (rc) return rc;
    if (version > driver_version) return CUDA_INVALID;
    if (!strcmp(name, "cuGetProcAddress") && version >= 11030) {
        *address = version >= 12000 ? (void *)cuGetProcAddress_v2 : (void *)cuGetProcAddress;
    } else {
        for (size_t i = 0; i < sizeof(entry_points) / sizeof(entry_points[0]); ++i) {
            const struct entry_point *entry = &entry_points[i];
            if (strcmp(name, entry->name)) continue;
            if (version < entry->minimum_version) {
                if (status) *status = 2;
                return CUDA_OK;
            }
            if (flags != 2 || !entry->legacy_stream) *address = entry->address;
            break;
        }
    }
#ifdef REMU_CUDA_COMPAT
    if (!*address) *address = remu_driver_compat_lookup(name, version, flags);
#endif
    if (*address) {
        if (status) *status = 0;
    } else if (getenv("REMU_CUDA_TRACE_MISSING")) {
        fprintf(stderr, "CUDA proxy entry point unavailable: %s (version %d, flags %llu)\n",
                name, version, (unsigned long long)flags);
    }
    return CUDA_OK;
}

CUresult cuGetProcAddress(const char *name, void **address, int version, uint64_t flags)
{
    CUresult rc = cuGetProcAddress_v2(name, address, version, flags, NULL);
    return rc ? rc : (*address ? CUDA_OK : CUDA_NOT_FOUND);
}

int remu_cuda_compat_rpc(struct remu_compat_call *call, size_t payload_size)
{
    if (!call || payload_size > REMU_COMPAT_PAYLOAD) return CUDA_INVALID;
    pthread_mutex_lock(&context_lock);
    CUresult rc = open_transport();
    if (!rc) rc = exchange(COMPAT_RPC, (unsigned char *)call, REMU_COMPAT_HEADER + payload_size);
    pthread_mutex_unlock(&context_lock);
    return rc;
}

__attribute__((destructor)) static void close_proxy(void)
{
    if (owner != getpid()) return;
    if (staging) munmap(staging, CUDA_STAGING_SIZE);
    if (fd >= 0) close(fd);
    for (unsigned i = 0; i < CUDA_MAX_OBJECTS; ++i) clear_layout(&layouts[i]);
}
