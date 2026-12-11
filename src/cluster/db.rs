use super::*;
use crate::api::{self, Request, State};
use serde_json::Value;
use tokio::sync::MutexGuard;
use tokio_postgres::{NoTls, Row, Transaction};

const FRESH: &str = "observed_at > clock_timestamp() - interval '15 seconds'";

pub(super) struct StoredNode {
    pub endpoint: Endpoint,
    pub sample: Option<NodeSample>,
    pub fresh: bool,
    pub seen: Option<i64>,
}

pub(super) struct TrackedVm {
    pub guest: Guest,
    pub node: String,
    pub observed: bool,
    pub reserve_bytes: u64,
}

pub(super) enum Reservation {
    Guest(Guest),
    Unavailable,
    KeyConflict,
}

impl StoredNode {
    fn from_row(row: Row) -> Result<Self> {
        Ok(Self {
            endpoint: Endpoint {
                name: row.get(0),
                url: row.get(1),
                token: row.get(2),
            },
            sample: row
                .get::<_, Option<Value>>(3)
                .map(serde_json::from_value)
                .transpose()?,
            fresh: row.get::<_, Option<bool>>(4).unwrap_or(false),
            seen: row.get(5),
        })
    }

    pub fn status(&self, tracked: &[TrackedVm]) -> NodeStatus {
        let mut total = Resources::default();
        let mut active = 0;
        let mut allocated = Resources::default();
        let mut pending_memory = 0u64;
        let mut disk_reserve = 0u64;
        let mut available = Resources::default();
        if let Some(sample) = &self.sample {
            total = sample.total;
            for guest in sample.guests.iter().filter(|g| !g.state.finished()) {
                allocated = allocated.add(allocation(guest));
                active += 1;
            }
            for vm in tracked
                .iter()
                .filter(|vm| vm.node == self.endpoint.name && !vm.guest.state.finished())
            {
                disk_reserve = disk_reserve.saturating_add(vm.reserve_bytes);
                if !sample.guests.iter().any(|guest| guest.id == vm.guest.id) {
                    let request = allocation(&vm.guest);
                    pending_memory = pending_memory.saturating_add(request.memory_mib);
                    allocated = allocated.add(request);
                    active += 1;
                }
            }
            if self.fresh {
                available = Resources {
                    cpus: total.cpus.saturating_sub(allocated.cpus),
                    memory_mib: total
                        .memory_mib
                        .saturating_sub(allocated.memory_mib)
                        .min(sample.memory_available_mib.saturating_sub(pending_memory)),
                    disk_bytes: sample.disk_free_bytes.saturating_sub(disk_reserve),
                };
            }
        }
        NodeStatus {
            name: self.endpoint.name.clone(),
            url: self.endpoint.url.clone(),
            state: if self.fresh {
                "ready"
            } else if self.seen.is_some() {
                "unreachable"
            } else {
                "pending"
            }
            .into(),
            total,
            allocated,
            available,
            active_vms: active,
            last_seen_unix_ms: self.seen,
        }
    }
}

fn allocation(guest: &Guest) -> Resources {
    Resources {
        cpus: guest.cpus.unwrap_or_default().into(),
        memory_mib: guest.memory_mib.unwrap_or_default().into(),
        disk_bytes: guest.disk_bytes.unwrap_or_default(),
    }
}

impl Controller {
    pub(super) async fn db(&self) -> Result<MutexGuard<'_, Option<Client>>> {
        let mut slot = self.0.client.lock().await;
        if slot.as_ref().is_none_or(Client::is_closed) {
            let (client, connection) =
                tokio::time::timeout(Duration::from_secs(5), self.0.database.connect(NoTls))
                    .await
                    .context("PostgreSQL connection timed out")?
                    .context("connect to PostgreSQL")?;
            tokio::spawn(async move {
                if let Err(error) = connection.await {
                    eprintln!("cluster database connection closed: {error}");
                }
            });
            *slot = Some(client);
        }
        Ok(slot)
    }

    pub(super) async fn init(&self) -> Result<()> {
        let mut client = self.db().await?;
        let tx = client.as_mut().unwrap().transaction().await?;
        tx.query_one("SELECT pg_advisory_xact_lock(72685411916360001)", &[])
            .await?;
        tx.batch_execute(include_str!("schema.sql")).await?;
        tx.execute(
            "INSERT INTO remu_cluster(name) VALUES($1) ON CONFLICT DO NOTHING",
            &[&self.0.name],
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn lock(&self, tx: &Transaction<'_>) -> Result<()> {
        tx.query_one(
            "SELECT name FROM remu_cluster WHERE name=$1 FOR UPDATE",
            &[&self.0.name],
        )
        .await?;
        Ok(())
    }

    pub(super) async fn nodes(
        &self,
        client: &impl tokio_postgres::GenericClient,
    ) -> Result<Vec<StoredNode>> {
        let sql = format!(
            "SELECT name,url,token,sample,{FRESH},(extract(epoch FROM observed_at)*1000)::bigint FROM remu_cluster_node WHERE cluster=$1 ORDER BY name"
        );
        client
            .query(&sql, &[&self.0.name])
            .await?
            .into_iter()
            .map(StoredNode::from_row)
            .collect()
    }

    pub(super) async fn tracked(
        &self,
        client: &impl tokio_postgres::GenericClient,
    ) -> Result<Vec<TrackedVm>> {
        client
            .query(
                "SELECT guest,node,observed,reserve_bytes FROM remu_cluster_vm WHERE cluster=$1",
                &[&self.0.name],
            )
            .await?
            .into_iter()
            .map(|row| {
                Ok(TrackedVm {
                    guest: serde_json::from_value(row.get(0))?,
                    node: row.get(1),
                    observed: row.get(2),
                    reserve_bytes: row.get::<_, i64>(3) as u64,
                })
            })
            .collect()
    }

    pub(super) async fn inventory(&self) -> Result<(Vec<StoredNode>, Vec<TrackedVm>)> {
        let slot = self.db().await?;
        let client = slot.as_ref().unwrap();
        Ok((self.nodes(client).await?, self.tracked(client).await?))
    }

    async fn sample(&self, endpoint: Endpoint) -> Result<NodeSample> {
        let reply = self
            .node_request(
                endpoint,
                Method::GET,
                "/v1/node/resources".into(),
                Bytes::new(),
                None,
            )
            .await?;
        ensure!(reply.status.is_success(), "node returned {}", reply.status);
        Ok(serde_json::from_slice(&reply.body)?)
    }

    pub(super) async fn monitor(self) {
        let mut interval = tokio::time::interval(Duration::from_secs(2));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            if let Err(error) = self.poll_nodes().await {
                eprintln!("cluster node monitoring: {error:#}");
            }
        }
    }

    async fn poll_nodes(&self) -> Result<()> {
        let (nodes, started) = {
            let slot = self.db().await?;
            let client = slot.as_ref().unwrap();
            let row = client
                .query_one(
                    "SELECT (extract(epoch FROM clock_timestamp())*1000)::bigint",
                    &[],
                )
                .await?;
            (self.nodes(client).await?, row.get::<_, i64>(0))
        };
        let mut tasks = tokio::task::JoinSet::new();
        for node in nodes {
            let controller = self.clone();
            tasks.spawn(async move {
                let endpoint = node.endpoint;
                let sample = controller.sample(endpoint.clone()).await.ok()?;
                Some((endpoint, sample))
            });
        }
        while let Some(result) = tasks.join_next().await {
            if let Some((endpoint, sample)) = result? {
                self.record_sample(&endpoint, &sample, started).await?;
            }
        }
        Ok(())
    }

    async fn record_sample(
        &self,
        endpoint: &Endpoint,
        sample: &NodeSample,
        started: i64,
    ) -> Result<()> {
        let mut slot = self.db().await?;
        let tx = slot.as_mut().unwrap().transaction().await?;
        self.lock(&tx).await?;
        let updated = tx.execute(
            "UPDATE remu_cluster_node SET sample=$3,observed_at=to_timestamp($4::bigint / 1000.0)
             WHERE cluster=$1 AND name=$2 AND (observed_at IS NULL OR observed_at <= to_timestamp($4::bigint / 1000.0)) AND url=$5 AND token=$6",
            &[&self.0.name, &endpoint.name, &serde_json::to_value(sample)?, &started, &endpoint.url, &endpoint.token],
        ).await?;
        if updated != 0 {
            for guest in &sample.guests {
                tx.execute(
                    "UPDATE remu_cluster_vm SET guest=$4,observed=true WHERE cluster=$1 AND node=$2 AND id=$3 AND instance=$5",
                    &[&self.0.name, &endpoint.name, &guest.id, &serde_json::to_value(guest)?, &sample.instance],
                ).await?;
            }
            let old = tx.query(
                "SELECT id,guest,observed FROM remu_cluster_vm WHERE cluster=$1 AND node=$2 AND instance<>$3
                 AND guest->>'state' NOT IN ('stopped','failed')",
                &[&self.0.name, &endpoint.name, &sample.instance],
            ).await?;
            for row in old {
                let id: String = row.get(0);
                let mut guest: Guest = serde_json::from_value(row.get(1))?;
                guest.state = if row.get(2) {
                    State::Stopped
                } else {
                    State::Failed
                };
                guest.error = "node daemon restarted".into();
                guest.can_snapshot = false;
                tx.execute(
                    "UPDATE remu_cluster_vm SET guest=$3,observed=true WHERE cluster=$1 AND id=$2",
                    &[&self.0.name, &id, &serde_json::to_value(guest)?],
                )
                .await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn reserve(
        &self,
        request: Request,
        candidates: &[(String, String, DiskDemand)],
        request_key: Option<&str>,
        target: Option<&str>,
    ) -> Result<Reservation> {
        let boot = request.boot.as_ref().context("missing boot settings")?;
        let payload = serde_json::to_value(&request)?;
        let mut slot = self.db().await?;
        let tx = slot.as_mut().unwrap().transaction().await?;
        self.lock(&tx).await?;
        if let Some(key) = request_key
            && let Some(row) = tx.query_opt(
                "SELECT request,requested_node,guest,node FROM remu_cluster_vm WHERE cluster=$1 AND request_key=$2",
                &[&self.0.name, &key],
            ).await?
        {
            if row.get::<_, Value>(0) != payload || row.get::<_, Option<&str>>(1) != target {
                return Ok(Reservation::KeyConflict);
            }
            let mut guest: Guest = serde_json::from_value(row.get(2))?;
            guest.node = Some(row.get(3));
            return Ok(Reservation::Guest(guest));
        }
        let nodes = self.nodes(&tx).await?;
        let tracked = self.tracked(&tx).await?;
        let selected = nodes
            .iter()
            .filter_map(|node| {
                let sample = node.sample.as_ref()?;
                let (_, _, disk) = candidates.iter().find(|(name, instance, _)| {
                    name == &node.endpoint.name && instance == &sample.instance
                })?;
                let available = node.status(&tracked).available;
                if !node.fresh
                    || available.cpus < u64::from(boot.cpus)
                    || available.memory_mib < u64::from(boot.memory_mib)
                    || available.disk_bytes < disk.reserve_bytes
                    || (!request.name.is_empty()
                        && sample
                            .guests
                            .iter()
                            .any(|g| g.name == request.name && !g.state.finished()))
                    || (!request.name.is_empty()
                        && tracked.iter().any(|vm| {
                            vm.node == node.endpoint.name
                                && vm.guest.name == request.name
                                && !vm.guest.state.finished()
                        }))
                {
                    return None;
                }
                Some((node, sample, disk, available))
            })
            .max_by_key(|(_, _, _, available)| {
                (available.cpus, available.memory_mib, available.disk_bytes)
            });
        let Some((node, sample, disk, _)) = selected else {
            return Ok(Reservation::Unavailable);
        };
        let guest = Guest {
            id: format!("vm-{}", api::random_id()?),
            name: request.name.clone(),
            state: State::Starting,
            can_snapshot: false,
            node: Some(node.endpoint.name.clone()),
            unreachable: false,
            cpus: Some(boot.cpus),
            memory_mib: Some(boot.memory_mib),
            disk_bytes: (disk.bytes != 0).then_some(disk.bytes),
            lan: None,
            lans: vec![],
            network_stats: Default::default(),
            reported_pages: 0,
            snapshot_base: String::new(),
            error: String::new(),
        };
        tx.execute(
            "INSERT INTO remu_cluster_vm(cluster,id,node,name,request,guest,reserve_bytes,instance,request_key,requested_node)
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)",
            &[
                &self.0.name,
                &guest.id,
                &node.endpoint.name,
                &guest.name,
                &payload,
                &serde_json::to_value(&guest)?,
                &(disk.reserve_bytes as i64),
                &sample.instance,
                &request_key,
                &target,
            ],
        )
        .await?;
        tx.commit().await?;
        Ok(Reservation::Guest(guest))
    }

    pub(super) async fn dispatch(self) {
        let mut interval = tokio::time::interval(Duration::from_millis(150));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            if let Err(error) = self.dispatch_one().await {
                eprintln!("cluster VM dispatch: {error:#}");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }

    async fn dispatch_one(&self) -> Result<()> {
        let row = {
            let slot = self.db().await?;
            slot.as_ref().unwrap().query_opt(
                "WITH job AS (
                   SELECT vm.id FROM remu_cluster_vm vm JOIN remu_cluster_node n
                     ON n.cluster=vm.cluster AND n.name=vm.node
                   WHERE vm.cluster=$1 AND vm.next_attempt <= clock_timestamp()
                     AND (NOT vm.observed OR (vm.desired='stopped' AND vm.guest->>'state' NOT IN ('stopped','failed')))
                     AND n.observed_at > clock_timestamp() - interval '15 seconds'
                   ORDER BY vm.next_attempt,vm.id LIMIT 1 FOR UPDATE OF vm SKIP LOCKED
                 ) UPDATE remu_cluster_vm vm SET next_attempt=clock_timestamp() + interval '5 seconds'
                   FROM job,remu_cluster_node n
                   WHERE vm.cluster=$1 AND vm.id=job.id AND n.cluster=vm.cluster AND n.name=vm.node
                   RETURNING vm.id,vm.request,vm.guest,vm.instance,n.name,n.url,n.token,vm.desired",
                &[&self.0.name],
            ).await?
        };
        let Some(row) = row else { return Ok(()) };
        let endpoint = Endpoint {
            name: row.get(4),
            url: row.get(5),
            token: row.get(6),
        };
        let id: String = row.get(0);
        if row.get::<_, String>(7) == "stopped" {
            self.node_request(
                endpoint,
                Method::POST,
                format!("/v1/vms/{id}/stop"),
                Bytes::from_static(b"{}"),
                Some((id, row.get(3))),
            )
            .await
            .ok();
            return Ok(());
        }
        let reply = self
            .node_request(
                endpoint,
                Method::POST,
                "/v1/vms".into(),
                Bytes::from(serde_json::to_vec(&row.get::<_, Value>(1))?),
                Some((id.clone(), row.get(3))),
            )
            .await;
        let Ok(reply) = reply else { return Ok(()) };
        let mut guest: Guest = if reply.status.is_success() {
            serde_json::from_slice(&reply.body)?
        } else if reply.status.is_client_error()
            && reply.status != StatusCode::UNAUTHORIZED
            && reply.status != StatusCode::FORBIDDEN
            && reply.status != StatusCode::TOO_MANY_REQUESTS
        {
            let mut guest: Guest = serde_json::from_value(row.get(2))?;
            guest.state = State::Failed;
            guest.error = serde_json::from_slice::<Value>(&reply.body)
                .ok()
                .and_then(|body| body["error"].as_str().map(str::to_owned))
                .unwrap_or_else(|| format!("node rejected start ({})", reply.status));
            guest
        } else {
            return Ok(());
        };
        let expected: Guest = serde_json::from_value(row.get(2))?;
        guest.node = expected.node;
        guest.disk_bytes = guest.disk_bytes.or(expected.disk_bytes);
        let slot = self.db().await?;
        slot.as_ref().unwrap().execute(
            "UPDATE remu_cluster_vm SET observed=true,guest=$3 WHERE cluster=$1 AND id=$2 AND NOT observed",
            &[&self.0.name, &id, &serde_json::to_value(guest)?],
        ).await?;
        Ok(())
    }
}
