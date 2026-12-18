CREATE TABLE remu_access_audit (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    cluster text NOT NULL REFERENCES remu_cluster(name),
    at timestamptz NOT NULL DEFAULT clock_timestamp(),
    actor_id text NOT NULL,
    group_id text,
    target_group_id text,
    action text NOT NULL,
    resource text NOT NULL,
    result integer NOT NULL
);
CREATE INDEX remu_access_audit_group ON remu_access_audit(cluster,group_id,id DESC);
CREATE INDEX remu_access_audit_actor ON remu_access_audit(cluster,actor_id,id DESC);
