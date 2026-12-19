CREATE TABLE IF NOT EXISTS remu_cluster_container_job (
    cluster text NOT NULL REFERENCES remu_cluster(name),
    id text NOT NULL,
    actor text NOT NULL,
    state text NOT NULL,
    data jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (cluster, id)
);
CREATE INDEX IF NOT EXISTS remu_container_job_pending
    ON remu_cluster_container_job(cluster, state, updated_at);
CREATE UNIQUE INDEX IF NOT EXISTS remu_container_job_vm
    ON remu_cluster_container_job(cluster, (data->'resources'->'vm'->>'id'))
    WHERE data->'resources'->'vm'->>'id' IS NOT NULL;

