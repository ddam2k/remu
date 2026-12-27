use super::*;
use anyhow::{Result, ensure};
use serde_json::Value;
use std::net::SocketAddrV4;

impl Controller {
    pub(super) async fn reconcile_forwards_loop(self) {
        let mut interval = tokio::time::interval(Duration::from_secs(2));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            if let Err(error) = self.reconcile_forwards_once().await {
                eprintln!("cluster network forward reconciliation: {error:#}");
            }
        }
    }

    async fn reconcile_forwards_once(&self) -> Result<()> {
        let rows = {
            let slot = self.db().await?;
            let client = slot.as_ref().unwrap();
            client
                .query(
                    "SELECT config,generation,deleting FROM remu_cluster_forward
                     WHERE cluster=$1 ORDER BY deleting DESC,name",
                    &[&self.0.name],
                )
                .await?
        };
        for row in rows {
            let config: NetworkForwardConfig = serde_json::from_value(row.get(0))?;
            let generation: i64 = row.get(1);
            let deleting: bool = row.get(2);
            if let Err(error) = self.reconcile_forward(&config, generation, deleting).await {
                eprintln!("cluster forward {}: {error:#}", config.name);
            }
        }
        Ok(())
    }

    async fn reconcile_forward(
        &self,
        config: &NetworkForwardConfig,
        generation: i64,
        deleting: bool,
    ) -> Result<()> {
        let lan = if deleting {
            match &config.target {
                ForwardTarget::LanIp { lan, .. } => lan.clone(),
                ForwardTarget::ServiceGroup { name } => {
                    let slot = self.db().await?;
                    let row = slot.as_ref().unwrap().query_opt(
                        "SELECT config->>'lan' FROM remu_cluster_service_group WHERE cluster=$1 AND name=$2",
                        &[&self.0.name,name],
                    ).await?;
                    row.map(|row| row.get(0))
                        .unwrap_or_else(|| "default".into())
                }
            }
        } else {
            self.forward_lan(config).await?
        };
        let targets = if deleting {
            Vec::new()
        } else {
            self.forward_targets(config).await?
        };
        let timeout = if deleting {
            1
        } else {
            self.forward_timeout(config).await?
        };
        // Read all current assignments together. Only the instance is needed
        // from the node sample, even when a node hosts many VMs.
        let nodes = {
            let slot = self.db().await?;
            let client = slot.as_ref().unwrap();
            client
                .execute(
                    "INSERT INTO remu_cluster_node_forward(cluster,node,forward)
                 SELECT n.cluster,n.name,$2 FROM remu_cluster_node n WHERE n.cluster=$1
                 ON CONFLICT DO NOTHING",
                    &[&self.0.name, &config.name],
                )
                .await?;
            client
                .query(
                    "SELECT nf.applied_generation,nf.ready,nf.targets,host(nf.bind_ip),nf.instance,
                        COALESCE(nn.ready AND nn.applied_generation=net.generation
                            AND nn.instance=n.sample->>'instance',false),
                        n.name,n.url,n.token,n.sample->>'instance',
                        COALESCE(host(n.ingress_bind_ip),'0.0.0.0')
                     FROM remu_cluster_node_forward nf
                     JOIN remu_cluster_node n ON n.cluster=nf.cluster AND n.name=nf.node
                     LEFT JOIN remu_cluster_node_network nn ON nn.cluster=nf.cluster
                         AND nn.node=nf.node AND nn.network=$3
                     LEFT JOIN remu_cluster_network net ON net.cluster=nf.cluster AND net.name=$3
                     WHERE nf.cluster=$1 AND nf.forward=$2
                       AND n.observed_at>clock_timestamp()-interval '15 seconds'
                       AND n.sample->>'instance' IS NOT NULL ORDER BY n.name",
                    &[&self.0.name, &config.name, &lan],
                )
                .await?
        };
        let desired_targets = serde_json::to_value(&targets)?;
        for previous in nodes {
            let endpoint = Endpoint {
                name: previous.get(6),
                url: previous.get(7),
                token: previous.get(8),
                underlay_ip: None,
            };
            let instance: String = previous.get(9);
            let bind_ip: Ipv4Addr = previous.get::<_, String>(10).parse()?;
            let applied: i64 = previous.get(0);
            let ready: bool = previous.get(1);
            let old_targets: Value = previous.get(2);
            let old_bind: Option<String> = previous.get(3);
            let old_instance: Option<String> = previous.get(4);
            let network_ready: bool = previous.get(5);
            if deleting {
                if applied >= generation
                    && !ready
                    && old_instance.as_deref() == Some(&instance)
                {
                    continue;
                }
            } else {
                if !network_ready {
                    self.record_forward_apply(
                        config,
                        generation,
                        &endpoint.name,
                        &instance,
                        false,
                        &targets,
                        bind_ip,
                        Some("target LAN is not applied on this node"),
                    )
                    .await?;
                    continue;
                }
                if applied == generation
                    && ready
                    && old_instance.as_deref() == Some(&instance)
                    && old_targets == desired_targets
                    && old_bind.as_deref() == Some(bind_ip.to_string().as_str())
                {
                    continue;
                }
            }
            // Allocate the request order while the desired generation is still current.
            // A retried request gets a new order, without changing the desired generation.
            let Some(order) = ({
                let slot = self.db().await?;
                slot.as_ref()
                    .unwrap()
                    .query_opt(
                        "SELECT nextval('remu_forward_generation') FROM remu_cluster_forward
                     WHERE cluster=$1 AND name=$2 AND generation=$3 AND deleting=$4 FOR SHARE",
                        &[&self.0.name, &config.name, &generation, &deleting],
                    )
                    .await?
                    .map(|row| row.get::<_, i64>(0))
            }) else {
                return Ok(());
            };
            let (path, body) = if deleting {
                (
                    "/v1/node/network-forwards/delete",
                    serde_json::to_vec(&ForwardDelete {
                        cluster: self.0.name.clone(),
                        name: config.name.clone(),
                        lan: lan.clone(),
                        generation: order,
                    })?,
                )
            } else {
                (
                    "/v1/node/network-forwards/apply",
                    serde_json::to_vec(&ForwardApply {
                        cluster: self.0.name.clone(),
                        name: config.name.clone(),
                        lan: lan.clone(),
                        generation: order,
                        bind_ip,
                        external_port: config.external_port,
                        protocol: config.protocol.clone(),
                        targets: targets.clone(),
                        request_timeout_secs: timeout,
                    })?,
                )
            };
            let result = self
                .node_request(
                    endpoint.clone(),
                    Method::POST,
                    path.into(),
                    Bytes::from(body),
                    None,
                )
                .await;
            let error = match result {
                Ok(reply) if reply.status.is_success() => {
                    match serde_json::from_slice::<ForwardApplied>(&reply.body) {
                        Ok(applied) if applied.generation == order && applied.ready != deleting => {
                            None
                        }
                        _ => Some("invalid node forward response".to_owned()),
                    }
                }
                Ok(reply) => Some(
                    serde_json::from_slice::<Value>(&reply.body)
                        .ok()
                        .and_then(|body| body["error"].as_str().map(str::to_owned))
                        .unwrap_or_else(|| format!("node returned {}", reply.status)),
                ),
                Err(error) => Some(error.to_string()),
            };
            self.record_forward_apply(
                config,
                generation,
                &endpoint.name,
                &instance,
                error.is_none() && !deleting,
                &targets,
                bind_ip,
                error.as_deref(),
            )
            .await?;
        }
        if deleting {
            let mut slot = self.db().await?;
            let tx = slot.as_mut().unwrap().transaction().await?;
            self.lock(&tx).await?;
            let client = &tx;
            let pending: i64 = client
                .query_one(
                    "SELECT count(*) FROM remu_cluster_node_forward
                 WHERE cluster=$1 AND forward=$2 AND (applied_generation<$3 OR ready)",
                    &[&self.0.name, &config.name, &generation],
                )
                .await?
                .get(0);
            if pending == 0 {
                let removed = client
                    .execute(
                        "DELETE FROM remu_cluster_forward WHERE cluster=$1 AND name=$2
                     AND deleting AND generation=$3",
                        &[&self.0.name, &config.name, &generation],
                    )
                    .await?;
                if removed != 0 {
                    super::routes::access::release_resource(
                        client,
                        &self.0.name,
                        "forward",
                        &config.name,
                    )
                    .await?;
                }
                if removed != 0
                    && let ForwardTarget::LanIp { lan, ip, .. } = &config.target
                {
                    client
                        .execute(
                            "DELETE FROM remu_cluster_network_lease l
                         WHERE l.cluster=$1 AND l.network=$2 AND l.address=$3::text::inet
                           AND l.state='held' AND NOT EXISTS (
                            SELECT 1 FROM remu_cluster_forward f
                            WHERE f.cluster=l.cluster AND NOT f.deleting
                              AND f.config->'target'->>'type'='lan_ip'
                              AND f.config->'target'->>'lan'=l.network
                              AND f.config->'target'->>'ip'=host(l.address))",
                            &[&self.0.name, lan, &ip.to_string()],
                        )
                        .await?;
                }
            }
            tx.commit().await?;
        }
        Ok(())
    }

    async fn forward_lan(&self, config: &NetworkForwardConfig) -> Result<String> {
        match &config.target {
            ForwardTarget::LanIp { lan, .. } => Ok(lan.clone()),
            ForwardTarget::ServiceGroup { name } => {
                let slot = self.db().await?;
                let row = slot
                    .as_ref()
                    .unwrap()
                    .query_one(
                        "SELECT config->>'lan' FROM remu_cluster_service_group
                     WHERE cluster=$1 AND name=$2",
                        &[&self.0.name, name],
                    )
                    .await?;
                Ok(row.get(0))
            }
        }
    }

    async fn forward_targets(&self, config: &NetworkForwardConfig) -> Result<Vec<SocketAddrV4>> {
        match &config.target {
            ForwardTarget::LanIp { ip, port, .. } => Ok(vec![SocketAddrV4::new(*ip, *port)]),
            ForwardTarget::ServiceGroup { name } => {
                let slot = self.db().await?;
                let rows = slot.as_ref().unwrap().query(
                    "SELECT vm.guest->'lan'->>'address',g.config->>'guest_port'
                     FROM remu_cluster_service_member m
                     JOIN remu_cluster_service_group g ON g.cluster=m.cluster AND g.name=m.group_name
                     JOIN remu_cluster_vm vm ON vm.cluster=m.cluster AND vm.id=m.vm_id
                     WHERE m.cluster=$1 AND m.group_name=$2 AND m.ready AND NOT m.draining
                       AND vm.guest->>'state'='running' ORDER BY m.member_index",
                    &[&self.0.name,name],
                ).await?;
                let mut targets = Vec::with_capacity(rows.len());
                for row in rows {
                    let ip: Ipv4Addr = row.get::<_, String>(0).parse()?;
                    let port: u16 = row.get::<_, String>(1).parse()?;
                    ensure!(port != 0, "service group guest port is zero");
                    targets.push(SocketAddrV4::new(ip, port));
                }
                Ok(targets)
            }
        }
    }

    async fn forward_timeout(&self, config: &NetworkForwardConfig) -> Result<u32> {
        match &config.target {
            ForwardTarget::LanIp { .. } => Ok(1),
            ForwardTarget::ServiceGroup { name } => {
                let slot = self.db().await?;
                let row = slot.as_ref().unwrap().query_one(
                    "SELECT COALESCE((config->'autoscale'->>'request_timeout_secs')::integer,120)
                     FROM remu_cluster_service_group WHERE cluster=$1 AND name=$2",
                    &[&self.0.name,name],
                ).await?;
                Ok(row.get::<_, i32>(0).max(1) as u32)
            }
        }
    }

    async fn record_forward_apply(
        &self,
        config: &NetworkForwardConfig,
        generation: i64,
        node: &str,
        instance: &str,
        ready: bool,
        targets: &[SocketAddrV4],
        bind_ip: Ipv4Addr,
        error: Option<&str>,
    ) -> Result<()> {
        let slot = self.db().await?;
        slot.as_ref()
            .unwrap()
            .execute(
                "UPDATE remu_cluster_node_forward nf
             SET applied_generation=CASE WHEN $8::text IS NULL THEN $4 ELSE nf.applied_generation END,
                 ready=$5,targets=$6,bind_ip=$7::text::inet,
                 error=$8,instance=$9,updated_at=clock_timestamp()
             FROM remu_cluster_forward f,remu_cluster_node n
             WHERE nf.cluster=$1 AND nf.node=$2 AND nf.forward=$3
               AND f.cluster=nf.cluster AND f.name=nf.forward AND f.generation=$4
               AND n.cluster=nf.cluster AND n.name=nf.node AND n.sample->>'instance'=$9",
                &[
                    &self.0.name,
                    &node,
                    &config.name,
                    &generation,
                    &ready,
                    &serde_json::to_value(targets)?,
                    &bind_ip.to_string(),
                    &error,
                    &instance,
                ],
            )
            .await?;
        Ok(())
    }
}
