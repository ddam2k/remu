-- Before operation intents were persisted, a snapshot reservation could lack
-- the node even if the originating VM was already assigned to it.
UPDATE remu_access_resource snapshot SET node=vm.node
FROM remu_access_resource vm
WHERE snapshot.cluster=vm.cluster AND snapshot.kind='snapshot'
  AND snapshot.reference=vm.resource_key AND vm.kind='vm'
  AND snapshot.node IS NULL AND vm.node IS NOT NULL;

-- Recover existing allocation reservations from authoritative inventories.
-- VM dispatch, inline root disks, staged ISO uploads and prior deletion
-- requests retain their existing lifecycle because their intent is ambiguous.
INSERT INTO remu_access_operation(cluster,kind,resource_key,operation,detail)
SELECT r.cluster,r.kind,r.resource_key,'create','{"legacy":true}'::jsonb
FROM remu_access_resource r
WHERE r.pending AND NOT r.deleting AND r.kind IN ('raw','rbd','cephfs','network','router','forward','ingress','certificate','service_group')
  AND NOT EXISTS (
    SELECT 1 FROM remu_access_dependency d WHERE d.cluster=r.cluster
      AND d.target_kind=r.kind AND d.target_key=r.resource_key AND d.consumer_kind='vm'
  )
ON CONFLICT DO NOTHING;
