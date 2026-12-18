CREATE TABLE remu_access_enabled (
    cluster text PRIMARY KEY REFERENCES remu_cluster(name)
);

CREATE TABLE remu_access_group (
    cluster text NOT NULL REFERENCES remu_cluster(name),
    id text NOT NULL,
    name text NOT NULL,
    cpus bigint CHECK (cpus >= 0),
    memory_mib bigint CHECK (memory_mib >= 0),
    disk_bytes bigint CHECK (disk_bytes >= 0),
    vms bigint CHECK (vms >= 0),
    all_nodes boolean NOT NULL DEFAULT true,
    PRIMARY KEY (cluster, id),
    UNIQUE (cluster, name)
);

CREATE TABLE remu_access_member (
    cluster text NOT NULL,
    group_id text NOT NULL,
    user_id text NOT NULL,
    role text NOT NULL CHECK (role IN ('member', 'group_admin')),
    PRIMARY KEY (cluster, group_id, user_id),
    FOREIGN KEY (cluster, group_id) REFERENCES remu_access_group(cluster, id) ON DELETE CASCADE
);

CREATE TABLE remu_access_node (
    cluster text NOT NULL,
    group_id text NOT NULL,
    node text NOT NULL,
    PRIMARY KEY (cluster, group_id, node),
    FOREIGN KEY (cluster, group_id) REFERENCES remu_access_group(cluster, id) ON DELETE CASCADE,
    FOREIGN KEY (cluster, node) REFERENCES remu_cluster_node(cluster, name)
);

CREATE TABLE remu_access_resource (
    cluster text NOT NULL,
    kind text NOT NULL,
    resource_key text NOT NULL,
    group_id text NOT NULL,
    owner_id text NOT NULL,
    visibility text NOT NULL CHECK (visibility IN ('private', 'group', 'public')),
    display_name text NOT NULL,
    description text NOT NULL DEFAULT '',
    node text,
    reference text,
    cpus bigint NOT NULL DEFAULT 0 CHECK (cpus >= 0),
    memory_mib bigint NOT NULL DEFAULT 0 CHECK (memory_mib >= 0),
    disk_bytes bigint NOT NULL DEFAULT 0 CHECK (disk_bytes >= 0),
    vms bigint NOT NULL DEFAULT 0 CHECK (vms >= 0),
    pending boolean NOT NULL DEFAULT false,
    PRIMARY KEY (cluster, kind, resource_key),
    UNIQUE (cluster, group_id, kind, display_name),
    FOREIGN KEY (cluster, group_id) REFERENCES remu_access_group(cluster, id)
);

CREATE INDEX remu_access_resource_group ON remu_access_resource (cluster, group_id);
CREATE INDEX remu_access_resource_reference ON remu_access_resource (cluster, kind, reference);

CREATE TABLE remu_access_share (
    cluster text NOT NULL,
    kind text NOT NULL,
    resource_key text NOT NULL,
    recipient_group_id text NOT NULL,
    permission text NOT NULL CHECK (permission IN ('view', 'use')),
    PRIMARY KEY (cluster, kind, resource_key, recipient_group_id),
    FOREIGN KEY (cluster, kind, resource_key) REFERENCES remu_access_resource(cluster, kind, resource_key) ON DELETE CASCADE,
    FOREIGN KEY (cluster, recipient_group_id) REFERENCES remu_access_group(cluster, id) ON DELETE CASCADE
);
