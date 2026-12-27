ALTER TABLE remu_cluster_service_group
    ADD COLUMN active_revision bigint,
    ADD COLUMN previous_revision bigint,
    ADD COLUMN target_revision bigint,
    ADD COLUMN rollout_id text;
ALTER TABLE remu_cluster_service_member
    ADD COLUMN revision bigint,
    ADD COLUMN started_at timestamptz NOT NULL DEFAULT clock_timestamp();

CREATE TABLE remu_cluster_service_revision (
    cluster text NOT NULL,
    group_name text NOT NULL,
    revision bigint NOT NULL,
    image_version_id text NOT NULL,
    config jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (cluster,group_name,revision),
    FOREIGN KEY (cluster,group_name) REFERENCES remu_cluster_service_group(cluster,name) ON DELETE CASCADE,
    FOREIGN KEY (cluster,image_version_id) REFERENCES remu_cluster_image_version(cluster,image_version_id)
);
CREATE TABLE remu_cluster_service_rollout (
    cluster text NOT NULL,
    group_name text NOT NULL,
    rollout_id text NOT NULL,
    actor text NOT NULL,
    generation bigint NOT NULL,
    source_revision bigint NOT NULL,
    target_revision bigint NOT NULL,
    target_count integer,
    phase text NOT NULL,
    error text,
    history jsonb NOT NULL DEFAULT '[]',
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (cluster,group_name,rollout_id),
    FOREIGN KEY (cluster,group_name) REFERENCES remu_cluster_service_group(cluster,name) ON DELETE CASCADE
);
CREATE TABLE remu_cluster_rollout_request (
    cluster text NOT NULL,
    group_name text NOT NULL,
    request_key text NOT NULL,
    actor text NOT NULL,
    request_hash text NOT NULL,
    rollout_id text NOT NULL,
    PRIMARY KEY (cluster,group_name,request_key),
    FOREIGN KEY (cluster,group_name,rollout_id)
        REFERENCES remu_cluster_service_rollout(cluster,group_name,rollout_id) ON DELETE CASCADE
);
CREATE TABLE remu_cluster_ingress_targets (
    cluster text NOT NULL REFERENCES remu_cluster(name) ON DELETE CASCADE,
    controller text NOT NULL,
    targets jsonb NOT NULL,
    observed_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (cluster,controller)
);

-- Only a verified, registered source can be promoted to a rollback point.
UPDATE remu_cluster_service_group g SET active_revision=1,
    config=jsonb_set(g.config,'{image_version_id}',to_jsonb(v.image_version_id))
FROM remu_cluster_image_version v
WHERE g.cluster=v.cluster AND g.source_node=v.node AND v.state='ready'
    AND g.config#>>'{boot,disk}'=v.raw_path AND g.config#>>'{readiness,type}'='http_get'
    AND NOT COALESCE((g.config->>'live_snapshot')::boolean,false)
    AND g.config->>'vm_ids' IS NULL AND g.config->>'source_vm_id' IS NULL
    AND g.config->>'snapshot_id'='' AND v.resolved_image->>'architecture'='amd64';
INSERT INTO remu_cluster_service_revision (cluster,group_name,revision,image_version_id,config)
SELECT cluster,name,1,config->>'image_version_id',config FROM remu_cluster_service_group WHERE active_revision=1;
UPDATE remu_cluster_service_member m SET revision=1 FROM remu_cluster_service_group g
WHERE g.cluster=m.cluster AND g.name=m.group_name AND g.active_revision=1;
