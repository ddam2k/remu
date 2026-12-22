#ifndef REMU_CUDA_COMPAT_SERVICE_H
#define REMU_CUDA_COMPAT_SERVICE_H
#include <stddef.h>
#include <stdint.h>
struct remu_compat_session;
int remu_compat_dispatch(struct remu_compat_session **session, unsigned char *body, size_t size, int has_context, void *driver);
void remu_compat_reset(struct remu_compat_session **session);
int remu_compat_stream(struct remu_compat_session *session, uint64_t id, void **stream);
void *remu_compat_blas_handle(struct remu_compat_session *session,uint64_t id);
int remu_compat_snapshot_supported(const struct remu_compat_session *session);
int remu_compat_vmm_allocate(void *driver, int device, uint64_t requested, size_t bytes,
                             uint64_t *address, size_t *mapped);
int remu_compat_vmm_free(void *driver, uint64_t address, size_t mapped);
#endif
