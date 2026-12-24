CREATE TABLE IF NOT EXISTS remu_schema_version (
    version integer PRIMARY KEY
);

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
ALTER TABLE remu_cluster_node ADD COLUMN IF NOT EXISTS ingress_bind_ip inet;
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

ALTER TABLE remu_cluster_network ADD COLUMN IF NOT EXISTS kind text NOT NULL DEFAULT 'overlay';
ALTER TABLE remu_cluster_network ADD COLUMN IF NOT EXISTS cidr text NOT NULL DEFAULT '10.42.0.0/24';
DO $$ BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM information_schema.columns
        WHERE table_name='remu_cluster_network' AND column_name='nat_enabled'
    ) THEN
        ALTER TABLE remu_cluster_network ADD COLUMN nat_enabled boolean NOT NULL DEFAULT false;
        UPDATE remu_cluster_network SET nat_enabled=true WHERE name='default';
    END IF;
END $$;
ALTER TABLE remu_cluster_network ADD COLUMN IF NOT EXISTS gateway_ip inet;
ALTER TABLE remu_cluster_network ADD COLUMN IF NOT EXISTS gateway_node text;

CREATE TABLE IF NOT EXISTS remu_cluster_router (
    cluster text NOT NULL REFERENCES remu_cluster(name),
    name text NOT NULL,
    config jsonb NOT NULL,
    generation bigint NOT NULL DEFAULT 1,
    deleting boolean NOT NULL DEFAULT false,
    PRIMARY KEY (cluster, name)
);

CREATE TABLE IF NOT EXISTS remu_cluster_node_router (
    cluster text NOT NULL,
    node text NOT NULL,
    router text NOT NULL,
    applied_generation bigint NOT NULL DEFAULT 0,
    ready boolean NOT NULL DEFAULT false,
    error text,
    instance text,
    PRIMARY KEY (cluster, node, router),
    FOREIGN KEY (cluster, node) REFERENCES remu_cluster_node(cluster, name) ON DELETE CASCADE,
    FOREIGN KEY (cluster, router) REFERENCES remu_cluster_router(cluster, name) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS remu_cluster_network_lease (
    cluster text NOT NULL,
    network text NOT NULL,
    vm_id text NOT NULL,
    nic_index integer NOT NULL,
    address inet NOT NULL,
    state text NOT NULL DEFAULT 'reserved' CHECK (state IN ('reserved','active','held')),
    PRIMARY KEY (cluster, vm_id, nic_index),
    UNIQUE (cluster, network, address),
    FOREIGN KEY (cluster, network) REFERENCES remu_cluster_network(cluster, name)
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

CREATE TABLE IF NOT EXISTS remu_cluster_disk_lease (
    cluster text NOT NULL REFERENCES remu_cluster(name),
    uri text NOT NULL,
    vm_id text NOT NULL,
    PRIMARY KEY (cluster, uri)
);
CREATE INDEX IF NOT EXISTS remu_cluster_disk_lease_vm
    ON remu_cluster_disk_lease(cluster, vm_id);

CREATE INDEX IF NOT EXISTS remu_cluster_vm_node
    ON remu_cluster_vm(cluster, node);

CREATE TABLE IF NOT EXISTS remu_cluster_service_group (
    cluster text NOT NULL REFERENCES remu_cluster(name),
    name text NOT NULL,
    config jsonb NOT NULL,
    source_node text,
    next_index bigint NOT NULL DEFAULT 0,
    next_attempt timestamptz NOT NULL DEFAULT clock_timestamp(),
    error text,
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (cluster, name),
    FOREIGN KEY (cluster, source_node) REFERENCES remu_cluster_node(cluster, name)
);
ALTER TABLE remu_cluster_service_group ADD COLUMN IF NOT EXISTS next_attempt timestamptz NOT NULL DEFAULT clock_timestamp();
ALTER TABLE remu_cluster_service_group ADD COLUMN IF NOT EXISTS deleting boolean NOT NULL DEFAULT false;
ALTER TABLE remu_cluster_service_group ADD COLUMN IF NOT EXISTS low_since timestamptz;
ALTER TABLE remu_cluster_service_group ADD COLUMN IF NOT EXISTS last_scale_at timestamptz;
ALTER TABLE remu_cluster_service_group ADD COLUMN IF NOT EXISTS automatic_snapshot_id text;
ALTER TABLE remu_cluster_service_group ADD COLUMN IF NOT EXISTS automatic_snapshot_vm text;
ALTER TABLE remu_cluster_service_group ADD COLUMN IF NOT EXISTS automatic_snapshot_boot jsonb;
ALTER TABLE remu_cluster_service_group ADD COLUMN IF NOT EXISTS snapshot_phase text;

CREATE TABLE IF NOT EXISTS remu_cluster_forward (
    cluster text NOT NULL REFERENCES remu_cluster(name),
    name text NOT NULL,
    protocol text NOT NULL CHECK (protocol IN ('tcp','udp')),
    external_port integer NOT NULL CHECK (external_port BETWEEN 1 AND 65535),
    config jsonb NOT NULL,
    generation bigint NOT NULL DEFAULT 1,
    deleting boolean NOT NULL DEFAULT false,
    PRIMARY KEY (cluster, name)
);
ALTER TABLE remu_cluster_forward DROP CONSTRAINT IF EXISTS remu_cluster_forward_protocol_check;
ALTER TABLE remu_cluster_forward ADD CONSTRAINT remu_cluster_forward_protocol_check
    CHECK (protocol IN ('tcp','udp'));
CREATE UNIQUE INDEX IF NOT EXISTS remu_cluster_forward_port
    ON remu_cluster_forward(cluster, protocol, external_port) WHERE NOT deleting;

CREATE TABLE IF NOT EXISTS remu_cluster_node_forward (
    cluster text NOT NULL,
    node text NOT NULL,
    forward text NOT NULL,
    applied_generation bigint NOT NULL DEFAULT 0,
    ready boolean NOT NULL DEFAULT false,
    targets jsonb NOT NULL DEFAULT '[]'::jsonb,
    bind_ip inet,
    error text,
    instance text,
    updated_at timestamptz,
    PRIMARY KEY (cluster, node, forward),
    FOREIGN KEY (cluster, node) REFERENCES remu_cluster_node(cluster, name) ON DELETE CASCADE,
    FOREIGN KEY (cluster, forward) REFERENCES remu_cluster_forward(cluster, name) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS remu_cluster_service_member (
    cluster text NOT NULL,
    group_name text NOT NULL,
    vm_id text NOT NULL,
    member_index bigint NOT NULL,
    managed boolean NOT NULL DEFAULT true,
    draining boolean NOT NULL DEFAULT false,
    ready boolean NOT NULL DEFAULT false,
    PRIMARY KEY (cluster, group_name, vm_id),
    UNIQUE (cluster, group_name, member_index),
    FOREIGN KEY (cluster, group_name) REFERENCES remu_cluster_service_group(cluster, name),
    FOREIGN KEY (cluster, vm_id) REFERENCES remu_cluster_vm(cluster, id)
);
ALTER TABLE remu_cluster_service_member ADD COLUMN IF NOT EXISTS drain_started_at timestamptz;

ALTER TABLE remu_cluster_vm ADD COLUMN IF NOT EXISTS request_key text;
ALTER TABLE remu_cluster_vm ADD COLUMN IF NOT EXISTS requested_node text;
ALTER TABLE remu_cluster_vm ADD COLUMN IF NOT EXISTS source_request jsonb;
CREATE UNIQUE INDEX IF NOT EXISTS remu_cluster_vm_request
    ON remu_cluster_vm(cluster, request_key);
CREATE TABLE IF NOT EXISTS remu_cluster_ingress_certificate (
    cluster text NOT NULL REFERENCES remu_cluster(name),
    name text NOT NULL,
    certificate_pem text NOT NULL,
    private_key_pem text NOT NULL,
    fingerprint text NOT NULL,
    PRIMARY KEY (cluster, name)
);

CREATE TABLE IF NOT EXISTS remu_cluster_ingress (
    cluster text NOT NULL REFERENCES remu_cluster(name),
    name text NOT NULL,
    config jsonb NOT NULL,
    certificate text GENERATED ALWAYS AS (config->>'certificate') STORED,
    PRIMARY KEY (cluster, name),
    FOREIGN KEY (cluster, certificate) REFERENCES remu_cluster_ingress_certificate(cluster, name)
);

CREATE UNIQUE INDEX IF NOT EXISTS remu_cluster_ingress_route
    ON remu_cluster_ingress (cluster, (config->>'domain'), ((config->>'external_port')::integer), (config->>'path'));

CREATE TABLE IF NOT EXISTS remu_cluster_ingress_load (
    cluster text NOT NULL REFERENCES remu_cluster(name),
    controller text NOT NULL,
    groups jsonb NOT NULL,
    observed_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (cluster, controller)
);
