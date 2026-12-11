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

ALTER TABLE remu_cluster_node ADD COLUMN IF NOT EXISTS underlay_ip inet;
CREATE UNIQUE INDEX IF NOT EXISTS remu_cluster_node_underlay
    ON remu_cluster_node(cluster, underlay_ip) WHERE underlay_ip IS NOT NULL;

CREATE TABLE IF NOT EXISTS remu_cluster_network (
    cluster text NOT NULL REFERENCES remu_cluster(name),
    name text NOT NULL,
    vni integer NOT NULL CHECK (vni BETWEEN 1 AND 16777215),
    mtu integer NOT NULL CHECK (mtu BETWEEN 576 AND 9000),
    generation bigint NOT NULL DEFAULT 1,
    PRIMARY KEY (cluster, name),
    UNIQUE (cluster, vni)
);

CREATE TABLE IF NOT EXISTS remu_cluster_node_network (
    cluster text NOT NULL,
    node text NOT NULL,
    network text NOT NULL,
    applied_generation bigint NOT NULL DEFAULT 0,
    ready boolean NOT NULL DEFAULT false,
    error text,
    updated_at timestamptz,
    instance text,
    PRIMARY KEY (cluster, node, network),
    FOREIGN KEY (cluster, node) REFERENCES remu_cluster_node(cluster, name) ON DELETE CASCADE,
    FOREIGN KEY (cluster, network) REFERENCES remu_cluster_network(cluster, name) ON DELETE CASCADE
);
ALTER TABLE remu_cluster_node_network ADD COLUMN IF NOT EXISTS instance text;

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
