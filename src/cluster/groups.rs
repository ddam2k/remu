use super::{db::Reservation, *};
use crate::api::{Request, State};
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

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
                "SELECT name,config,next_index,deleting FROM remu_cluster_service_group
            WHERE cluster=$1 AND (next_attempt<=clock_timestamp() OR next_attempt>clock_timestamp()+interval '1 minute')
            ORDER BY next_attempt,name LIMIT 1 FOR UPDATE SKIP LOCKED",
                &[&self.0.name],
            )
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let name: String = row.get(0);
        let Some(guard) =
            routes::access::operations::try_lock(self, "service_reconcile", &name).await?
        else {
            tx.execute("UPDATE remu_cluster_service_group SET next_attempt=clock_timestamp()+interval '5 seconds' WHERE cluster=$1 AND name=$2", &[&self.0.name,&name]).await?;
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

    async fn reconcile_group_once(&self) -> Result<()> {
        let Some((config, index, deleting, _guard)) = self.claim_group().await? else {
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
        let work = if deleting {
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
        let Some(row) = tx.query_opt("SELECT v.node,v.observed,v.guest->>'state' FROM remu_cluster_vm v JOIN remu_cluster_service_member m ON m.cluster=v.cluster AND m.vm_id=v.id WHERE v.cluster=$1 AND v.id=$2 AND m.group_name=$3 FOR UPDATE OF v", &[&self.0.name,&id,&name]).await? else {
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
        self.refresh_group_readiness(config).await?;
        let (members, ready_nodes, forward_names, ingress_load, low_elapsed, scale_elapsed) = {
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
            let ready = client
                .query(
                    "SELECT nn.node FROM remu_cluster_node_network nn
                JOIN remu_cluster_network net ON net.cluster=nn.cluster AND net.name=nn.network
                WHERE nn.cluster=$1 AND nn.network=$2 AND nn.ready
                  AND nn.applied_generation=net.generation",
                    &[&self.0.name, &config.lan],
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
                        COALESCE(extract(epoch FROM clock_timestamp()-last_scale_at),999999)::bigint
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
                ready
                    .into_iter()
                    .map(|row| row.get::<_, String>(0))
                    .collect::<Vec<_>>(),
                forwards
                    .into_iter()
                    .map(|row| row.get::<_, String>(0))
                    .collect::<HashSet<_>>(),
                ingress_load,
                timers.get::<_, i64>(0),
                timers.get::<_, i64>(1),
            )
        };
        let (nodes, tracked) = self.inventory().await?;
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
            }
        }
        let policy = &config.autoscale;
        let mut desired = usize::from(policy.min);
        if pending != 0 {
            desired = desired.max(1);
        }
        if policy.connections_per_second != 0 {
            let sessions: u64 = candidates.iter().map(|(_, count)| u64::from(*count)).sum();
            let units = recent.div_ceil(10) + sessions;
            desired =
                desired.max(units.div_ceil(u64::from(policy.connections_per_second)) as usize);
        }
        for (samples, threshold) in [
            (&cpu, policy.cpu_target_percent),
            (&memory, policy.memory_target_percent),
        ] {
            if threshold != 0 && !samples.is_empty() {
                let average = samples.iter().sum::<f64>() / samples.len() as f64;
                if average >= f64::from(threshold) {
                    desired = desired.max(active + 1);
                } else if average >= f64::from(threshold) * 0.6 {
                    desired = desired.max(active);
                }
            } else if threshold != 0 && active != 0 {
                desired = desired.max(active);
            }
        }
        desired = desired.min(usize::from(policy.max));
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
            if low_elapsed >= i64::from(policy.scale_in_delay_secs)
                && scale_elapsed >= 10
                && let Some((id, _)) = candidates
                    .into_iter()
                    .filter(|(_, count)| *count == 0)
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
        let source = nodes
            .iter()
            .find(|node| node.endpoint.name == config.source_node && node.ready_for_vms())
            .context("service group source node is unavailable")?;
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
                    && ready_nodes.contains(&node.endpoint.name)
                    && allowed_nodes
                        .as_ref()
                        .is_none_or(|nodes| nodes.contains(&node.endpoint.name))
            })
            .collect();
        targets.sort_by_key(|node| {
            let available = node.status(&tracked).available;
            std::cmp::Reverse((available.cpus, available.memory_mib, available.disk_bytes))
        });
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
                    "SELECT m.vm_id,vm.node,vm.guest->>'state',m.ready,m.draining
                FROM remu_cluster_service_member m
                JOIN remu_cluster_vm vm ON vm.cluster=m.cluster AND vm.id=m.vm_id
                WHERE m.cluster=$1 AND m.group_name=$2",
                    &[&self.0.name, &config.name],
                )
                .await?
        };
        let (nodes, _) = self.inventory().await?;
        let port = config
            .readiness
            .as_ref()
            .map_or(config.guest_port, |probe| probe.port);
        for row in rows {
            let id: String = row.get(0);
            let node: String = row.get(1);
            let state: String = row.get(2);
            let previous: bool = row.get(3);
            if state == "stopped" || state == "failed" {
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
            let ready = if state == "running" && !row.get::<_, bool>(4) {
                if let Some(endpoint) = nodes
                    .iter()
                    .find(|entry| entry.fresh && entry.endpoint.name == node)
                    .map(|entry| entry.endpoint.clone())
                {
                    self.node_request(
                        endpoint,
                        Method::POST,
                        format!("/v1/node/vms/{id}/tcp-probe"),
                        Bytes::from(serde_json::to_vec(&serde_json::json!({"port":port}))?),
                        None,
                    )
                    .await
                    .is_ok_and(|reply| reply.status.is_success())
                } else {
                    false
                }
            } else {
                false
            };
            if ready != previous {
                let slot = self.db().await?;
                slot.as_ref()
                    .unwrap()
                    .execute(
                        "UPDATE remu_cluster_service_member
                    SET ready=$4 WHERE cluster=$1 AND group_name=$2 AND vm_id=$3",
                        &[&self.0.name, &config.name, &id, &ready],
                    )
                    .await?;
            }
        }
        Ok(())
    }

    async fn launch_group_member(
        &self,
        config: &ServiceGroupConfig,
        index: i64,
        source: &Endpoint,
        target: &Endpoint,
    ) -> Result<()> {
        let boot = self
            .prepare_group_boot(
                source,
                target,
                (!config.snapshot_id.is_empty()).then_some(config.snapshot_id.as_str()),
                config.boot.clone(),
            )
            .await?;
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
            boot: Some(boot.clone()),
            network: "lan".into(),
            lan: config.lan.clone(),
            template_disk: !boot.disk.is_empty(),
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
}
