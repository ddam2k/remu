CREATE TABLE remu_access_dependency (
    cluster text NOT NULL,
    consumer_kind text NOT NULL,
    consumer_key text NOT NULL,
    target_kind text NOT NULL,
    target_key text NOT NULL,
    PRIMARY KEY (cluster, consumer_kind, consumer_key, target_kind, target_key),
    FOREIGN KEY (cluster, consumer_kind, consumer_key) REFERENCES remu_access_resource(cluster, kind, resource_key) ON DELETE CASCADE,
    FOREIGN KEY (cluster, target_kind, target_key) REFERENCES remu_access_resource(cluster, kind, resource_key) ON DELETE RESTRICT
);
CREATE INDEX remu_access_dependency_target ON remu_access_dependency(cluster,target_kind,target_key);
