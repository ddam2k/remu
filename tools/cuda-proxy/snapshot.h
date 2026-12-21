/* Live-session VRAM checkpoint extension to the REMu CUDA proxy. */
#ifndef REMU_CUDA_SNAPSHOT_H
#define REMU_CUDA_SNAPSHOT_H

#ifdef __cplusplus
extern "C" {
#endif

/* Return CUDA Driver API result codes. The calling thread must have the
 * primary CUDA context current. Keep the same context and allocation layout
 * alive between calls. Both operations synchronize all submitted GPU work. */
int remu_cuda_snapshot_save(const char *path);
int remu_cuda_snapshot_restore(const char *path);

#ifdef __cplusplus
}
#endif
#endif
