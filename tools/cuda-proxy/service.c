/* User-space GPU service for REMu CUDA sessions. */
#define _GNU_SOURCE
#include "protocol.h"
#include "driver.h"
#ifdef REMU_CUDA_COMPAT
#include "compat_service.h"
#include "compat_protocol.h"
#endif
#include <ctype.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/random.h>
#include <time.h>
#include <unistd.h>

struct object { void *handle; uint32_t module; };
struct allocation { uint64_t id, address, size; size_t mapped; };
struct session {
    void *driver;
    CUcontext context;
    int device;
    unsigned retains;
    struct object modules[CUDA_MAX_OBJECTS], functions[CUDA_MAX_OBJECTS];
    uint32_t next_module, next_function;
    unsigned char *staging;
    struct cuda_mailbox *mailbox;
    int staging_registered;
    unsigned char *image;
    size_t image_size, image_received;
    struct allocation *allocations;
    size_t allocation_count, allocation_capacity;
    uint64_t allocation_generation;
    unsigned char snapshot_token[16];
    int cold_snapshot, journal_failed;
    FILE *journal;
    uint64_t replay_address;
    const unsigned char *replay_chunk;
#ifdef REMU_CUDA_COMPAT
    struct remu_compat_session *compat;
#endif
};

static int reserve_allocation(struct session *s)
{
    if (s->allocation_count < s->allocation_capacity) return 1;
    size_t capacity = s->allocation_capacity ? s->allocation_capacity * 2 : 64;
    if (capacity < s->allocation_capacity || capacity > SIZE_MAX / sizeof(*s->allocations)) return 0;
    struct allocation *allocations = realloc(s->allocations, capacity * sizeof(*allocations));
    if (!allocations) return 0;
    s->allocations = allocations;
    s->allocation_capacity = capacity;
    return 1;
}

static void forget_allocation(struct session *s, uint64_t address)
{
    for (size_t i = 0; i < s->allocation_count; ++i) {
        if (s->allocations[i].address == address) {
            s->allocations[i] = s->allocations[--s->allocation_count];
            ++s->allocation_generation;
            return;
        }
    }
}

static void clear_image(struct session *s)
{
    free(s->image); s->image = NULL;
    s->image_size = s->image_received = 0;
}

static int ptx_text(const unsigned char *text, size_t size)
{
    if (!size || text[size - 1] || memchr(text, 0, size - 1)) return 0;
    for (size_t i = 0; i < size - 1; ++i)
        if (!isprint(text[i]) && !isspace(text[i])) return 0;
    return strstr((const char *)text, ".version") != NULL;
}

/* Each connection owns a process, CUDA context and object table. */
#define CALL(name, sig, ...) ({ \
    CUresult (*fn) sig = dlsym(s->driver, #name); \
    fn ? fn(__VA_ARGS__) : CUDA_NOT_SUPPORTED; \
})

static CUresult dispatch(struct session *s, uint32_t command, unsigned char *b, size_t n)
{
    CUresult rc;
    int value;
    size_t size, other;
    uint32_t id, module;
    void *handle;
    CUdeviceptr ptr;
    if (command == INIT) {
        if (n != 4) return CUDA_INVALID;
        return CALL(cuInit, (unsigned), read32(b));
    }
    if (command == WAIT_SHARED) {
        if (n != 8 || atomic_load_explicit(&s->mailbox->completed, memory_order_acquire) != read64(b))
            return CUDA_INVALID;
        return CUDA_OK;
    }
#ifdef REMU_CUDA_COMPAT
    if (command == COMPAT_RPC)
        return remu_compat_dispatch(&s->compat, b, n, s->context != NULL, s->driver);
#endif
    switch (command) {
    case DRIVER_VERSION:
    case DEVICE_COUNT:
        if (n != 4) return CUDA_INVALID;
        rc = command == DRIVER_VERSION ? CALL(cuDriverGetVersion, (int *), &value)
            : CALL(cuDeviceGetCount, (int *), &value);
        if (!rc) write32(b, value);
        return rc;
    case DEVICE_NAME:
        if (n <= 4 || n > 1028) return CUDA_INVALID;
        value = read32(b);
        memset(b + 4, 0, n - 4);
        return CALL(cuDeviceGetName, (char *, int, CUdevice), (char *)b + 4, (int)n - 4, value);
    case DEVICE_ATTRIBUTE:
        if (n != 8) return CUDA_INVALID;
        rc = CALL(cuDeviceGetAttribute, (int *, int, CUdevice), &value, read32(b + 4), read32(b));
        if (!rc) write32(b, value);
        return rc;
    case DEVICE_TOTAL_MEM:
        if (n != 8) return CUDA_INVALID;
        rc = CALL(cuDeviceTotalMem_v2, (size_t *, CUdevice), &size, read32(b));
        if (!rc) write64(b, size);
        return rc;
    case PRIMARY_RETAIN:
        if (n != 4) return CUDA_INVALID;
        value = read32(b);
        if (s->retains && s->device != value) return CUDA_NOT_SUPPORTED;
        if (s->retains == UINT32_MAX) return CUDA_OOM;
        if (!s->retains) {
            if (getrandom(s->snapshot_token, sizeof(s->snapshot_token), 0) != sizeof(s->snapshot_token))
                return CUDA_UNKNOWN;
            rc = CALL(cuDevicePrimaryCtxRetain, (CUcontext *, CUdevice), &s->context, value);
            if (rc) return rc;
            rc = CALL(cuCtxSetCurrent, (CUcontext), s->context);
            if (rc) {
                CALL(cuDevicePrimaryCtxRelease, (CUdevice), value);
                s->context = NULL;
                return rc;
            }
            s->device = value;
            /* Pageable use is valid on drivers that cannot register shared memfd pages. */
            s->staging_registered = !CALL(cuMemHostRegister_v2,
                (void *, size_t, unsigned), s->staging, CUDA_TRANSFER_SIZE, 0);
            fprintf(stderr, "CUDA staging: %s\n", s->staging_registered ? "registered" : "pageable");
        }
        ++s->retains;
        return CUDA_OK;
    case PRIMARY_RELEASE:
        if (n != 4 || !s->retains || s->device != (int)read32(b)) return CUDA_INVALID;
        if (--s->retains) return CUDA_OK;
        clear_image(s);
#ifdef REMU_CUDA_COMPAT
        remu_compat_reset(&s->compat);
        if (s->cold_snapshot) {
            while (s->allocation_count) {
                struct allocation *entry = &s->allocations[s->allocation_count - 1];
                rc = remu_compat_vmm_free(s->driver, entry->address, entry->mapped);
                if (rc) { s->journal_failed = 1; s->retains = 1; return rc; }
                --s->allocation_count;
            }
        }
#endif
        if (s->staging_registered) {
            rc = CALL(cuMemHostUnregister, (void *), s->staging);
            if (rc) { s->retains = 1; return rc; }
            s->staging_registered = 0;
        }
        rc = CALL(cuCtxSetCurrent, (CUcontext), NULL);
        if (!rc) {
            rc = CALL(cuDevicePrimaryCtxRelease_v2, (CUdevice), s->device);
            if (rc == CUDA_NOT_SUPPORTED) rc = CALL(cuDevicePrimaryCtxRelease, (CUdevice), s->device);
        }
        if (rc) {
            CALL(cuCtxSetCurrent, (CUcontext), s->context);
            s->retains = 1;
            return rc;
        }
        s->context = NULL;
        free(s->allocations);
        s->allocations = NULL;
        s->allocation_count = s->allocation_capacity = 0;
        s->allocation_generation = 0;
        memset(s->modules, 0, sizeof(s->modules));
        memset(s->functions, 0, sizeof(s->functions));
        return CUDA_OK;
    }
    if (!s->context) return CUDA_INVALID_CONTEXT;
    switch (command) {
    case SYNC:
        if (n) return CUDA_INVALID;
        return CALL(cuCtxSynchronize, (void));
    case ALLOC:
        if (n != 8) return CUDA_INVALID;
        if (!reserve_allocation(s)) return CUDA_OOM;
        size = read64(b);
        other = 0;
#ifdef REMU_CUDA_COMPAT
        if (s->cold_snapshot)
            rc = remu_compat_vmm_allocate(s->driver, s->device, s->replay_address, size, &ptr, &other);
        else
#endif
            rc = CALL(cuMemAlloc_v2, (CUdeviceptr *, size_t), &ptr, size);
        if (!rc) {
            s->allocations[s->allocation_count++] = (struct allocation){++s->allocation_generation, ptr, size, other};
            write64(b, ptr);
        }
        return rc;
    case FREE:
        if (n != 8) return CUDA_INVALID;
        ptr = read64(b);
#ifdef REMU_CUDA_COMPAT
        if (s->cold_snapshot) {
            size_t index = 0;
            while (index < s->allocation_count && s->allocations[index].address != ptr) ++index;
            if (index == s->allocation_count) return CUDA_INVALID;
            rc = remu_compat_vmm_free(s->driver, ptr, s->allocations[index].mapped);
        } else
#endif
            rc = CALL(cuMemFree_v2, (CUdeviceptr), ptr);
        if (!rc) forget_allocation(s, ptr);
        return rc;
    case SNAPSHOT_INFO:
        if (n != CUDA_SNAPSHOT_INFO_SIZE) return CUDA_INVALID;
#ifdef REMU_CUDA_COMPAT
        if (!remu_compat_snapshot_supported(s->compat)) return CUDA_NOT_SUPPORTED;
#endif
        memcpy(b, s->snapshot_token, sizeof(s->snapshot_token));
        write64(b + 16, s->allocation_count);
        write64(b + 24, s->allocation_generation);
        return CUDA_OK;
    case SNAPSHOT_ALLOCATIONS: {
        if (n < 8 || (n - 8) % CUDA_SNAPSHOT_ENTRY_SIZE) return CUDA_INVALID;
        uint64_t start = read64(b);
        size_t count = (n - 8) / CUDA_SNAPSHOT_ENTRY_SIZE;
        if (start > s->allocation_count || count > s->allocation_count - start || count > CUDA_SNAPSHOT_BATCH)
            return CUDA_INVALID;
        for (size_t i = 0; i < count; ++i) {
            const struct allocation *entry = &s->allocations[start + i];
            unsigned char *out = b + 8 + i * CUDA_SNAPSHOT_ENTRY_SIZE;
            write64(out, entry->id);
            write64(out + 8, entry->address);
            write64(out + 16, entry->size);
        }
        return CUDA_OK;
    }
    case H2D:
    case D2H:
        if (n != 16 || read64(b + 8) > CUDA_TRANSFER_SIZE) return CUDA_INVALID;
        ptr = read64(b);
        size = read64(b + 8);
        if (command == H2D)
            return CALL(cuMemcpyHtoD_v2, (CUdeviceptr, const void *, size_t), ptr, s->staging, size);
        return CALL(cuMemcpyDtoH_v2, (void *, CUdeviceptr, size_t), s->staging, ptr, size);
    case D2D:
        if (n != 24) return CUDA_INVALID;
        return CALL(cuMemcpyDtoD_v2, (CUdeviceptr, CUdeviceptr, size_t), read64(b), read64(b + 8), read64(b + 16));
    case MEMSET32:
        if (n != 20) return CUDA_INVALID;
        return CALL(cuMemsetD32_v2, (CUdeviceptr, unsigned, size_t), read64(b), read32(b + 8), read64(b + 12));
    case MEM_INFO:
        if (n != 16) return CUDA_INVALID;
        rc = CALL(cuMemGetInfo_v2, (size_t *, size_t *), &size, &other);
        if (!rc) { write64(b, size); write64(b + 8, other); }
        return rc;
    case MODULE_LOAD:
        if (n <= 4 || !ptx_text(b + 4, n - 4)) return CUDA_INVALID;
        if (s->next_module == CUDA_MAX_OBJECTS) return CUDA_OOM;
        rc = CALL(cuModuleLoadData, (CUmodule *, const void *), &handle, b + 4);
        if (!rc) {
            id = ++s->next_module;
            s->modules[id - 1].handle = handle;
            write32(b, id);
        }
        return rc;
    case IMAGE_BEGIN:
        if (n != 8 || s->image || read64(b) < 16 || read64(b) > (512u << 20)) return CUDA_INVALID;
        if (s->next_module == CUDA_MAX_OBJECTS) return CUDA_OOM;
        s->image_size = read64(b);
        s->image = malloc(s->image_size);
        if (!s->image) { clear_image(s); return CUDA_OOM; }
        return CUDA_OK;
    case IMAGE_CHUNK:
        if (n != 16 || !s->image || read64(b) != s->image_received ||
            read64(b + 8) > CUDA_TRANSFER_SIZE || read64(b + 8) > s->image_size - s->image_received)
            return CUDA_INVALID;
        size = read64(b + 8);
        memcpy(s->image + s->image_received, s->replay_chunk ? s->replay_chunk : s->staging, size);
        s->image_received += size;
        return CUDA_OK;
    case IMAGE_LOAD:
        if (n != 4 || !s->image || s->image_received != s->image_size) return CUDA_INVALID;
        if (s->next_module == CUDA_MAX_OBJECTS) { clear_image(s); return CUDA_OOM; }
        /* CUDA fatbin header: validate its declared span before passing it to the driver. */
        size = (size_t)s->image[6] | (size_t)s->image[7] << 8;
        if (read32(s->image) != 0xba55ed50 || size < 16 || size > s->image_size ||
            read64(s->image + 8) != s->image_size - size) { clear_image(s); return CUDA_INVALID; }
        rc = CALL(cuModuleLoadData, (CUmodule *, const void *), &handle, s->image);
        clear_image(s);
        if (!rc) {
            id = ++s->next_module;
            s->modules[id - 1].handle = handle;
            write32(b, id);
        }
        return rc;
    case IMAGE_ABORT:
        if (n) return CUDA_INVALID;
        clear_image(s);
        return CUDA_OK;
    case MODULE_UNLOAD:
        if (n != 4) return CUDA_INVALID;
        id = read32(b);
        if (!id || id > s->next_module || !s->modules[id - 1].handle) return CUDA_INVALID_HANDLE;
        rc = CALL(cuModuleUnload, (CUmodule), s->modules[id - 1].handle);
        if (!rc) {
            s->modules[id - 1].handle = NULL;
            for (unsigned i = 0; i < s->next_function; ++i)
                if (s->functions[i].module == id) s->functions[i].handle = NULL;
        }
        return rc;
    case FUNCTION_GET:
        if (n <= 4 || b[n - 1] || memchr(b + 4, 0, n - 5)) return CUDA_INVALID;
        module = read32(b);
        if (!module || module > s->next_module || !s->modules[module - 1].handle) return CUDA_INVALID_HANDLE;
        if (s->next_function == CUDA_MAX_OBJECTS) return CUDA_OOM;
        rc = CALL(cuModuleGetFunction, (CUfunction *, CUmodule, const char *), &handle, s->modules[module - 1].handle, (char *)b + 4);
        if (!rc) {
            id = ++s->next_function;
            s->functions[id - 1] = (struct object){handle, module};
            write32(b, id);
        }
        return rc;
    case PARAM_INFO:
    case FUNCTION_GET_ATTRIBUTE:
    case FUNCTION_SET_ATTRIBUTE:
    case FUNCTION_OCCUPANCY:
    case LAUNCH:
    case LAUNCH_STREAM:
        if (n < 4) return CUDA_INVALID;
        id = read32(b);
        if (!id || id > s->next_function || !s->functions[id - 1].handle) return CUDA_INVALID_HANDLE;
        handle = s->functions[id - 1].handle;
        if (command == PARAM_INFO) {
            if (n != 16) return CUDA_INVALID;
            rc = CALL(cuFuncGetParamInfo, (CUfunction, size_t, size_t *, size_t *), handle, read32(b + 4), &size, &other);
            if (!rc) { write64(b, size); write64(b + 8, other); }
            return rc;
        }
        if (command == FUNCTION_GET_ATTRIBUTE) {
            if (n != 8) return CUDA_INVALID;
            rc = CALL(cuFuncGetAttribute, (int *, int, CUfunction), &value, read32(b + 4), handle);
            if (!rc) write32(b, value);
            return rc;
        }
        if (command == FUNCTION_SET_ATTRIBUTE) {
            if (n != 12) return CUDA_INVALID;
            return CALL(cuFuncSetAttribute, (CUfunction, int, int), handle, read32(b + 4), read32(b + 8));
        }
        if (command == FUNCTION_OCCUPANCY) {
            if (n != 20) return CUDA_INVALID;
            rc = CALL(cuOccupancyMaxActiveBlocksPerMultiprocessorWithFlags,
                (int *, CUfunction, int, size_t, unsigned), &value, handle, read32(b + 4), read64(b + 8), read32(b + 16));
            if (!rc) write32(b, value);
            return rc;
        }
        size_t header = command == LAUNCH_STREAM ? 44 : 36;
        if (n < header || read32(b + 32) != n - header) return CUDA_INVALID;
        CUstream stream = NULL;
        if (command == LAUNCH_STREAM) {
#ifdef REMU_CUDA_COMPAT
            if (!remu_compat_stream(s->compat, read64(b + 36), &stream)) return CUDA_INVALID_HANDLE;
#else
            return CUDA_NOT_SUPPORTED;
#endif
        }
        size = n - header;
        /* CUDA_LAUNCH_PARAM_BUFFER_POINTER/SIZE/END, available on older CUDA. */
        void *extra[] = {(void *)1, b + header, (void *)2, &size, NULL};
        return CALL(cuLaunchKernel, (CUfunction, unsigned, unsigned, unsigned, unsigned, unsigned, unsigned, unsigned, CUstream, void **, void **),
            handle, read32(b + 4), read32(b + 8), read32(b + 12), read32(b + 16), read32(b + 20), read32(b + 24), read32(b + 28), stream, NULL, extra);
    default:
        return CUDA_NOT_SUPPORTED;
    }
}

static int read_full(int fd, void *buffer, size_t n)
{
    unsigned char *p = buffer;
    while (n) {
        ssize_t got = read(fd, p, n);
        if (got < 0 && errno == EINTR) continue;
        if (got <= 0) return -1;
        p += got;
        n -= got;
    }
    return 0;
}
static int write_full(int fd, const void *buffer, size_t n)
{
    const unsigned char *p = buffer;
    while (n) {
        ssize_t sent = write(fd, p, n);
        if (sent < 0 && errno == EINTR) continue;
        if (sent <= 0) return -1;
        p += sent;
        n -= sent;
    }
    return 0;
}

/* Store only calls needed to recreate proxy objects. Submitted computations
 * finish before capture; their device-memory results are stored separately. */
static int journal_command(uint32_t command, const unsigned char *body, size_t size)
{
    (void)body; (void)size;
    switch (command) {
    case INIT: case PRIMARY_RETAIN: case PRIMARY_RELEASE: case ALLOC: case FREE:
    case MODULE_LOAD: case MODULE_UNLOAD: case FUNCTION_GET: case FUNCTION_SET_ATTRIBUTE:
    case IMAGE_BEGIN: case IMAGE_CHUNK: case IMAGE_LOAD: case IMAGE_ABORT:
        return 1;
#ifdef REMU_CUDA_COMPAT
    case COMPAT_RPC:
        if (size < REMU_COMPAT_HEADER) return 0;
        switch (read32(body)) {
        case RT_STREAM_CREATE: case RT_STREAM_DESTROY:
        case RT_EVENT_CREATE: case RT_EVENT_DESTROY: case RT_EVENT_RECORD:
        case BLAS_CREATE: case BLAS_DESTROY: case BLAS_SET_STREAM: case BLAS_SET_WORKSPACE:
        case BLAS_SET_MATH: case BLAS_SET_POINTER: case BLAS_SET_SM_COUNT:
        case DRV_PRIMARY_FLAGS:
            return 1;
        default: return 0;
        }
#endif
    default: return 0;
    }
}

static int journal_append(struct session *s, uint32_t command, const unsigned char *body, size_t size,
                          uint64_t extra, const unsigned char *chunk)
{
    unsigned char header[16];
    write32(header, command); write32(header + 4, size); write64(header + 8, extra);
    return fwrite(header, 1, sizeof(header), s->journal) != sizeof(header) ||
        (size && fwrite(body, 1, size, s->journal) != size) ||
        (command == IMAGE_CHUNK && extra && fwrite(chunk, 1, extra, s->journal) != extra);
}

static CUresult dispatch_recorded(struct session *s, uint32_t command, unsigned char *body, size_t size)
{
    if (!s->cold_snapshot || s->journal_failed || !journal_command(command, body, size))
        return dispatch(s, command, body, size);
    unsigned char *request = malloc(size ? size : 1);
    if (!request) { s->journal_failed = 1; return dispatch(s, command, body, size); }
    if (size) memcpy(request, body, size);
    CUresult rc = dispatch(s, command, body, size);
    if (!rc && (command != COMPAT_RPC || !read32(body + 4))) {
        uint64_t extra = command == ALLOC ? read64(body) : command == IMAGE_CHUNK ? read64(request + 8) : 0;
        if (journal_append(s, command, request, size, extra, s->staging)) s->journal_failed = 1;
    } else if (command == IMAGE_LOAD) {
        /* A rejected load may consume the pending image. Refuse a potentially
         * divergent journal rather than publishing an unrecoverable snapshot. */
        s->journal_failed = 1;
    }
    free(request);
    return rc;
}

#define COLD_FILE_MAGIC "RMUCUDA1"
#define COLD_CHUNK (32u << 20)

static int snapshot_save_worker(struct session *s, int fd)
{
    if (!s->cold_snapshot || s->journal_failed || !s->journal || s->image) return CUDA_NOT_SUPPORTED;
#ifdef REMU_CUDA_COMPAT
    if (!remu_compat_snapshot_supported(s->compat)) return CUDA_NOT_SUPPORTED;
#endif
    if (s->context) {
        CUresult rc = CALL(cuCtxSynchronize, (void));
        if (rc) return rc;
    }
    if (fflush(s->journal)) return CUDA_UNKNOWN;
    off_t journal_size = ftello(s->journal);
    if (journal_size < 0 || fseeko(s->journal, 0, SEEK_SET)) return CUDA_UNKNOWN;
    unsigned char *buffer = malloc(COLD_CHUNK);
    if (!buffer) { fseeko(s->journal, 0, SEEK_END); return CUDA_OOM; }
    unsigned char header[48] = {0};
    memcpy(header, COLD_FILE_MAGIC, 8); write64(header + 8, journal_size);
    write64(header + 16, s->allocation_count); write64(header + 24, s->allocation_generation);
    memcpy(header + 32, s->snapshot_token, 16);
    int failed = write_full(fd, header, sizeof(header));
    uint64_t remaining = journal_size;
    while (!failed && remaining) {
        size_t chunk = remaining < COLD_CHUNK ? remaining : COLD_CHUNK;
        failed = fread(buffer, 1, chunk, s->journal) != chunk || write_full(fd, buffer, chunk);
        remaining -= chunk;
    }
    if (fseeko(s->journal, 0, SEEK_END)) { s->journal_failed = 1; failed = 1; }
    for (size_t i = 0; !failed && i < s->allocation_count; ++i) {
        const struct allocation *entry = &s->allocations[i];
        unsigned char record[24];
        write64(record, entry->id); write64(record + 8, entry->address); write64(record + 16, entry->size);
        failed = write_full(fd, record, sizeof(record));
        for (uint64_t offset = 0; !failed && offset < entry->size;) {
            size_t chunk = entry->size - offset < COLD_CHUNK ? entry->size - offset : COLD_CHUNK;
            failed = CALL(cuMemcpyDtoH_v2, (void *, CUdeviceptr, size_t), buffer, entry->address + offset, chunk) ||
                write_full(fd, buffer, chunk);
            offset += chunk;
        }
    }
    free(buffer);
    return failed ? CUDA_UNKNOWN : CUDA_OK;
}

static int snapshot_restore_worker(struct session *s, int fd)
{
    if (!s->cold_snapshot || !s->journal || s->context || s->allocation_count || ftello(s->journal)) return CUDA_INVALID;
    unsigned char header[48], record[24];
    if (read_full(fd, header, sizeof(header)) || memcmp(header, COLD_FILE_MAGIC, 8)) return CUDA_INVALID;
    uint64_t remaining = read64(header + 8), count = read64(header + 16);
    unsigned char *buffer = malloc(COLD_CHUNK), *body = malloc(CUDA_MAX_BODY);
    if (!buffer || !body) { free(buffer); free(body); return CUDA_OOM; }
    int rc = CUDA_OK;
    while (!rc && remaining) {
        if (remaining < 16 || read_full(fd, record, 16)) { rc = CUDA_INVALID; break; }
        uint32_t command = read32(record), size = read32(record + 4);
        uint64_t extra = read64(record + 8), bytes = command == IMAGE_CHUNK ? extra : 0;
        if (size > CUDA_MAX_BODY || bytes > COLD_CHUNK || remaining < 16 + (uint64_t)size + bytes ||
            read_full(fd, body, size) || !journal_command(command, body, size) ||
            (command == IMAGE_CHUNK && (size != 16 || read64(body + 8) != bytes)) ||
            (bytes && read_full(fd, buffer, bytes))) { rc = CUDA_INVALID; break; }
        if (journal_append(s, command, body, size, extra, buffer)) { rc = CUDA_UNKNOWN; break; }
        s->replay_address = command == ALLOC ? extra : 0;
        s->replay_chunk = bytes ? buffer : NULL;
        rc = dispatch(s, command, body, size);
        s->replay_address = 0; s->replay_chunk = NULL;
        if (!rc && command == COMPAT_RPC) rc = read32(body + 4);
        if (rc) fprintf(stderr, "CUDA snapshot replay command %u failed: %d\n", command, rc);
        remaining -= 16 + (uint64_t)size + bytes;
    }
    if (!rc && (count != s->allocation_count || read64(header + 24) != s->allocation_generation || s->image)) rc = CUDA_INVALID;
    for (size_t i = 0; !rc && i < s->allocation_count; ++i) {
        const struct allocation *entry = &s->allocations[i];
        if (read_full(fd, record, sizeof(record)) || read64(record) != entry->id ||
            read64(record + 8) != entry->address || read64(record + 16) != entry->size) { rc = CUDA_INVALID; break; }
        for (uint64_t offset = 0; !rc && offset < entry->size;) {
            size_t chunk = entry->size - offset < COLD_CHUNK ? entry->size - offset : COLD_CHUNK;
            if (read_full(fd, buffer, chunk)) rc = CUDA_INVALID;
            else rc = CALL(cuMemcpyHtoD_v2, (CUdeviceptr, const void *, size_t), entry->address + offset, buffer, chunk);
            offset += chunk;
        }
    }
    if (!rc && s->context) rc = CALL(cuCtxSynchronize, (void));
    if (!rc && read(fd, record, 1) != 0) rc = CUDA_INVALID;
    if (!rc) memcpy(s->snapshot_token, header + 32, 16);
    free(buffer); free(body);
    return rc;
}
static int receive_staging(int socket_fd)
{
    unsigned char byte;
    struct iovec iov = {&byte, 1};
    union {
        struct cmsghdr alignment;
        unsigned char bytes[CMSG_SPACE(sizeof(int))];
    } control;
    struct msghdr msg = {0};
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.bytes;
    msg.msg_controllen = sizeof(control.bytes);
    ssize_t got = recvmsg(socket_fd, &msg, MSG_CMSG_CLOEXEC);
    struct cmsghdr *header = CMSG_FIRSTHDR(&msg);
    if (got != 1 || (msg.msg_flags & MSG_CTRUNC) || !header ||
        header->cmsg_level != SOL_SOCKET || header->cmsg_type != SCM_RIGHTS ||
        header->cmsg_len != CMSG_LEN(sizeof(int))) return -1;
    int fd;
    memcpy(&fd, CMSG_DATA(header), sizeof(fd));
    return fd;
}

/* The VMM sends offsets of pinned ordinary guest RAM pages. Map contiguous
 * runs rather than mapping every page separately. */
static unsigned char *map_staging(int socket_fd, int fd)
{
    struct stat st;
    if (fstat(fd, &st) || !S_ISREG(st.st_mode) || st.st_size < CUDA_STAGING_SIZE)
        return MAP_FAILED;
    unsigned char *offsets = malloc(CUDA_STAGING_PAGES * 8);
    if (!offsets) return MAP_FAILED;
    unsigned char *base = MAP_FAILED;
    if (read_full(socket_fd, offsets, CUDA_STAGING_PAGES * 8)) goto out;
    for (size_t i = 0; i < CUDA_STAGING_PAGES; ++i) {
        uint64_t offset = read64(offsets + i * 8);
        if (offset % CUDA_PAGE_SIZE || offset > (uint64_t)st.st_size - CUDA_PAGE_SIZE) goto out;
    }
    base = mmap(NULL, CUDA_STAGING_SIZE, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (base == MAP_FAILED) goto out;
    for (size_t i = 0; i < CUDA_STAGING_PAGES;) {
        uint64_t offset = read64(offsets + i * 8);
        size_t end = i + 1;
        while (end < CUDA_STAGING_PAGES && read64(offsets + end * 8) == offset + (end - i) * CUDA_PAGE_SIZE)
            ++end;
        void *mapped = mmap(base + i * CUDA_PAGE_SIZE, (end - i) * CUDA_PAGE_SIZE,
            PROT_READ | PROT_WRITE, MAP_SHARED | MAP_FIXED, fd, (off_t)offset);
        if (mapped == MAP_FAILED) {
            munmap(base, CUDA_STAGING_SIZE);
            base = MAP_FAILED;
            break;
        }
        i = end;
    }
out:
    free(offsets);
    return base;
}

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

static int fast_command(uint32_t command)
{
    return command == LAUNCH || command == SYNC;
}

/* Stay responsive to consecutive launch/synchronize calls without another
 * VirtIO exit. Stop polling after a short idle window or on a socket request.
 * The READY -> IDLE CAS cannot discard a concurrently submitted request. */
static void serve_hot(struct session *s, int socket_fd, unsigned char *packet)
{
    struct cuda_mailbox *mailbox = s->mailbox;
    uint64_t deadline = monotonic_ns() + 500000;
    unsigned spins = 0;
    for (;;) {
        uint32_t state = atomic_load_explicit(&mailbox->state, memory_order_acquire);
        if (state == MAILBOX_REQUEST) {
            uint64_t sequence = atomic_load_explicit(&mailbox->sequence, memory_order_relaxed);
            size_t size = read32(mailbox->packet + 4);
            uint32_t command = read32(mailbox->packet);
            if (size > sizeof(mailbox->packet) - CUDA_HEADER_SIZE ||
                read32(mailbox->packet + 12) != CUDA_WIRE_VERSION || !fast_command(command)) {
                write32(mailbox->packet + 8, CUDA_INVALID);
            } else {
                size_t total = CUDA_HEADER_SIZE + size;
                memcpy(packet, mailbox->packet, total);
                CUresult rc = dispatch(s, command, packet + CUDA_HEADER_SIZE, size);
                if (rc) memset(packet + CUDA_HEADER_SIZE, 0, size);
                write32(packet + 8, rc);
                memcpy(mailbox->packet, packet, total);
            }
            atomic_store_explicit(&mailbox->state, MAILBOX_READY, memory_order_release);
            atomic_store_explicit(&mailbox->completed, sequence, memory_order_release);
            deadline = monotonic_ns() + 500000;
        } else if (state != MAILBOX_READY) {
            return;
        } else if (++spins % 64 == 0) {
            struct pollfd pollfd = {.fd = socket_fd, .events = POLLIN};
            if (monotonic_ns() >= deadline || poll(&pollfd, 1, 0) != 0) {
                uint32_t ready = MAILBOX_READY;
                if (atomic_compare_exchange_strong_explicit(&mailbox->state, &ready, MAILBOX_IDLE,
                                                           memory_order_acq_rel, memory_order_relaxed))
                    return;
            }
        }
        cpu_relax();
    }
}

static int serve(int socket_fd)
{
    struct session *s = calloc(1, sizeof(*s));
    unsigned char *packet = malloc(CUDA_MAX_MESSAGE);
    const char *driver = getenv("REMU_CUDA_DRIVER");
    if (!s || !packet) return 1;
    int staging_fd = receive_staging(socket_fd);
    if (staging_fd < 0) { fputs("CUDA worker requires a local staging memfd\n", stderr); return 1; }
    s->staging = map_staging(socket_fd, staging_fd);
    close(staging_fd);
    if (s->staging == MAP_FAILED) { perror("map CUDA staging memory"); return 1; }
    s->mailbox = (void *)(s->staging + CUDA_TRANSFER_SIZE);
    s->driver = dlopen(driver ? driver : "libcuda.so.1", RTLD_NOW | RTLD_LOCAL);
    if (!s->driver) { fprintf(stderr, "%s\n", dlerror()); return 1; }
#ifdef REMU_CUDA_COMPAT
    const char *cold = getenv("REMU_CUDA_COLD_SNAPSHOT");
    s->cold_snapshot = cold && !strcmp(cold, "1");
    if (s->cold_snapshot && !(s->journal = tmpfile())) return 1;
#endif
    const unsigned char ready = 0;
    if (write_full(socket_fd, &ready, 1)) return 1;
    while (!read_full(socket_fd, packet, CUDA_HEADER_SIZE)) {
        size_t size = read32(packet + 4);
        if (read32(packet + 12) != CUDA_WIRE_VERSION || size > CUDA_MAX_BODY) break;
        if (read_full(socket_fd, packet + CUDA_HEADER_SIZE, size)) break;
        uint32_t command = read32(packet);
        CUresult rc;
        if (command == CUDA_HOST_SAVE || command == CUDA_HOST_RESTORE) {
            if (size) break;
            int snapshot_fd = receive_staging(socket_fd);
            if (snapshot_fd < 0) break;
            rc = command == CUDA_HOST_SAVE ? snapshot_save_worker(s, snapshot_fd) : snapshot_restore_worker(s, snapshot_fd);
            close(snapshot_fd);
        } else rc = dispatch_recorded(s, command, packet + CUDA_HEADER_SIZE, size);
        if (rc) memset(packet + CUDA_HEADER_SIZE, 0, size);
        write32(packet + 8, rc);
        int hot = fast_command(command) && !rc;
        if (hot) atomic_store_explicit(&s->mailbox->state, MAILBOX_READY, memory_order_release);
        if (write_full(socket_fd, packet, CUDA_HEADER_SIZE + size)) break;
        if (hot) serve_hot(s, socket_fd, packet);
    }
    /* Process exit destroys all remaining CUDA objects, including after transport loss. */
    return 0;
}

static void json_string(const char *text)
{
    putchar('"');
    for (const unsigned char *p = (const unsigned char *)text; *p; ++p) {
        if (*p == '"' || *p == '\\') putchar('\\');
        if (*p < 32) printf("\\u%04x", *p);
        else putchar(*p);
    }
    putchar('"');
}

static int probe(void)
{
    struct session session = {0}, *s = &session;
    const char *driver = getenv("REMU_CUDA_DRIVER");
    s->driver = dlopen(driver ? driver : "libcuda.so.1", RTLD_NOW | RTLD_LOCAL);
    if (!s->driver) { fprintf(stderr, "%s\n", dlerror()); return 1; }
    int version, count;
    CUresult rc = CALL(cuInit, (unsigned), 0);
    if (!rc) rc = CALL(cuDriverGetVersion, (int *), &version);
    if (!rc) rc = CALL(cuDeviceGetCount, (int *), &count);
    if (rc || count < 1) {
        fprintf(stderr, "CUDA device discovery failed (%d)\n", rc);
        return 1;
    }
    printf("{\"driver_version\":%d,\"devices\":[", version);
    for (int ordinal = 0; ordinal < count; ++ordinal) {
        CUdevice device;
        char name[256] = {0};
        size_t memory;
        int major, minor, integrated;
        rc = CALL(cuDeviceGet, (CUdevice *, int), &device, ordinal);
        if (!rc) rc = CALL(cuDeviceGetName, (char *, int, CUdevice), name, sizeof(name), device);
        if (!rc) rc = CALL(cuDeviceTotalMem_v2, (size_t *, CUdevice), &memory, device);
        if (!rc) rc = CALL(cuDeviceGetAttribute, (int *, int, CUdevice), &major, 75, device);
        if (!rc) rc = CALL(cuDeviceGetAttribute, (int *, int, CUdevice), &minor, 76, device);
        if (!rc) rc = CALL(cuDeviceGetAttribute, (int *, int, CUdevice), &integrated, 18, device);
        if (rc) { fprintf(stderr, "CUDA device %d discovery failed (%d)\n", ordinal, rc); return 1; }
        name[sizeof(name) - 1] = 0;
        if (ordinal) putchar(',');
        printf("{\"name\":");
        json_string(name);
        printf(",\"total_memory_bytes\":%zu,\"compute_capability\":\"%d.%d\",\"integrated\":%s}",
                memory, major, minor, integrated ? "true" : "false");
    }
    puts("]}");
    return 0;
}

int main(int argc, char **argv)
{
    signal(SIGPIPE, SIG_IGN);
    if (argc == 2 && !strcmp(argv[1], "--probe")) return probe();
    if (argc != 2 || strcmp(argv[1], "--worker")) {
        fputs("CUDA worker is launched by remud\n", stderr);
        return 2;
    }
    pid_t parent = getppid();
    if (prctl(PR_SET_PDEATHSIG, SIGKILL) || getppid() != parent) return 1;
    return serve(STDIN_FILENO);
}
