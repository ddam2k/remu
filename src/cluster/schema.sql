CREATE TABLE IF NOT EXISTS remu_cluster (
    name text PRIMARY KEY
);

CREATE TABLE IF NOT EXISTS remu_cluster_node (
    cluster text NOT NULL REFERENCES remu_cluster(name),
    name text NOT NULL,
    url text NOT NULL,
    token text NOT NULL,
    sample jsonb,
    observed_at timestamptz,
    PRIMARY KEY (cluster, name),
    UNIQUE (cluster, url)
);

CREATE TABLE IF NOT EXISTS remu_cluster_vm (
    cluster text NOT NULL,
    id text NOT NULL,
    node text NOT NULL,
    name text NOT NULL,
    request jsonb NOT NULL,
    guest jsonb NOT NULL,
    reserve_bytes bigint NOT NULL CHECK (reserve_bytes >= 0),
    instance text NOT NULL,
    desired text NOT NULL DEFAULT 'running' CHECK (desired IN ('running', 'stopped')),
    observed boolean NOT NULL DEFAULT false,
    next_attempt timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (cluster, id),
    FOREIGN KEY (cluster, node) REFERENCES remu_cluster_node(cluster, name)
);

CREATE INDEX IF NOT EXISTS remu_cluster_vm_node
    ON remu_cluster_vm(cluster, node);

ALTER TABLE remu_cluster_vm ADD COLUMN IF NOT EXISTS request_key text;
ALTER TABLE remu_cluster_vm ADD COLUMN IF NOT EXISTS requested_node text;
CREATE UNIQUE INDEX IF NOT EXISTS remu_cluster_vm_request
    ON remu_cluster_vm(cluster, request_key);
