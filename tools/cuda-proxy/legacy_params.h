#ifndef REMU_CUDA_LEGACY_PARAMS_H
#define REMU_CUDA_LEGACY_PARAMS_H
#include <cuda.h>
#include <stddef.h>

#define REMU_LEGACY_MAX_BYTES 4096
struct remu_legacy_layout;
struct remu_legacy_layout *remu_legacy_read_layout(const void *image, size_t size,
    const char *name, int major, int minor);
CUresult remu_legacy_pack(const struct remu_legacy_layout *layout, void **args,
    unsigned char *buffer, size_t *size);
#endif
