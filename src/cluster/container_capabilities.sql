-- Older controllers rewrite the decoded resource sample and can omit fields
-- added by a newer worker. Keep the advertised capability for the same node
-- instance until a new sample explicitly updates it.
CREATE OR REPLACE FUNCTION remu_preserve_node_container_vms()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF OLD.sample ? 'container_vms'
       AND NOT (NEW.sample ? 'container_vms')
       AND NEW.sample->>'instance' = OLD.sample->>'instance' THEN
        NEW.sample = jsonb_set(NEW.sample, '{container_vms}', OLD.sample->'container_vms');
    END IF;
    RETURN NEW;
END;
$$;

DROP TRIGGER IF EXISTS remu_preserve_node_container_vms ON remu_cluster_node;
CREATE TRIGGER remu_preserve_node_container_vms
BEFORE UPDATE OF sample ON remu_cluster_node
FOR EACH ROW EXECUTE FUNCTION remu_preserve_node_container_vms();
