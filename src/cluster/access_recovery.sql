ALTER TABLE remu_access_audit ADD COLUMN request_id text;
ALTER TABLE remu_access_audit ADD COLUMN before_value jsonb;
ALTER TABLE remu_access_audit ADD COLUMN after_value jsonb;
ALTER TABLE remu_access_audit ADD COLUMN previous_group_id text;
ALTER TABLE remu_access_audit ADD COLUMN service_id text;

-- Record committed changes in the transaction that makes them. Only access
-- metadata is recorded; boot settings, paths, keys and credentials are excluded.
CREATE FUNCTION remu_access_audit_change() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    old_data jsonb := CASE WHEN TG_OP <> 'INSERT' THEN to_jsonb(OLD) END;
    new_data jsonb := CASE WHEN TG_OP <> 'DELETE' THEN to_jsonb(NEW) END;
    data jsonb := COALESCE(new_data, old_data);
    group_name text;
    previous_group text;
    recipient text;
    resource_name text;
BEGIN
    IF TG_TABLE_NAME = 'remu_access_resource' THEN
        old_data := old_data - ARRAY['reference', 'display_name', 'description'];
        new_data := new_data - ARRAY['reference', 'display_name', 'description'];
        group_name := data->>'group_id';
        previous_group := old_data->>'group_id';
        IF previous_group IS DISTINCT FROM group_name AND TG_OP = 'UPDATE' THEN
            recipient := group_name;
        END IF;
        resource_name := (data->>'kind') || '/' || (data->>'resource_key');
    ELSIF TG_TABLE_NAME = 'remu_access_group' THEN
        group_name := data->>'id';
        resource_name := 'groups/' || group_name;
    ELSIF TG_TABLE_NAME = 'remu_access_share' THEN
        SELECT group_id INTO group_name FROM remu_access_resource
         WHERE cluster=data->>'cluster' AND kind=data->>'kind' AND resource_key=data->>'resource_key';
        recipient := data->>'recipient_group_id';
        resource_name := (data->>'kind') || '/' || (data->>'resource_key') || '/shares/' || recipient;
    ELSIF TG_TABLE_NAME = 'remu_access_member' THEN
        group_name := data->>'group_id';
        resource_name := 'groups/' || group_name || '/members/' || (data->>'user_id');
    ELSE
        group_name := data->>'group_id';
        resource_name := 'groups/' || group_name || '/nodes/' || (data->>'node');
    END IF;
    IF old_data IS DISTINCT FROM new_data THEN
        INSERT INTO remu_access_audit(cluster, actor_id, group_id, target_group_id, action, resource, result,
                                      request_id, before_value, after_value, previous_group_id, service_id)
        VALUES(data->>'cluster', COALESCE(NULLIF(current_setting('remu.actor', true), ''), 'system'),
               group_name, recipient, TG_OP, resource_name, 200,
               COALESCE(NULLIF(current_setting('remu.request_id', true), ''), 'tx-' || txid_current()::text),
               old_data, new_data, previous_group, NULLIF(current_setting('remu.service_id', true), ''));
    END IF;
    RETURN NULL;
END;
$$;

CREATE TRIGGER remu_audit_group AFTER INSERT OR UPDATE OR DELETE ON remu_access_group FOR EACH ROW EXECUTE FUNCTION remu_access_audit_change();
CREATE TRIGGER remu_audit_member AFTER INSERT OR UPDATE OR DELETE ON remu_access_member FOR EACH ROW EXECUTE FUNCTION remu_access_audit_change();
CREATE TRIGGER remu_audit_node AFTER INSERT OR UPDATE OR DELETE ON remu_access_node FOR EACH ROW EXECUTE FUNCTION remu_access_audit_change();
CREATE TRIGGER remu_audit_resource AFTER INSERT OR UPDATE OR DELETE ON remu_access_resource FOR EACH ROW EXECUTE FUNCTION remu_access_audit_change();
CREATE TRIGGER remu_audit_share AFTER INSERT OR UPDATE OR DELETE ON remu_access_share FOR EACH ROW EXECUTE FUNCTION remu_access_audit_change();

-- Persist the operation intent separately from resource ownership. A failed
-- response must never discard an allocation whose backend outcome is unknown.
CREATE TABLE remu_access_operation (
    cluster text NOT NULL,
    kind text NOT NULL,
    resource_key text NOT NULL,
    operation text NOT NULL CHECK (operation IN ('create','resize','update','delete','snapshot')),
    request_hash text,
    request_key text,
    detail jsonb NOT NULL DEFAULT '{}'::jsonb,
    started_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (cluster,kind,resource_key),
    FOREIGN KEY (cluster,kind,resource_key) REFERENCES remu_access_resource(cluster,kind,resource_key) ON DELETE CASCADE
);

CREATE TABLE remu_access_idempotency (
    cluster text NOT NULL REFERENCES remu_cluster(name),
    actor_id text NOT NULL,
    group_id text NOT NULL,
    operation text NOT NULL,
    request_key text NOT NULL,
    request_hash text NOT NULL,
    status integer,
    response jsonb,
    resource_kind text,
    resource_key text,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (cluster,actor_id,group_id,operation,request_key)
);
