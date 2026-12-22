#ifndef REMU_BLASLT_SERVICE_H
#define REMU_BLASLT_SERVICE_H
#include "compat_protocol.h"
struct remu_compat_session;
struct remu_blaslt_session;
int remu_blaslt_dispatch(struct remu_blaslt_session **session,struct remu_compat_session *compat,
    struct remu_compat_call *call,size_t payload,int has_context,void *driver);
int remu_blaslt_snapshot_supported(const struct remu_blaslt_session *session);
void remu_blaslt_reset(struct remu_blaslt_session **session);
#endif
