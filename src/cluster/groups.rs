use super::{db::Reservation, *};
use crate::api::{Request, State};
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

pub(super) fn validate_source_vm(config: &ServiceGroupConfig, guest: &Guest, request: &Request) -> Result<()> {
    let boot = request.boot.as_ref().context("source VM has no boot configuration")?;
    ensure!(
        !boot.no_network && !boot.dxg_proxy && boot.gpu_devices.is_empty()
            && boot.data_disks.is_empty() && boot.overlay_base.is_empty()
            && boot.shared_folder.is_empty() && !boot.file_transfer
            && boot.cloud_init.is_none() && boot.container_env.is_none()
            && !crate::rbd::is_uri(&boot.disk) && !request.service_snapshot_clone
            && request.cluster_leases.len() == 1 && request.cluster_leases[0].name == config.lan,
        "source VM must have a single LAN and a cloneable boot configuration"
    );
    ensure!(config.autoscale.memory_target_percent == 0 || boot.memory_stats,
        "memory autoscaling requires memory_stats on the source VM");
    if config.live_snapshot {
        ensure!(guest.state == State::Running && guest.can_snapshot && crate::boot::can_snapshot(boot)
            && !boot.fast_boot, "live cloning requires a running snapshot-compatible VM");
    } else if guest.state == State::Running && !boot.disk.is_empty() {
        ensure!(guest.can_snapshot, "stop the source VM before copying its writable disk");
    }
    Ok(())
}

impl Controller {
    pub(super) async fn reconcile_groups_loop(self) {
        let mut interval = tokio::time::interval(Duration::from_secs(2));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            if let Err(error) = self.reconcile_group_once().await {
                eprintln!("cluster service group reconciliation: {error:#}");
            }
        }
    }

    async fn claim_group(
        &self,
        cold: Option<&str>,
    ) -> Result<
        Option<(
            ServiceGroupConfig,
            i64,
            bool,
            routes::access::operations::OperationLock,
        )>,
    > {
        let mut slot = self.db().await?;
        let tx = slot.as_mut().unwrap().transaction().await?;
        let row = tx
            .query_opt(
                "SELECT name,config,GREATEST(next_index,COALESCE((SELECT max(member_index) FROM remu_cluster_service_member m WHERE m.cluster=remu_cluster_service_group.cluster AND m.group_name=remu_cluster_service_group.name),0)),deleting FROM remu_cluster_service_group
            WHERE cluster=$1 AND (
                ($2::text IS NULL AND (next_attempt<=clock_timestamp() OR next_attempt>clock_timestamp()+interval '1 minute'))
                OR (name=$2 AND NOT deleting AND config->>'vm_ids' IS NULL
                    AND (config#>>'{autoscale,max}')::integer > 0
                    AND NOT EXISTS (SELECT 1 FROM remu_cluster_service_member m
                        WHERE m.cluster=$1 AND m.group_name=$2 AND NOT m.draining)))
            ORDER BY next_attempt,name LIMIT 1 FOR UPDATE SKIP LOCKED",
                &[&self.0.name, &cold],
            )
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let name: String = row.get(0);
        let Some(guard) =
            routes::access::operations::try_lock(self, "service_reconcile", &name).await?
        else {
            if cold.is_none() {
                tx.execute("UPDATE remu_cluster_service_group SET next_attempt=clock_timestamp()+interval '5 seconds' WHERE cluster=$1 AND name=$2", &[&self.0.name,&name]).await?;
            }
            tx.commit().await?;
            return Ok(None);
        };
        let config: ServiceGroupConfig = serde_json::from_value(row.get::<_, Value>(1))?;
        let index: i64 = row.get(2);
        let deleting: bool = row.get(3);
        tx.execute("UPDATE remu_cluster_service_group SET next_attempt=clock_timestamp()+interval '10 seconds'
            WHERE cluster=$1 AND name=$2", &[&self.0.name,&name]).await?;
        tx.commit().await?;
        Ok(Some((config, index + 1, deleting, guard)))
    }

    async fn finish_group(
        &self,
        name: &str,
        next_index: Option<i64>,
        error: Option<&str>,
    ) -> Result<()> {
        let slot = self.db().await?;
        let delay = if error.is_some() { 10 } else { 2 };
        slot.as_ref()
            .unwrap()
            .execute(
                "UPDATE remu_cluster_service_group
            SET next_index=COALESCE($3,next_index),error=$4,
                next_attempt=clock_timestamp()+($5::integer * interval '1 second'),
                updated_at=clock_timestamp()
            WHERE cluster=$1 AND name=$2",
                &[&self.0.name, &name, &next_index, &error, &delay],
            )
            .await?;
        Ok(())
    }

    pub(super) async fn reconcile_group_once(&self) -> Result<()> {
        self.reconcile_group(None).await
    }

    pub(super) async fn activate_group(&self, name: &str) -> Result<()> {
        self.reconcile_group(Some(name)).await
    }

    async fn reconcile_group(&self, cold: Option<&str>) -> Result<()> {
        let Some((config, index, deleting, _guard)) = self.claim_group(cold).await? else {
            return Ok(());
        };
        let name = config.name.clone();
        let ownership_matches = {
            let slot = self.db().await?;
            routes::access::service_members_match(slot.as_ref().unwrap(), &self.0.name, &name)
                .await?
        };
        if !ownership_matches {
            self.finish_group(
                &name,
                None,
                Some("service member ownership must match the service group"),
            )
            .await?;
            return Ok(());
        }
        let work = if config.vm_ids.is_some() {
            self.refresh_group_readiness(&config).await.map(|()| false)
        } else if deleting {
            self.reconcile_deleting_group(&name).await.map(|()| false)
        } else {
            self.reconcile_claimed_group(&config, index).await
        };
        match work {
            Ok(started) => {
                self.finish_group(&name, started.then_some(index), None)
                    .await
            }
            Err(error) => {
                let message = format!("{error:#}");
                self.finish_group(&name, None, Some(&message)).await?;
                Err(error)
            }
        }
    }

    async fn reconcile_deleting_group(&self, name: &str) -> Result<()> {
        let live = {
            let slot = self.db().await?;
            slot.as_ref().unwrap().query_opt("SELECT config,automatic_snapshot_id,automatic_snapshot_vm FROM remu_cluster_service_group WHERE cluster=$1 AND name=$2 AND automatic_snapshot_id IS NOT NULL", &[&self.0.name,&name]).await?
        };
        let rows = {
            let slot = self.db().await?;
            slot.as_ref()
                .unwrap()
                .query(
                    "SELECT m.vm_id,vm.guest->>'state' FROM remu_cluster_service_member m
            JOIN remu_cluster_vm vm ON vm.cluster=m.cluster AND vm.id=m.vm_id
            WHERE m.cluster=$1 AND m.group_name=$2",
                    &[&self.0.name, &name],
                )
                .await?
        };
        if let Some(live) = live {
            if rows
                .iter()
                .any(|row| !matches!(row.get::<_, String>(1).as_str(), "stopped" | "failed"))
            {
                let slot = self.db().await?;
                slot.as_ref().unwrap().execute("UPDATE remu_cluster_vm SET desired='stopped',next_attempt=clock_timestamp() WHERE cluster=$1 AND id IN (SELECT vm_id FROM remu_cluster_service_member WHERE cluster=$1 AND group_name=$2) AND guest->>'state' NOT IN ('stopped','failed')", &[&self.0.name,&name]).await?;
                self.0.dispatch_wake.notify_one();
                return Ok(());
            }
            let config: ServiceGroupConfig = serde_json::from_value(live.get(0))?;
            let (nodes, _) = self.inventory().await?;
            let node = nodes
                .iter()
                .find(|node| node.fresh && node.endpoint.name == config.source_node)
                .context("automatic snapshot node unavailable")?;
            let id: String = live.get(1);
            let owner: String = live.get(2);
            self.remove_live_snapshot(&config, &id, &owner, &node.endpoint).await?;
        }
        for row in rows {
            let id: String = row.get(0);
            let state: String = row.get(1);
            if state == "stopped" || state == "failed" {
                self.cleanup_group_member(name, &id).await?;
                let slot = self.db().await?;
                slot.as_ref()
                    .unwrap()
                    .execute(
                        "DELETE FROM remu_cluster_service_member
                    WHERE cluster=$1 AND group_name=$2 AND vm_id=$3",
                        &[&self.0.name, &name, &id],
                    )
                    .await?;
            } else {
                let slot = self.db().await?;
                slot.as_ref()
                    .unwrap()
                    .execute(
                        "UPDATE remu_cluster_vm
                    SET desired='stopped',next_attempt=clock_timestamp()
                    WHERE cluster=$1 AND id=$2",
                        &[&self.0.name, &id],
                    )
                    .await?;
                self.0.dispatch_wake.notify_one();
            }
        }
        let mut slot = self.db().await?;
        let tx = slot.as_mut().unwrap().transaction().await?;
        self.lock(&tx).await?;
        ensure!(
            routes::access::service_members_match(&tx, &self.0.name, name).await?,
            "service member ownership must match the service group"
        );
        tx.query_one("SELECT set_config('remu.service_id',$1,true)", &[&name])
            .await?;
        let remaining: i64 = tx
            .query_one(
                "SELECT count(*) FROM remu_cluster_service_member
            WHERE cluster=$1 AND group_name=$2",
                &[&self.0.name, &name],
            )
            .await?
            .get(0);
        if remaining == 0 {
            tx.execute(
                "DELETE FROM remu_cluster_service_group
                WHERE cluster=$1 AND name=$2 AND deleting",
                &[&self.0.name, &name],
            )
            .await?;
            super::routes::access::release_resource(&tx, &self.0.name, "service_group", name)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    // Cluster-managed members hold quota until the node confirms deletion.
    async fn cleanup_group_member(&self, name: &str, id: &str) -> Result<()> {
        use super::routes::access;
        let _operation = access::lock_vm_operation(self, id)
            .await
            .map_err(|error| anyhow::anyhow!(error.1))?;
        self.cleanup_group_member_locked(name, id).await
    }

    pub(super) async fn cleanup_group_member_locked(&self, name: &str, id: &str) -> Result<()> {
        use super::routes::access;
        let mut slot = self.db().await?;
        let tx = slot.as_mut().unwrap().transaction().await?;
        self.lock(&tx).await?;
        ensure!(
            access::service_members_match(&tx, &self.0.name, name).await?,
            "service member ownership must match the service group"
        );
        tx.query_one("SELECT set_config('remu.service_id',$1,true)", &[&name])
            .await?;
        let Some(row) = tx.query_opt("SELECT v.node,v.observed,v.guest->>'state' FROM remu_cluster_vm v JOIN remu_cluster_service_member m ON m.cluster=v.cluster AND m.vm_id=v.id WHERE v.cluster=$1 AND v.id=$2 AND m.group_name=$3 AND m.managed FOR UPDATE OF v", &[&self.0.name,&id,&name]).await? else {
            return Ok(());
        };
        let node: String = row.get(0);
        let observed: bool = row.get(1);
        let state: String = row.get(2);
        ensure!(
            observed && matches!(state.as_str(), "stopped" | "failed"),
            "service member is not ready for cleanup"
        );
        ensure!(tx.query_opt("SELECT 1 FROM remu_access_dependency WHERE cluster=$1 AND target_kind='vm' AND target_key=$2 LIMIT 1", &[&self.0.name,&id]).await?.is_none(), "service member is in use");
        ensure!(tx.query_opt("SELECT 1 FROM remu_access_resource WHERE cluster=$1 AND kind='snapshot' AND reference=$2 AND pending LIMIT 1", &[&self.0.name,&id]).await?.is_none(), "snapshot operation pending");
        let marked=tx.execute("UPDATE remu_access_resource SET pending=true,deleting=true WHERE cluster=$1 AND kind='vm' AND resource_key=$2 AND (NOT pending OR deleting)", &[&self.0.name,&id]).await?;
        let owned = access::resource(&tx, &self.0.name, "vm", id)
            .await?
            .is_some();
        ensure!(!owned || marked == 1, "service member operation pending");
        if owned {
            tx.execute(
                "INSERT INTO remu_access_operation(cluster,kind,resource_key,operation,detail)
                VALUES($1,'vm',$2,'delete',$3) ON CONFLICT DO NOTHING",
                &[
                    &self.0.name,
                    &id,
                    &serde_json::json!({"service_group":name,"actor":"system","admin":true}),
                ],
            )
            .await?;
        }
        let endpoint = self
            .nodes(&tx)
            .await?
            .into_iter()
            .find(|entry| entry.fresh && entry.endpoint.name == node)
            .context("service member node is unavailable")?
            .endpoint;
        tx.commit().await?;
        drop(slot);
        let snapshots = self
            .node_request(
                endpoint.clone(),
                Method::GET,
                "/v1/node/snapshots".into(),
                Bytes::new(),
                None,
            )
            .await?;
        ensure!(
            snapshots.status.is_success(),
            "cannot check service member snapshots"
        );
        let snapshots: Vec<crate::api::Snapshot> = serde_json::from_slice(&snapshots.body)?;
        let retained = snapshots.iter().any(|snapshot| snapshot.vm_id == id);
        ensure!(
            !snapshots
                .iter()
                .any(|s| s.vm_id == id && s.state == crate::api::SnapshotState::Saving),
            "snapshot capture is pending"
        );
        let reply = self
            .node_request(
                endpoint,
                Method::DELETE,
                format!("/v1/vms/{id}?delete_transfer=true"),
                Bytes::new(),
                None,
            )
            .await?;
        ensure!(
            matches!(reply.status, StatusCode::NO_CONTENT | StatusCode::NOT_FOUND),
            "service member deletion failed: {}",
            reply.status
        );
        let mut slot = self.db().await?;
        let tx = slot.as_mut().unwrap().transaction().await?;
        self.lock(&tx).await?;
        tx.query_one("SELECT set_config('remu.service_id',$1,true)", &[&name])
            .await?;
        let retained = retained || tx.query_opt("SELECT 1 FROM remu_access_resource WHERE cluster=$1 AND kind='snapshot' AND reference=$2 LIMIT 1", &[&self.0.name,&id]).await?.is_some();
        tx.execute("DELETE FROM remu_access_dependency WHERE cluster=$1 AND consumer_kind='vm' AND consumer_key=$2", &[&self.0.name,&id]).await?;
        tx.execute(
            "DELETE FROM remu_cluster_disk_lease WHERE cluster=$1 AND vm_id=$2",
            &[&self.0.name, &id],
        )
        .await?;
        tx.execute(
            "DELETE FROM remu_cluster_network_lease WHERE cluster=$1 AND vm_id=$2",
            &[&self.0.name, &id],
        )
        .await?;
        tx.execute("DELETE FROM remu_cluster_service_member WHERE cluster=$1 AND group_name=$2 AND vm_id=$3", &[&self.0.name,&name,&id]).await?;
        tx.execute(
            "DELETE FROM remu_cluster_vm WHERE cluster=$1 AND id=$2",
            &[&self.0.name, &id],
        )
        .await?;
        if retained {
            tx.execute("UPDATE remu_access_resource SET cpus=0,memory_mib=0,disk_bytes=0,vms=0,pending=false,deleting=false WHERE cluster=$1 AND kind='vm' AND resource_key=$2", &[&self.0.name,&id]).await?;
            tx.execute("DELETE FROM remu_access_operation WHERE cluster=$1 AND kind='vm' AND resource_key=$2", &[&self.0.name,&id]).await?;
        } else {
            access::release_resource(&tx, &self.0.name, "vm", id).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn reconcile_claimed_group(
        &self,
        config: &ServiceGroupConfig,
        index: i64,
    ) -> Result<bool> {
        if config.live_snapshot || config.source_vm_id.is_some() {
            if let Some(started) = self.reconcile_live_bootstrap(config, index).await? {
                return Ok(started);
            }
        }
        self.refresh_group_readiness(config).await?;
        let (
            members,
            forward_names,
            ingress_load,
            low_elapsed,
            scale_elapsed,
            original_vm,
        ) = {
            let slot = self.db().await?;
            let client = slot.as_ref().unwrap();
            let members = client.query(
                    "SELECT m.vm_id,m.ready,m.draining,
                        COALESCE(m.drain_started_at<clock_timestamp()-interval '5 seconds',false),vm.guest
                FROM remu_cluster_service_member m
                JOIN remu_cluster_vm vm ON vm.cluster=m.cluster AND vm.id=m.vm_id
                WHERE m.cluster=$1 AND m.group_name=$2 ORDER BY m.member_index DESC",
                    &[&self.0.name, &config.name],
                )
                .await?;
            let forwards = client
                .query(
                    "SELECT name FROM remu_cluster_forward WHERE cluster=$1 AND NOT deleting
                   AND config->'target'->>'type'='service_group'
                   AND config->'target'->>'name'=$2",
                    &[&self.0.name, &config.name],
                )
                .await?;
            let Some(timers) = client
                .query_opt(
                    "SELECT COALESCE(extract(epoch FROM clock_timestamp()-low_since),0)::bigint,
                         COALESCE(extract(epoch FROM clock_timestamp()-last_scale_at),999999)::bigint, automatic_snapshot_vm
                 FROM remu_cluster_service_group WHERE cluster=$1 AND name=$2 AND NOT deleting",
                    &[&self.0.name, &config.name],
                )
                .await?
            else {
                return Ok(false);
            };
            let ingress_load = client
                .query(
                    "SELECT groups->$2::text FROM remu_cluster_ingress_load WHERE cluster=$1
                 AND groups ? $2 AND observed_at>clock_timestamp()-interval '15 seconds'",
                    &[&self.0.name, &config.name],
                )
                .await?;
            (
                members,
                forwards
                    .into_iter()
                    .map(|row| row.get::<_, String>(0))
                    .collect::<HashSet<_>>(),
                ingress_load,
                timers.get::<_, i64>(0),
                timers.get::<_, i64>(1),
                timers.get::<_, Option<String>>(2),
            )
        };
        let (nodes, _) = self.inventory().await?;
        let mut backend_sessions: HashMap<Ipv4Addr, u32> = HashMap::new();
        let mut ingress_sessions = HashMap::<String, u64>::new();
        let mut recent = 0;
        let mut pending = 0;
        for row in ingress_load {
            let load: super::ingress::GroupLoad = serde_json::from_value(row.get(0))?;
            recent += load.recent;
            pending += load.pending;
            for (vm, sessions) in load.active {
                *ingress_sessions.entry(vm).or_default() += sessions;
            }
        }
        for node in nodes.iter().filter(|node| node.fresh) {
            let Some(sample) = &node.sample else { continue };
            let mut node_sessions: HashMap<Ipv4Addr, u32> = HashMap::new();
            for load in sample
                .forwards
                .iter()
                .filter(|load| forward_names.contains(&load.name))
            {
                recent += u64::from(load.recent_connections);
                pending += u64::from(load.pending_connections);
                for backend in &load.sessions {
                    node_sessions
                        .entry(backend.ip)
                        .and_modify(|count| *count = (*count).max(backend.connections))
                        .or_insert(backend.connections);
                }
            }
            for (ip, count) in node_sessions {
                *backend_sessions.entry(ip).or_default() += count;
            }
        }
        let mut active = 0usize;
        let mut cpu = Vec::new();
        let mut memory = Vec::new();
        let mut candidates = Vec::new();
        for row in &members {
            let id: String = row.get(0);
            let ready: bool = row.get(1);
            let draining: bool = row.get(2);
            let guest: Guest = serde_json::from_value(row.get(4))?;
            let sessions = ingress_sessions.get(&id).copied().unwrap_or(0)
                + u64::from(guest.lan.as_ref().map_or(0, |lan| {
                    backend_sessions.get(&lan.address).copied().unwrap_or(0)
                }));
            if draining {
                let old_enough: bool = row.get(3);
                if old_enough && sessions == 0 && !guest.state.finished() {
                    if config.image_version_id.is_some()
                        && !self.rollout_drain_safe(&config.name, &id).await? {
                        continue;
                    }
                    let slot = self.db().await?;
                    let target = guest
                        .lan
                        .as_ref()
                        .map(|lan| format!("{}:{}", lan.address, config.guest_port))
                        .unwrap_or_default();
                    let unapplied: i64 = slot
                        .as_ref()
                        .unwrap()
                        .query_one(
                            "SELECT count(*) FROM remu_cluster_node_forward nf
                         JOIN remu_cluster_forward f ON f.cluster=nf.cluster AND f.name=nf.forward
                         JOIN remu_cluster_node n ON n.cluster=nf.cluster AND n.name=nf.node
                         WHERE nf.cluster=$1 AND f.config->'target'->>'type'='service_group'
                           AND f.config->'target'->>'name'=$2 AND NOT f.deleting
                           AND n.observed_at>clock_timestamp()-interval '15 seconds'
                           AND (NOT nf.ready OR nf.applied_generation<>f.generation
                                OR nf.instance<>n.sample->>'instance' OR nf.targets ? $3)",
                            &[&self.0.name, &config.name, &target],
                        )
                        .await?
                        .get(0);
                    if unapplied == 0 {
                        slot.as_ref().unwrap().execute(
                            "UPDATE remu_cluster_vm SET desired='stopped',next_attempt=clock_timestamp()
                             WHERE cluster=$1 AND id=$2",
                            &[&self.0.name,&id],
                        ).await?;
                        self.0.dispatch_wake.notify_one();
                    }
                }
                continue;
            }
            if guest.state.finished() {
                continue;
            }
            active += 1;
            if ready && guest.state == State::Running {
                if let Some(percent) = guest.cpu_percent {
                    cpu.push(percent);
                }
                if let Some(percent) = guest.memory_percent {
                    memory.push(percent);
                }
                candidates.push((id, sessions));
            } else if config.live_snapshot && guest.state == State::Running {
                candidates.push((id, sessions));
            }
        }
        let policy = &config.autoscale;
        let sessions = candidates.iter().map(|(_, count)| count).sum();
        let desired = target_replicas(policy, active, pending, recent, sessions, &cpu, &memory);
        if let Some(result) = self.reconcile_rollout(config, index, desired).await? {
            return Ok(result);
        }
        if active > desired {
            if candidates.len() < active {
                let slot = self.db().await?;
                slot.as_ref()
                    .unwrap()
                    .execute(
                        "UPDATE remu_cluster_service_group SET low_since=NULL
                     WHERE cluster=$1 AND name=$2",
                        &[&self.0.name, &config.name],
                    )
                    .await?;
                return Ok(false);
            }
            let slot = self.db().await?;
            slot.as_ref().unwrap().execute(
                "UPDATE remu_cluster_service_group SET low_since=COALESCE(low_since,clock_timestamp())
                 WHERE cluster=$1 AND name=$2",
                &[&self.0.name,&config.name],
            ).await?;
            if (policy.min == policy.max || low_elapsed >= i64::from(policy.scale_in_delay_secs))
                && scale_elapsed >= 10
                && let Some((id, _)) = candidates
                    .into_iter()
                    .filter(|(id, count)| {
                        original_vm.as_ref() != Some(id) && (config.live_snapshot || *count == 0)
                    })
                    .next()
            {
                slot.as_ref()
                    .unwrap()
                    .execute(
                        "UPDATE remu_cluster_service_member SET draining=true,ready=false,
                         drain_started_at=clock_timestamp()
                     WHERE cluster=$1 AND group_name=$2 AND vm_id=$3 AND NOT draining",
                        &[&self.0.name, &config.name, &id],
                    )
                    .await?;
                slot.as_ref().unwrap().execute(
                    "UPDATE remu_cluster_service_group SET low_since=NULL,last_scale_at=clock_timestamp()
                     WHERE cluster=$1 AND name=$2",
                    &[&self.0.name,&config.name],
                ).await?;
            }
            return Ok(false);
        }
        {
            let slot = self.db().await?;
            slot.as_ref().unwrap().execute(
                "UPDATE remu_cluster_service_group SET low_since=NULL WHERE cluster=$1 AND name=$2",
                &[&self.0.name,&config.name],
            ).await?;
        }
        if active >= desired || (active >= usize::from(policy.min) && scale_elapsed < 10) {
            return Ok(false);
        }
        self.place_group_member(config, index).await
    }

    pub(super) async fn place_group_member(&self, config: &ServiceGroupConfig, index: i64) -> Result<bool> {
        let (nodes, tracked) = self.inventory().await?;
        let original = nodes
            .iter()
            .find(|node| node.endpoint.name == config.source_node && node.ready_for_storage());
        let ready_nodes: HashSet<String> = {
            let slot = self.db().await?;
            slot.as_ref().unwrap().query(
                "SELECT nn.node FROM remu_cluster_node_network nn JOIN remu_cluster_network net
                 ON net.cluster=nn.cluster AND net.name=nn.network WHERE nn.cluster=$1 AND nn.network=$2
                 AND nn.ready AND nn.applied_generation=net.generation",
                &[&self.0.name,&config.lan],
            ).await?.into_iter().map(|row| row.get(0)).collect()
        };
        let allowed_nodes = {
            let slot = self.db().await?;
            let client = slot.as_ref().unwrap();
            if let Some(parent) =
                super::routes::access::resource(client, &self.0.name, "service_group", &config.name)
                    .await?
            {
                ensure!(!parent.pending, "service group operation pending");
                super::routes::access::allowed_nodes(client, &self.0.name, &parent.group)
                    .await
                    .map_err(|error| anyhow::anyhow!(error.1))?
            } else {
                None
            }
        };
        let mut targets: Vec<_> = nodes
            .iter()
            .filter(|node| {
                node.ready_for_vms()
                    && node.sample.as_ref().is_some_and(|sample| {
                        config.boot.as_ref().map(|boot| boot.architecture)
                            .or_else(|| original.and_then(|source| source.sample.as_ref().map(|s| s.architecture)))
                            == Some(sample.architecture)
                    })
                    && (!config.live_snapshot || node.endpoint.name == config.source_node)
                    && ready_nodes.contains(&node.endpoint.name)
                    && allowed_nodes
                        .as_ref()
                        .is_none_or(|nodes| nodes.contains(&node.endpoint.name))
            })
            .collect();
        let mut counts = HashMap::new();
        if config.image_version_id.is_some() {
            let slot = self.db().await?;
            for row in slot.as_ref().unwrap().query(
                "SELECT v.node,count(*) FROM remu_cluster_service_member m
                 JOIN remu_cluster_vm v ON v.cluster=m.cluster AND v.id=m.vm_id
                 WHERE m.cluster=$1 AND m.group_name=$2 AND NOT m.draining
                   AND v.desired='running' GROUP BY v.node",
                &[&self.0.name,&config.name],
            ).await? {
                counts.insert(row.get::<_,String>(0), row.get::<_,i64>(1));
            }
        }
        targets.sort_by_key(|node| {
            let available = node.status(&tracked).available;
            (counts.get(&node.endpoint.name).copied().unwrap_or(0),
                std::cmp::Reverse((available.cpus, available.memory_mib, available.disk_bytes)))
        });
        let source = if let Some(source) = original {
            source
        } else {
            let id = config.image_version_id.as_deref().context("service group source node is unavailable")?;
            let version = routes::image_versions::source(self,id).await.map_err(|e|anyhow::anyhow!(e.1))?;
            let mut fallback = None;
            for node in &targets {
                if self.verified_replica(&node.endpoint,&version.artifact).await.is_ok() {
                    fallback = Some(*node);
                    break;
                }
            }
            fallback.context("no verified image replica is available")?
        };
        if let Some(id) = &config.image_version_id
            && let Some(peer) = targets.iter().find(|node|node.endpoint.name != source.endpoint.name) {
            let version = routes::image_versions::source(self,id).await.map_err(|e|anyhow::anyhow!(e.1))?;
            // Stage a second copy even for a single-replica service. A failed
            // transfer should not prevent placement on the original host.
            if let Err(error) = self.transfer_artifact(&source.endpoint,&peer.endpoint,version.artifact).await {
                eprintln!("cluster image replica {}: {error:#}",peer.endpoint.name);
            }
        }
        let mut last_error = None;
        for target in targets {
            match self
                .launch_group_member(config, index, &source.endpoint, &target.endpoint)
                .await
            {
                Ok(()) => {
                    let slot = self.db().await?;
                    slot.as_ref()
                        .unwrap()
                        .execute(
                            "UPDATE remu_cluster_service_group SET last_scale_at=clock_timestamp()
                         WHERE cluster=$1 AND name=$2",
                            &[&self.0.name, &config.name],
                        )
                        .await?;
                    return Ok(true);
                }
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error
            .unwrap_or_else(|| anyhow::anyhow!("no ready node can host the service group")))
    }

    async fn refresh_group_readiness(&self, config: &ServiceGroupConfig) -> Result<()> {
        let rows = {
            let slot = self.db().await?;
            slot.as_ref()
                .unwrap()
                .query(
                    "SELECT m.vm_id,vm.node,vm.guest->>'state',m.ready,m.draining,
                            vm.observed AND vm.desired='running' AND vm.guest#>>'{lan,name}'=$3,
                            r.config
                FROM remu_cluster_service_member m
                JOIN remu_cluster_vm vm ON vm.cluster=m.cluster AND vm.id=m.vm_id
                LEFT JOIN remu_cluster_service_revision r
                  ON r.cluster=m.cluster AND r.group_name=m.group_name AND r.revision=m.revision
                WHERE m.cluster=$1 AND m.group_name=$2",
                    &[&self.0.name, &config.name, &config.lan],
                )
                .await?
        };
        let (nodes, _) = self.inventory().await?;
        for row in rows {
            let id: String = row.get(0);
            let node: String = row.get(1);
            let state: String = row.get(2);
            let previous: bool = row.get(3);
            if config.image_version_id.is_some() && !nodes.iter().any(|entry| entry.fresh && entry.endpoint.name==node)
                && !row.get::<_,bool>(4) && !matches!(state.as_str(), "stopped" | "failed") {
                self.retire_unreachable(config, &id).await?;
                continue;
            }
            if config.vm_ids.is_none() && matches!(state.as_str(), "stopped" | "failed") {
                if state == "failed" || !row.get::<_,bool>(4) {
                    self.pause_failed_rollout(&config.name, &id).await?;
                }
                self.cleanup_group_member(&config.name, &id).await?;
                let slot = self.db().await?;
                slot.as_ref()
                    .unwrap()
                    .execute(
                        "DELETE FROM remu_cluster_service_member
                    WHERE cluster=$1 AND group_name=$2 AND vm_id=$3",
                        &[&self.0.name, &config.name, &id],
                    )
                    .await?;
                continue;
            }
            let eligible = config.vm_ids.is_none() || row.get::<_, Option<bool>>(5) == Some(true);
            let mut probe = None;
            let ready = if eligible && state == "running" && !row.get::<_, bool>(4) {
                if let Some(endpoint) = nodes
                    .iter()
                    .find(|entry| entry.fresh && entry.endpoint.name == node)
                    .map(|entry| entry.endpoint.clone())
                {
                    let revision: Option<ServiceGroupConfig> = row.get::<_,Option<Value>>(6)
                        .map(serde_json::from_value).transpose()?;
                    let settings = revision.as_ref().unwrap_or(config);
                    probe = self.probe_status(settings, &endpoint, &id).await?;
                    probe == Some(true)
                } else {
                    false
                }
            } else {
                false
            };
            if ready != previous {
                self.set_member_ready(config, &id, ready).await?;
            }
            if config.vm_ids.is_none() && !config.live_snapshot && config.snapshot_id.is_empty()
                && config.source_vm_id.is_none()
                && config.readiness.as_ref().is_some_and(|p| p.kind == "http_get")
                && !ready && let Some(false) = probe {
                self.record_unresponsive(config, &id).await?;
            }
        }
        Ok(())
    }

    async fn retire_unreachable(&self, config: &ServiceGroupConfig, id: &str) -> Result<()> {
        let slot = self.db().await?;
        let changed = slot.as_ref().unwrap().execute(
            "WITH retired AS (
                UPDATE remu_cluster_service_member m SET ready=false,draining=true,
                    drain_started_at=clock_timestamp(),replacement_reason='node_unavailable'
                FROM remu_cluster_vm v,remu_cluster_service_group g,remu_cluster_node n
                WHERE m.cluster=$1 AND m.group_name=$2 AND m.vm_id=$3 AND m.managed AND NOT m.draining
                  AND v.cluster=m.cluster AND v.id=m.vm_id AND v.desired='running'
                  AND n.cluster=v.cluster AND n.name=v.node
                  AND n.observed_at<clock_timestamp()-interval '15 seconds'
                  AND g.cluster=m.cluster AND g.name=m.group_name AND g.rollout_id IS NULL
                  AND g.config=$4 AND NOT g.deleting RETURNING m.cluster,m.vm_id
             ) UPDATE remu_cluster_vm v SET desired='stopped',next_attempt=clock_timestamp()
               FROM retired WHERE v.cluster=retired.cluster AND v.id=retired.vm_id",
            &[&self.0.name,&config.name,&id,&serde_json::to_value(config)?],
        ).await?;
        if changed != 0 {
            slot.as_ref().unwrap().query("SELECT pg_notify('remu_ingress',$1)", &[&self.0.name]).await?;
            self.0.dispatch_wake.notify_one();
        }
        Ok(())
    }

    async fn record_unresponsive(&self, config: &ServiceGroupConfig, id: &str) -> Result<()> {
        let slot = self.db().await?;
        let changed = slot.as_ref().unwrap().execute(
            "WITH failed AS (
                UPDATE remu_cluster_service_member m SET
                  unready_since=COALESCE(m.unready_since,clock_timestamp()),
                  probe_failures=m.probe_failures+1,
                  replacement_reason=CASE
                    WHEN m.ever_ready AND m.probe_failures>=2 AND
                        m.unready_since<=clock_timestamp()-interval '30 seconds' THEN 'unresponsive'
                    WHEN NOT m.ever_ready AND m.probe_failures>=2 AND
                        m.unready_since<=clock_timestamp()-interval '120 seconds' THEN 'startup_timeout'
                    ELSE NULL END
                FROM remu_cluster_service_group g,remu_cluster_vm v,remu_cluster_node n
                WHERE m.cluster=$1 AND m.group_name=$2 AND m.vm_id=$3 AND m.managed
                  AND NOT m.ready AND NOT m.draining AND m.replacement_reason IS NULL
                  AND g.cluster=m.cluster AND g.name=m.group_name AND NOT g.deleting
                  AND g.rollout_id IS NULL AND g.config=$4
                  AND v.cluster=m.cluster AND v.id=m.vm_id AND v.observed AND v.desired='running'
                  AND v.guest->>'state'='running' AND v.instance=n.sample->>'instance'
                  AND n.cluster=v.cluster AND n.name=v.node
                  AND n.observed_at>clock_timestamp()-interval '15 seconds'
                RETURNING m.cluster,m.vm_id,m.replacement_reason
             ) UPDATE remu_cluster_vm v SET desired='stopped',next_attempt=clock_timestamp()
               FROM failed WHERE v.cluster=failed.cluster AND v.id=failed.vm_id
                 AND failed.replacement_reason IS NOT NULL",
            &[&self.0.name,&config.name,&id,&serde_json::to_value(config)?],
        ).await?;
        if changed != 0 {
            self.0.dispatch_wake.notify_one();
        }
        Ok(())
    }

    pub(super) async fn set_member_ready(
        &self,
        config: &ServiceGroupConfig,
        id: &str,
        ready: bool,
    ) -> Result<()> {
        let slot = self.db().await?;
        slot.as_ref().unwrap().query(
            "WITH changed AS (
                UPDATE remu_cluster_service_member m SET ready=$4,ever_ready=m.ever_ready OR $4,
                    unready_since=CASE WHEN $4 THEN NULL ELSE m.unready_since END,
                    probe_failures=CASE WHEN $4 THEN 0 ELSE m.probe_failures END
                FROM remu_cluster_service_group g, remu_cluster_vm v
                WHERE m.cluster=$1 AND m.group_name=$2 AND m.vm_id=$3 AND m.ready<>$4
                  AND g.cluster=m.cluster AND g.name=m.group_name AND g.config=$5
                  AND v.cluster=m.cluster AND v.id=m.vm_id
                  AND (NOT $4 OR (NOT m.draining AND NOT g.deleting AND v.observed
                    AND v.desired='running' AND v.guest->>'state'='running'
                    AND v.guest#>>'{lan,name}'=$6))
                RETURNING m.cluster
             ) SELECT pg_notify('remu_ingress',cluster) FROM changed",
            &[&self.0.name, &config.name, &id, &ready, &serde_json::to_value(config)?, &config.lan],
        ).await?;
        Ok(())
    }

    pub(super) async fn watch_service_start(&self, endpoint: Endpoint, id: String) -> Result<()> {
        let row = {
            let slot = self.db().await?;
            slot.as_ref().unwrap().query_opt(
                "SELECT g.config FROM remu_cluster_service_member m
                 JOIN remu_cluster_service_group g ON g.cluster=m.cluster AND g.name=m.group_name
                 WHERE m.cluster=$1 AND m.vm_id=$2 AND m.managed AND NOT m.ready AND NOT m.draining
                   AND NOT g.deleting AND (g.snapshot_phase IS NULL OR g.snapshot_phase='ready')
                   AND g.rollout_id IS NULL
                   AND NOT COALESCE((g.config->>'live_snapshot')::boolean,false)",
                &[&self.0.name, &id],
            ).await?
        };
        let Some(row) = row else { return Ok(()) };
        let config: ServiceGroupConfig = serde_json::from_value(row.get(0))?;
        let controller = self.clone();
        tokio::spawn(async move {
            let start = controller.probe_service_start(&config, &endpoint, &id);
            if let Ok(Err(error)) = tokio::time::timeout(Duration::from_secs(4), start).await {
                eprintln!("cluster service startup {id}: {error:#}");
            }
        });
        Ok(())
    }

    async fn probe_service_start(
        &self,
        config: &ServiceGroupConfig,
        endpoint: &Endpoint,
        id: &str,
    ) -> Result<()> {
        // A node may accept the start before its guest opens the port.
        // Retry only during startup. Slow boots use regular reconciliation.
        let mut delay = Duration::from_millis(50);
        while !self.group_probe(config, endpoint, id).await? {
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_millis(250));
        }
        // Use the normal sample ordering and instance checks before publishing
        // the new backend. A probe alone cannot establish VM ownership.
        let started = {
            let slot = self.db().await?;
            slot.as_ref().unwrap().query_one(
                "SELECT (extract(epoch FROM clock_timestamp())*1000)::bigint", &[],
            ).await?.get(0)
        };
        let sample = self.sample(endpoint.clone()).await?;
        self.record_sample(endpoint, &sample, started).await?;
        self.set_member_ready(config, id, true).await
    }

    async fn launch_group_member(
        &self,
        config: &ServiceGroupConfig,
        index: i64,
        source: &Endpoint,
        target: &Endpoint,
    ) -> Result<()> {
        let (snapshot, captured_boot) = if config.live_snapshot || config.source_vm_id.is_some() {
            let slot = self.db().await?;
            let row = slot.as_ref().unwrap().query_opt(
                "SELECT automatic_snapshot_id,automatic_snapshot_boot FROM remu_cluster_service_group WHERE cluster=$1 AND name=$2 AND snapshot_phase='ready'",
                &[&self.0.name,&config.name],
            ).await?;
            if let Some(row) = row {
                (
                    row.get::<_, Option<String>>(0),
                    row.get::<_, Option<Value>>(1)
                        .map(serde_json::from_value)
                        .transpose()?,
                )
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };
        let mut image_version = None;
        let boot = if let Some(id) = config.image_version_id.as_deref() {
            let version = routes::image_versions::source(self, id).await.map_err(|e| anyhow::anyhow!(e.1))?;
            let mut boot = config.boot.clone().context("missing image boot settings")?;
            ensure!(version.node == config.source_node && version.raw_path == boot.disk, "image source changed");
            image_version = Some(version.version);
            let artifact = if version.node == source.name {
                version.artifact
            } else {
                self.verified_replica(source,&version.artifact).await?
            };
            boot.disk = self.transfer_artifact(source,target,artifact).await?.path;
            boot
        } else if config.live_snapshot && let Some(boot) = captured_boot {
            boot
        } else {
            self.prepare_group_boot(
                &config.name,
                source,
                target,
                snapshot.as_deref().or_else(|| (!config.snapshot_id.is_empty()).then_some(config.snapshot_id.as_str())),
                captured_boot.or_else(|| config.boot.clone()),
            )
            .await?
        };
        if config.live_snapshot {
            ensure!(
                source.name == target.name
                    && crate::boot::can_snapshot(&boot)
                    && !boot.dxg_proxy
                    && boot.gpu_devices.is_empty()
                    && !boot.fast_boot,
                "live snapshot groups require an ordinary snapshot-compatible VM on the source node"
            );
        }
        ensure!(
            config.autoscale.memory_target_percent == 0 || boot.memory_stats,
            "memory autoscaling requires a snapshot with memory_stats enabled"
        );
        let inspected = self
            .node_request(
                target.clone(),
                Method::POST,
                "/v1/node/inspect".into(),
                Bytes::from(serde_json::to_vec(&boot)?),
                None,
            )
            .await?;
        ensure!(
            inspected.status.is_success(),
            "target rejected copied boot files: {}",
            String::from_utf8_lossy(&inspected.body)
        );
        let demand: DiskDemand = serde_json::from_slice(&inspected.body)?;
        let request = Request {
            name: format!("{}-{index}", config.name),
            vm_type: if image_version.is_some() { crate::api::VmType::Container } else { crate::api::VmType::Vm },
            image_version,
            boot: Some(boot.clone()),
            network: "lan".into(),
            lan: config.lan.clone(),
            template_disk: !boot.disk.is_empty(),
            service_snapshot_clone: config.live_snapshot && snapshot.is_some(),
            snapshot_id: if config.live_snapshot { snapshot.unwrap_or_default() } else { String::new() },
            exit_on_reboot: true,
            ..Request::default()
        };
        let key = format!("group-{}-{index}", config.name);
        // Use the latest node instance so a restart cannot accept a stale reservation.
        let instance = self
            .inventory()
            .await?
            .0
            .into_iter()
            .find(|node| node.endpoint.name == target.name)
            .and_then(|node| node.sample.map(|sample| sample.instance))
            .context("target node resource sample is unavailable")?;
        let candidates = vec![(target.name.clone(), instance, demand)];
        match self
            .reserve(
                request,
                &candidates,
                Some(&key),
                Some(&target.name),
                Some((&config.name, index)),
                None,
                None,
            )
            .await?
        {
            Reservation::Guest(_) => {}
            Reservation::Unavailable => {
                bail!("target has insufficient resources or LAN is not ready")
            }
            Reservation::KeyConflict => bail!("service member reservation key conflicts"),
            Reservation::InvalidNetwork(error)
            | Reservation::NetworkUnavailable(error)
            | Reservation::DiskInUse(error) => {
                bail!("{error}")
            }
            Reservation::AccessDenied(error) => bail!("{}", error.1),
        }
        Ok(())
    }

    /// A live group admits exactly one cold VM. Its health check gates the
    /// capture, and the same VM ID and lease are restarted from the capture.
    /// All transitions are persisted so a controller restart can resume them.
    async fn reconcile_live_bootstrap(
        &self,
        config: &ServiceGroupConfig,
        index: i64,
    ) -> Result<Option<bool>> {
        let (phase, snapshot_id, member) = {
            let slot = self.db().await?;
            let client = slot.as_ref().unwrap();
            let row = client.query_one(
                "SELECT snapshot_phase,automatic_snapshot_id FROM remu_cluster_service_group WHERE cluster=$1 AND name=$2",
                &[&self.0.name,&config.name],
            ).await?;
            let phase = row
                .get::<_, Option<String>>(0)
                .unwrap_or_else(|| "warming".into());
            if phase == "ready" {
                return Ok(None);
            }
            let member = if let Some(id) = &config.source_vm_id {
                client.query_opt("SELECT guest,request,observed,node FROM remu_cluster_vm WHERE cluster=$1 AND id=$2",
                    &[&self.0.name, id]).await?
            } else {
                client.query_opt(
                    "SELECT v.guest,v.request,v.observed,v.node FROM remu_cluster_service_member m JOIN remu_cluster_vm v ON v.cluster=m.cluster AND v.id=m.vm_id WHERE m.cluster=$1 AND m.group_name=$2 ORDER BY m.member_index LIMIT 1",
                    &[&self.0.name,&config.name],
                ).await?
            };
            (phase, row.get::<_, Option<String>>(1), member)
        };
        let (nodes, _) = self.inventory().await?;
        let source = nodes
            .iter()
            .find(|n| n.endpoint.name == config.source_node && n.ready_for_vms())
            .context("live snapshot source node unavailable")?;
        let endpoint = &source.endpoint;
        let Some(member) = member else {
            ensure!(config.source_vm_id.is_none(), "service group source VM is missing");
            ensure!(
                snapshot_id.is_none(),
                "live snapshot bootstrap member is missing"
            );
            self.launch_group_member(config, index, endpoint, endpoint)
                .await?;
            return Ok(Some(true));
        };
        let guest: Guest = serde_json::from_value(member.get(0))?;
        let request: Request = serde_json::from_value(member.get(1))?;
        let observed: bool = member.get(2);
        ensure!(
            member.get::<_, String>(3) == endpoint.name,
            "live group bootstrap moved to a different node"
        );
        if phase == "warming" {
            if config.source_vm_id.is_some() {
                ensure!(observed && matches!(guest.state, State::Running | State::Stopped), "source VM is not ready");
                validate_source_vm(config, &guest, &request)?;
                let boot = request.boot.as_ref().context("missing source boot configuration")?;
                if guest.state == State::Stopped || boot.disk.is_empty() {
                    let Some(_guard) = routes::access::operations::try_lock(self, "vm", &guest.id).await? else {
                        return Ok(Some(false));
                    };
                    // Verify the source after acquiring the operation lock. Never copy a disk
                    // that was attached to a running VM after the initial inventory read.
                    let slot = self.db().await?;
                    let unchanged = slot.as_ref().unwrap().query_opt(
                        "SELECT 1 FROM remu_cluster_vm WHERE cluster=$1 AND id=$2 AND request=$3
                         AND observed AND (guest->>'state'='stopped' OR $4)",
                        &[&self.0.name, &guest.id, &serde_json::to_value(&request)?, &boot.disk.is_empty()],
                    ).await?.is_some();
                    drop(slot);
                    ensure!(unchanged, "source VM changed during template preparation");
                    let template = self.prepare_group_boot(&config.name, endpoint, endpoint, None, Some(boot.clone())).await?;
                    let slot = self.db().await?;
                    slot.as_ref().unwrap().execute(
                        "UPDATE remu_cluster_service_group SET automatic_snapshot_boot=$3,snapshot_phase='ready'
                         WHERE cluster=$1 AND name=$2 AND NOT deleting AND snapshot_phase='warming'",
                        &[&self.0.name,&config.name,&serde_json::to_value(template)?],
                    ).await?;
                    return Ok(Some(false));
                }
            } else if observed && guest.state.finished() {
                self.cleanup_group_member(&config.name, &guest.id).await?;
                return Ok(Some(false));
            }
            if guest.state != State::Running
                || (config.source_vm_id.is_none() && !self.group_probe(config, endpoint, &guest.id).await?)
            {
                return Ok(Some(false));
            }
            ensure!(
                guest.can_snapshot && !guest.dxg_proxy && guest.gpu_devices.is_empty(),
                "warm VM cannot be captured for a live service group"
            );
            let id = format!("snap-{}", crate::api::random_id()?);
            self.reserve_live_snapshot(config, &guest, &request, &id)
                .await?;
            return Ok(Some(false));
        }
        let id = snapshot_id.context("live snapshot ID missing")?;
        if phase == "capturing" {
            let reply = self
                .node_request(
                    endpoint.clone(),
                    Method::GET,
                    "/v1/node/snapshots".into(),
                    Bytes::new(),
                    None,
                )
                .await?;
            ensure!(reply.status.is_success(), "cannot query warm snapshot");
            let snapshots: Vec<crate::api::Snapshot> = serde_json::from_slice(&reply.body)?;
            let snapshot = snapshots.into_iter().find(|snapshot| snapshot.id == id);
            let snapshot = if let Some(snapshot) = snapshot {
                snapshot
            } else {
                if observed && guest.state.finished() {
                    self.remove_live_snapshot(config, &id, &guest.id, endpoint)
                        .await?;
                    return Ok(Some(false));
                }
                let reply = self
                    .node_request(
                        endpoint.clone(),
                        Method::POST,
                        format!("/v1/vms/{}/snapshots", guest.id),
                        Bytes::from(serde_json::to_vec(
                            &serde_json::json!({"type":"full","id":id}),
                        )?),
                        None,
                    )
                    .await?;
                ensure!(
                    reply.status.is_success(),
                    "automatic snapshot capture rejected: {}",
                    String::from_utf8_lossy(&reply.body)
                );
                serde_json::from_slice(&reply.body)?
            };
            match snapshot.state {
                crate::api::SnapshotState::Saving => return Ok(Some(false)),
                crate::api::SnapshotState::Failed => {
                    self.remove_live_snapshot(config, &id, &guest.id, endpoint)
                        .await?;
                    bail!("automatic snapshot failed: {}", snapshot.error);
                }
                crate::api::SnapshotState::Complete => {
                    let mut slot = self.db().await?;
                    let tx = slot.as_mut().unwrap().transaction().await?;
                    self.lock(&tx).await?;
                    tx.execute("UPDATE remu_access_resource SET pending=false,disk_bytes=$3 WHERE cluster=$1 AND kind='snapshot' AND resource_key=$2", &[&self.0.name,&id,&i64::try_from(snapshot.stored_bytes)?]).await?;
                    if config.source_vm_id.is_some() {
                        tx.execute("UPDATE remu_cluster_service_group SET snapshot_phase='ready' WHERE cluster=$1 AND name=$2 AND automatic_snapshot_id=$3", &[&self.0.name,&config.name,&id]).await?;
                        tx.commit().await?;
                        return Ok(Some(false));
                    }
                    tx.execute("UPDATE remu_cluster_vm SET desired='stopped',next_attempt=clock_timestamp() WHERE cluster=$1 AND id=$2", &[&self.0.name,&guest.id]).await?;
                    tx.execute("UPDATE remu_cluster_service_group SET snapshot_phase='stopping' WHERE cluster=$1 AND name=$2", &[&self.0.name,&config.name]).await?;
                    tx.commit().await?;
                    self.0.dispatch_wake.notify_one();
                    return Ok(Some(false));
                }
            }
        }
        if phase == "stopping" || (phase == "restoring" && observed && guest.state.finished()) {
            if !observed || !guest.state.finished() {
                return Ok(Some(false));
            }
            let Some(_operation) =
                routes::access::operations::try_lock(self, "vm", &guest.id).await?
            else {
                return Ok(Some(false));
            };
            let mut restored = request;
            restored.snapshot_id = id.clone();
            restored.service_snapshot_clone = true;
            restored.template_disk = true;
            let mut starting = guest;
            starting.state = State::Starting;
            starting.snapshot_base = id;
            starting.error.clear();
            starting.host_memory_resident_bytes = None;
            starting.cow_ram_private_bytes = None;
            starting.cow_ram_pss_bytes = None;
            let mut slot = self.db().await?;
            let tx = slot.as_mut().unwrap().transaction().await?;
            self.lock(&tx).await?;
            let changed = tx.execute("UPDATE remu_cluster_service_group SET snapshot_phase='restoring' WHERE cluster=$1 AND name=$2 AND NOT deleting", &[&self.0.name,&config.name]).await?;
            if changed == 0 {
                return Ok(Some(false));
            }
            let lease = restored
                .cluster_leases
                .first()
                .context("warm VM LAN reservation missing")?;
            let reserved = tx.execute("UPDATE remu_cluster_network_lease SET state='reserved' WHERE cluster=$1 AND vm_id=$2 AND nic_index=0 AND network=$3 AND address=$4::text::inet", &[&self.0.name,&starting.id,&lease.name,&lease.address.to_string()]).await?;
            ensure!(
                reserved == 1,
                "warm VM's original LAN address is no longer reserved"
            );
            tx.execute("UPDATE remu_cluster_vm SET request=$3,guest=$4,desired='running',observed=false,restart_cleanup=true,sample_after=clock_timestamp(),next_attempt=clock_timestamp(),instance=$5 WHERE cluster=$1 AND id=$2", &[&self.0.name,&starting.id,&serde_json::to_value(restored)?,&serde_json::to_value(&starting)?,&source.sample.as_ref().context("source sample unavailable")?.instance]).await?;
            tx.commit().await?;
            self.0.dispatch_wake.notify_one();
            return Ok(Some(false));
        }
        ensure!(phase == "restoring", "unknown live snapshot phase: {phase}");
        if guest.state == State::Running && self.group_probe(config, endpoint, &guest.id).await? {
            let mut slot = self.db().await?;
            let tx = slot.as_mut().unwrap().transaction().await?;
            tx.execute("UPDATE remu_cluster_service_member SET ready=true WHERE cluster=$1 AND group_name=$2 AND vm_id=$3", &[&self.0.name,&config.name,&guest.id]).await?;
            tx.execute("UPDATE remu_cluster_service_group SET snapshot_phase='ready' WHERE cluster=$1 AND name=$2", &[&self.0.name,&config.name]).await?;
            tx.commit().await?;
        }
        Ok(Some(false))
    }

    async fn group_probe(
        &self,
        config: &ServiceGroupConfig,
        endpoint: &Endpoint,
        vm: &str,
    ) -> Result<bool> {
        Ok(self.probe_status(config,endpoint,vm).await? == Some(true))
    }

    async fn probe_status(
        &self, config: &ServiceGroupConfig, endpoint: &Endpoint, vm: &str,
    ) -> Result<Option<bool>> {
        let port = config
            .readiness
            .as_ref()
            .map_or(config.guest_port, |probe| probe.port);
        let path = config
            .readiness
            .as_ref()
            .filter(|probe| probe.kind == "http_get")
            .map_or("", |probe| probe.path.as_str());
        let body = if path.is_empty() {
            serde_json::json!({"port":port})
        } else {
            serde_json::json!({"port":port,"path":path})
        };
        Ok(self
            .node_request(
                endpoint.clone(),
                Method::POST,
                format!("/v1/node/vms/{vm}/tcp-probe"),
                Bytes::from(serde_json::to_vec(&body)?),
                None,
            )
            .await
            .ok().and_then(|reply| match reply.status {
                StatusCode::OK => Some(true),
                StatusCode::CONFLICT => Some(false),
                _ => None,
            }))
    }

    async fn reserve_live_snapshot(
        &self,
        config: &ServiceGroupConfig,
        guest: &Guest,
        request: &Request,
        id: &str,
    ) -> Result<()> {
        use routes::access;
        let mut slot = self.db().await?;
        let tx = slot.as_mut().unwrap().transaction().await?;
        self.lock(&tx).await?;
        let lease = request
            .cluster_leases
            .first()
            .context("warm VM LAN reservation missing")?;
        ensure!(tx.query_opt("SELECT 1 FROM remu_cluster_network_lease WHERE cluster=$1 AND vm_id=$2 AND nic_index=0 AND network=$3 AND address=$4::text::inet", &[&self.0.name,&guest.id,&lease.name,&lease.address.to_string()]).await?.is_some(), "warm VM stopped before snapshot reservation");
        if let Some(parent) = access::resource(&tx, &self.0.name, "vm", &guest.id).await? {
            let total = guest
                .disk_bytes
                .unwrap_or(0)
                .saturating_add(u64::from(guest.memory_mib.unwrap_or(0)) << 20);
            let bytes = total.saturating_add(total / 64).saturating_add(64 << 20);
            let resource = access::Resource {
                kind: "snapshot".into(),
                key: id.into(),
                group: parent.group,
                owner: parent.owner,
                visibility: parent.visibility,
                public_use: false,
                name: id.into(),
                description: String::new(),
                node: Some(config.source_node.clone()),
                reference: Some(guest.id.clone()),
                pending: true,
                amount: access::Amount {
                    disk_bytes: i64::try_from(bytes)?,
                    ..Default::default()
                },
            };
            access::reserve_resource(&tx, &self.0.name, &resource)
                .await
                .map_err(|e| anyhow::anyhow!(e.1))?;
        }
        let changed = tx.execute("UPDATE remu_cluster_service_group SET automatic_snapshot_id=$3,automatic_snapshot_vm=$4,automatic_snapshot_boot=$5,snapshot_phase='capturing' WHERE cluster=$1 AND name=$2 AND NOT deleting AND automatic_snapshot_id IS NULL", &[&self.0.name,&config.name,&id,&guest.id,&serde_json::to_value(request.boot.as_ref().context("warm VM boot configuration missing")?)?]).await?;
        ensure!(
            changed == 1,
            "service group changed during snapshot reservation"
        );
        tx.commit().await?;
        Ok(())
    }

    async fn remove_live_snapshot(
        &self,
        config: &ServiceGroupConfig,
        id: &str,
        vm: &str,
        endpoint: &Endpoint,
    ) -> Result<()> {
        let reply = self
            .node_request(
                endpoint.clone(),
                Method::DELETE,
                format!("/v1/node/snapshots/{id}"),
                Bytes::new(),
                None,
            )
            .await?;
        if reply.status == StatusCode::CONFLICT && config.source_vm_id.is_some() {
            // The source VM may still use this snapshot as its incremental base.
            // Keep its ordinary snapshot record and release the group's reference.
            let slot = self.db().await?;
            slot.as_ref().unwrap().execute("UPDATE remu_access_resource SET pending=false
                WHERE cluster=$1 AND kind='snapshot' AND resource_key=$2", &[&self.0.name,&id]).await?;
            return Ok(());
        }
        ensure!(
            matches!(reply.status, StatusCode::NO_CONTENT | StatusCode::NOT_FOUND),
            "automatic snapshot deletion failed: {}",
            String::from_utf8_lossy(&reply.body)
        );
        routes::access::remove_snapshot_record(self, id, vm)
            .await
            .map_err(|e| anyhow::anyhow!(e.1))?;
        let slot = self.db().await?;
        slot.as_ref().unwrap().execute("UPDATE remu_cluster_service_group SET automatic_snapshot_id=NULL,automatic_snapshot_vm=NULL,automatic_snapshot_boot=NULL,snapshot_phase=NULL WHERE cluster=$1 AND name=$2 AND automatic_snapshot_id=$3", &[&self.0.name,&config.name,&id]).await?;
        Ok(())
    }
}

fn target_replicas(
    policy: &GroupAutoscale,
    active: usize,
    pending: u64,
    recent: u64,
    sessions: u64,
    cpu: &[f64],
    memory: &[f64],
) -> usize {
    let mut desired = usize::from(policy.min).max(usize::from(pending != 0));
    if policy.connections_per_second != 0 {
        let units = recent.div_ceil(10) + sessions;
        desired = desired.max(units.div_ceil(u64::from(policy.connections_per_second)) as usize);
    }
    // Some nodes do not report CPU samples. A zero-minimum group with an
    // enabled connection policy can still establish idleness from traffic.
    let idle = policy.connections_per_second != 0 && desired == 0;
    for (samples, threshold) in [
        (cpu, policy.cpu_target_percent),
        (memory, policy.memory_target_percent),
    ] {
        if threshold == 0 {
            continue;
        }
        if samples.is_empty() {
            if !idle {
                desired = desired.max(active);
            }
            continue;
        }
        let average = samples.iter().sum::<f64>() / samples.len() as f64;
        if average >= f64::from(threshold) {
            desired = desired.max(active + 1);
        } else if average >= f64::from(threshold) * 0.6 {
            desired = desired.max(active);
        }
    }
    desired.min(usize::from(policy.max))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_connections_allow_zero_without_cpu_samples() {
        let mut policy = GroupAutoscale {
            min: 0,
            max: 4,
            connections_per_second: 20,
            cpu_target_percent: 65,
            ..GroupAutoscale::default()
        };
        assert_eq!(target_replicas(&policy, 1, 0, 0, 0, &[], &[]), 0);
        assert_eq!(target_replicas(&policy, 0, 1, 0, 0, &[], &[]), 1);
        assert_eq!(target_replicas(&policy, 1, 0, 1, 0, &[], &[]), 1);
        assert_eq!(target_replicas(&policy, 1, 0, 0, 1, &[], &[]), 1);
        assert_eq!(target_replicas(&policy, 1, 0, 0, 0, &[39.0], &[]), 1);
        assert_eq!(target_replicas(&policy, 1, 0, 0, 0, &[65.0], &[]), 2);
        policy.memory_target_percent = 70;
        assert_eq!(target_replicas(&policy, 1, 0, 0, 0, &[], &[75.0]), 2);
        policy.connections_per_second = 0;
        assert_eq!(target_replicas(&policy, 1, 0, 0, 0, &[], &[]), 1);
        policy.connections_per_second = 20;
        policy.min = 1;
        assert_eq!(target_replicas(&policy, 2, 0, 0, 0, &[], &[]), 2);
    }
}
