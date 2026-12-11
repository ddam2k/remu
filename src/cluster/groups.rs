use super::{db::Reservation, *};
use crate::api::Request;
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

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

    async fn claim_group(&self) -> Result<Option<(ServiceGroupConfig, i64, bool)>> {
        let mut slot = self.db().await?;
        let tx = slot.as_mut().unwrap().transaction().await?;
        let row = tx
            .query_opt(
                "SELECT name,config,next_index,deleting FROM remu_cluster_service_group
            WHERE cluster=$1 AND next_attempt<=clock_timestamp()
            ORDER BY next_attempt,name LIMIT 1 FOR UPDATE SKIP LOCKED",
                &[&self.0.name],
            )
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let name: String = row.get(0);
        let config: ServiceGroupConfig = serde_json::from_value(row.get::<_, Value>(1))?;
        let index: i64 = row.get(2);
        let deleting: bool = row.get(3);
        tx.execute("UPDATE remu_cluster_service_group SET next_attempt=clock_timestamp()+interval '30 minutes'
            WHERE cluster=$1 AND name=$2", &[&self.0.name,&name]).await?;
        tx.commit().await?;
        Ok(Some((config, index + 1, deleting)))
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
        let Some((config, index, deleting)) = self.claim_group().await? else {
            return Ok(());
        };
        let name = config.name.clone();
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
        let mut slot = self.db().await?;
        let tx = slot.as_mut().unwrap().transaction().await?;
        let rows = tx
            .query(
                "SELECT m.vm_id,vm.guest->>'state' FROM remu_cluster_service_member m
            JOIN remu_cluster_vm vm ON vm.cluster=m.cluster AND vm.id=m.vm_id
            WHERE m.cluster=$1 AND m.group_name=$2",
                &[&self.0.name, &name],
            )
            .await?;
        for row in rows {
            let id: String = row.get(0);
            let state: String = row.get(1);
            if state == "stopped" || state == "failed" {
                tx.execute(
                    "DELETE FROM remu_cluster_service_member
                    WHERE cluster=$1 AND group_name=$2 AND vm_id=$3",
                    &[&self.0.name, &name, &id],
                )
                .await?;
            } else {
                tx.execute(
                    "UPDATE remu_cluster_vm
                    SET desired='stopped',next_attempt=clock_timestamp()
                    WHERE cluster=$1 AND id=$2",
                    &[&self.0.name, &id],
                )
                .await?;
            }
        }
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
        let (active, ready_nodes) = {
            let slot = self.db().await?;
            let client = slot.as_ref().unwrap();
            let row = client
                .query_one(
                    "SELECT COUNT(*) FROM remu_cluster_service_member m
                JOIN remu_cluster_vm vm ON vm.cluster=m.cluster AND vm.id=m.vm_id
                WHERE m.cluster=$1 AND m.group_name=$2 AND NOT m.draining
                  AND vm.guest->>'state' NOT IN ('stopped','failed')",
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
            (
                row.get::<_, i64>(0) as usize,
                ready
                    .into_iter()
                    .map(|row| row.get::<_, String>(0))
                    .collect::<Vec<_>>(),
            )
        };
        if active >= usize::from(config.autoscale.min) {
            return Ok(false);
        }
        let (nodes, tracked) = self.inventory().await?;
        let source = nodes
            .iter()
            .find(|node| node.endpoint.name == config.source_node && node.fresh)
            .context("service group source node is unavailable")?;
        let mut targets: Vec<_> = nodes
            .iter()
            .filter(|node| node.fresh && ready_nodes.contains(&node.endpoint.name))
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
                Ok(()) => return Ok(true),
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
                    "SELECT m.vm_id,vm.node,vm.guest->>'state',m.ready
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
            let ready = if state == "running" {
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
            )
            .await?
        {
            Reservation::Guest(_) => {}
            Reservation::Unavailable => {
                bail!("target has insufficient resources or LAN is not ready")
            }
            Reservation::KeyConflict => bail!("service member reservation key conflicts"),
            Reservation::InvalidNetwork(error) | Reservation::NetworkUnavailable(error) => {
                bail!("{error}")
            }
        }
        Ok(())
    }
}
