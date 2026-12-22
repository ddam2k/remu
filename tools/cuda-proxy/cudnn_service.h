#ifndef REMU_CUDNN_SERVICE_H
#define REMU_CUDNN_SERVICE_H
#include "compat_service.h"
#include "compat_protocol.h"
struct remu_cudnn_session;
int remu_cudnn_dispatch(struct remu_cudnn_session **session, struct remu_compat_session *compat,
    struct remu_compat_call *call, size_t payload, int has_context);
void remu_cudnn_reset(struct remu_cudnn_session **session);
#endif
