/* Enumeration probe for the experimental REMu DXG transport. */
#include <fcntl.h>
#include <inttypes.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/ioctl.h>
#include <unistd.h>

struct adapter {
    uint32_t handle, luid_lo, luid_hi, sources, present_move_regions_preferred;
};

struct enumerate {
    uint64_t filter;
    uint32_t count, reserved;
    uint64_t adapters;
};

struct query {
    uint32_t adapter, type;
    uint64_t data;
    uint32_t size;
};

int main(void)
{
    int fd = open("/dev/dxg", O_RDONLY | O_CLOEXEC);
    if (fd < 0) {
        perror("open /dev/dxg");
        return 1;
    }
    struct enumerate count = {.filter = 3};
    if (ioctl(fd, _IOWR(0x47, 0x3e, struct enumerate), &count) < 0 ||
        count.count == 0 || count.count > 64) {
        perror("enumerate GPU count");
        close(fd);
        return 1;
    }
    struct adapter adapters[64] = {0};
    struct enumerate request = {
        .filter = 3,
        .count = count.count,
        .adapters = (uintptr_t)adapters,
    };
    if (ioctl(fd, _IOWR(0x47, 0x3e, struct enumerate), &request) < 0) {
        perror("enumerate GPUs");
        close(fd);
        return 1;
    }
    for (unsigned i = 0; i < request.count; i++) {
        uint32_t flags = 0;
        struct query query = {
            .adapter = adapters[i].handle,
            .type = 15,
            .data = (uintptr_t)&flags,
            .size = sizeof(flags),
        };
        if (ioctl(fd, _IOWR(0x47, 0x09, struct query), &query) < 0) {
            perror("query adapter type");
            close(fd);
            return 1;
        }
        printf("adapter %u LUID=%08" PRIx32 ":%08" PRIx32 " type=%08" PRIx32 "\n",
               i, adapters[i].luid_hi, adapters[i].luid_lo, flags);
        ioctl(fd, _IOWR(0x47, 0x15, uint32_t), &adapters[i].handle);
    }
    printf("PASS: DXG enumeration and adapter queries (%u adapters)\n", request.count);
    close(fd);
    return 0;
}
