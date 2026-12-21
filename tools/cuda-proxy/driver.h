#ifndef REMU_CUDA_DRIVER_H
#define REMU_CUDA_DRIVER_H
/* CUDA Driver API ABI types used by the supported subset, independent of SDK. */
#include <stddef.h>
#include <stdint.h>
_Static_assert(sizeof(void *) == 8 && sizeof(size_t) == 8, "CUDA proxy requires a 64-bit Linux ABI");
typedef int CUresult;
typedef int CUdevice;
typedef uint64_t CUdeviceptr;
typedef void *CUcontext;
typedef void *CUmodule;
typedef void *CUfunction;
typedef void *CUstream;
#endif
