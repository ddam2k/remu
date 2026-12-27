CREATE TABLE remu_cluster_image_version (
    cluster text NOT NULL REFERENCES remu_cluster(name) ON DELETE CASCADE,
    image_version_id text NOT NULL,
    job_id text,
    owner_id text NOT NULL,
    group_id text,
    node text NOT NULL,
    resolved_image jsonb NOT NULL,
    raw_key text,
    state text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (cluster, image_version_id),
    UNIQUE (cluster, job_id)
);
CREATE INDEX remu_cluster_image_version_raw
    ON remu_cluster_image_version(cluster, node, raw_key);
