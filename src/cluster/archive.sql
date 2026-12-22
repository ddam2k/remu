CREATE TABLE remu_cluster_archive (
    cluster text NOT NULL REFERENCES remu_cluster(name) ON DELETE CASCADE,
    id text NOT NULL,
    vm_id text NOT NULL,
    node text NOT NULL,
    name text NOT NULL,
    actor text NOT NULL,
    memo text NOT NULL DEFAULT '',
    phase text NOT NULL CHECK (phase IN ('backing_up','cleanup','complete','restoring','restored','failed')),
    plan jsonb NOT NULL,
    restore_reserved boolean NOT NULL DEFAULT false,
    size_bytes bigint NOT NULL DEFAULT 0 CHECK (size_bytes >= 0),
    error text,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY(cluster,id)
);
CREATE UNIQUE INDEX remu_archive_active_vm ON remu_cluster_archive(cluster,vm_id) WHERE phase NOT IN ('restored','failed');
