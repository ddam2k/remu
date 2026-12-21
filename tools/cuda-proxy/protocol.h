/* Versioned little-endian CUDA proxy protocol. */
#ifndef REMU_CUDA_PROTOCOL_H
#define REMU_CUDA_PROTOCOL_H
#include <stdint.h>
#include <stddef.h>
#include <stdatomic.h>
#include <sys/ioctl.h>

#define CUDA_WIRE_VERSION 4u
#define CUDA_HEADER_SIZE 16u
#define CUDA_MAX_MESSAGE (256u * 1024u)
#define CUDA_MAX_BODY (CUDA_MAX_MESSAGE - CUDA_HEADER_SIZE)
#define CUDA_TRANSFER_SIZE (32u * 1024u * 1024u)
#define CUDA_CONTROL_SIZE (64u * 1024u)
#define CUDA_STAGING_SIZE (CUDA_TRANSFER_SIZE + CUDA_CONTROL_SIZE)
#define CUDA_PAGE_SIZE 4096u
#define CUDA_STAGING_PAGES (CUDA_STAGING_SIZE / CUDA_PAGE_SIZE)
#define CUDA_MAX_OBJECTS 4096u
#define CUDA_PACKET_IOCTL _IOWR('R', 0x40, struct cuda_header)
#define CUDA_STAGING_IOCTL _IOW('R', 0x41, struct cuda_staging_user)
struct cuda_header { uint32_t command, size, result, version; };
struct cuda_staging_user { uint64_t address, size; };
_Static_assert(sizeof(struct cuda_header) == CUDA_HEADER_SIZE, "CUDA wire header size");

enum cuda_command {
    INIT = 1, DRIVER_VERSION, DEVICE_COUNT, DEVICE_NAME, DEVICE_ATTRIBUTE,
    DEVICE_TOTAL_MEM, PRIMARY_RETAIN, PRIMARY_RELEASE, SYNC, ALLOC, FREE,
    H2D, D2H, D2D, MEMSET32, MEM_INFO, MODULE_LOAD, MODULE_UNLOAD,
    FUNCTION_GET, PARAM_INFO, LAUNCH, STAGING_SETUP, WAIT_SHARED, COMPAT_RPC = 100,
    IMAGE_BEGIN, IMAGE_CHUNK, IMAGE_LOAD, IMAGE_ABORT,
    FUNCTION_GET_ATTRIBUTE, FUNCTION_SET_ATTRIBUTE, FUNCTION_OCCUPANCY, LAUNCH_STREAM,
    SNAPSHOT_INFO, SNAPSHOT_ALLOCATIONS
};

/* Snapshot inventory is independent of the CUDA SDK and uses only legacy
 * device-pointer copies. A session token changes with every primary context. */
#define CUDA_SNAPSHOT_INFO_SIZE 32u
#define CUDA_SNAPSHOT_ENTRY_SIZE 24u
#define CUDA_SNAPSHOT_BATCH 256u
/* Only the local VMM may send these commands with an attached snapshot FD. */
#define CUDA_HOST_SAVE 0x10000u
#define CUDA_HOST_RESTORE 0x10001u
enum cuda_result {
    CUDA_OK = 0, CUDA_INVALID = 1, CUDA_OOM = 2, CUDA_NOT_INITIALIZED = 3,
    CUDA_INVALID_CONTEXT = 201, CUDA_INVALID_HANDLE = 400,
    CUDA_NOT_FOUND = 500, CUDA_NOT_SUPPORTED = 801, CUDA_UNKNOWN = 999
};

/* Only the local worker and one serialized guest caller access this mailbox. */
enum cuda_mailbox_state { MAILBOX_IDLE, MAILBOX_READY, MAILBOX_REQUEST };
struct cuda_mailbox {
    _Atomic uint32_t state;
    uint32_t reserved;
    _Atomic uint64_t sequence;
    _Atomic uint64_t completed;
    unsigned char packet[CUDA_CONTROL_SIZE - 24];
};
_Static_assert(sizeof(struct cuda_mailbox) == CUDA_CONTROL_SIZE, "CUDA mailbox size");
_Static_assert(ATOMIC_INT_LOCK_FREE == 2 && ATOMIC_LLONG_LOCK_FREE == 2, "CUDA mailbox requires lock-free atomics");

static inline uint32_t read32(const unsigned char *p)
{
    return (uint32_t)p[0] | (uint32_t)p[1] << 8 | (uint32_t)p[2] << 16 | (uint32_t)p[3] << 24;
}
static inline uint64_t read64(const unsigned char *p)
{
    return read32(p) | (uint64_t)read32(p + 4) << 32;
}
static inline void write32(unsigned char *p, uint32_t v)
{
    for (unsigned i = 0; i < 4; ++i) p[i] = v >> (8 * i);
}
static inline void write64(unsigned char *p, uint64_t v)
{
    write32(p, (uint32_t)v);
    write32(p + 4, (uint32_t)(v >> 32));
}
#endif
