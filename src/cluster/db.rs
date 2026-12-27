use super::*;
use crate::api::{self, Request, State};
use crate::server::artifacts::{DiskCopy, WritableDisk, disk_artifact};
use serde_json::Value;
use std::{collections::HashSet, time::Instant};
use tokio::sync::{MutexGuard, OwnedSemaphorePermit, Semaphore};
use tokio_postgres::{NoTls, Row, Transaction};

const FRESH: &str = "observed_at > clock_timestamp() - interval '15 seconds'";

// During a rolling controller upgrade, an older controller can replace the
// shared node sample with JSON that omits GPU capabilities. Keep the latest
// direct observation locally until that controller is upgraded.
pub(super) struct GpuObservation {
    endpoint: Endpoint,
    instance: String,
    observed_at: Instant,
    devices: Vec<crate::gpu::Device>,
    dxg_proxy_available: bool,
    gpu_proxy: Option<crate::gpu::ProxyInfo>,
}

impl GpuObservation {
    fn new(endpoint: &Endpoint, sample: &NodeSample) -> Self {
        Self {
            endpoint: endpoint.clone(),
            instance: sample.instance.clone(),
            observed_at: Instant::now(),
            devices: sample.gpu_devices.clone(),
            dxg_proxy_available: sample.dxg_proxy_available,
            gpu_proxy: sample.gpu_proxy.clone(),
        }
    }

    fn apply(&self, endpoint: &Endpoint, sample: &mut Value) -> Result<()> {
        if self.observed_at.elapsed() >= Duration::from_secs(15)
            || self.endpoint.url != endpoint.url
            || self.endpoint.token != endpoint.token
            || sample.get("instance").and_then(Value::as_str) != Some(self.instance.as_str())
        {
            return Ok(());
        }
        if sample.get("gpu_devices").is_none() {
            sample["gpu_devices"] = serde_json::to_value(&self.devices)?;
        }
        if sample.get("dxg_proxy_available").is_none() {
            sample["dxg_proxy_available"] = Value::Bool(self.dxg_proxy_available);
        }
        if sample.get("gpu_proxy").is_none() {
            sample["gpu_proxy"] = serde_json::to_value(&self.gpu_proxy)?;
        }
        Ok(())
    }
}

// Read-only requests use independent connections. Mutation paths retain their
// existing serialized connection and cluster transaction locks.
pub(super) struct ReadPool {
    permits: Arc<Semaphore>,
    idle: std::sync::Mutex<Vec<Client>>,
}

impl ReadPool {
    pub(super) fn new() -> Self {
        Self {
            permits: Arc::new(Semaphore::new(8)),
            idle: std::sync::Mutex::new(Vec::new()),
        }
    }
}

pub(super) struct ReadConnection<'a> {
    pool: &'a ReadPool,
    client: Option<Client>,
    _permit: OwnedSemaphorePermit,
}

impl ReadConnection<'_> {
    pub(super) fn client(&self) -> &Client {
        self.client.as_ref().unwrap()
    }
}

impl Drop for ReadConnection<'_> {
    fn drop(&mut self) {
        if let Some(client) = self.client.take().filter(|client| !client.is_closed()) {
            self.pool.idle.lock().unwrap().push(client);
        }
    }
}

pub(super) struct StoredNode {
    pub endpoint: Endpoint,
    pub sample: Option<NodeSample>,
    pub fresh: bool,
    pub seen: Option<i64>,
    pub network_ready: bool,
    pub ingress_bind_ip: Ipv4Addr,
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
    InvalidNetwork(String),
    NetworkUnavailable(String),
    DiskInUse(String),
    AccessDenied(routes::Error),
}

impl StoredNode {
    pub fn network_only(&self) -> bool {
        self.sample
            .as_ref()
            .is_some_and(|sample| sample.network_only)
    }

    pub fn container_vms(&self) -> bool {
        self.sample
            .as_ref()
            .is_some_and(|sample| sample.container_vms)
    }

    pub fn vm_disabled(&self) -> bool {
        self.network_only() || self.sample.as_ref().is_some_and(|sample| sample.vm_disabled)
    }

    pub fn ready_for_storage(&self) -> bool {
        self.fresh && !self.network_only()
    }

    pub fn ready_for_vms(&self) -> bool {
        self.fresh && !self.vm_disabled()
    }

    fn from_row(row: Row, gpu_observation: Option<&GpuObservation>) -> Result<Self> {
        let endpoint = Endpoint {
            name: row.get(0),
            url: row.get(1),
            token: row.get(2),
            underlay_ip: row
                .get::<_, Option<String>>(6)
                .map(|ip| ip.parse())
                .transpose()?,
        };
        let mut sample = row.get::<_, Option<Value>>(3);
        if let (Some(observation), Some(sample)) = (gpu_observation, sample.as_mut()) {
            observation.apply(&endpoint, sample)?;
        }
        Ok(Self {
            endpoint,
            sample: sample.map(serde_json::from_value).transpose()?,
            fresh: row.get::<_, Option<bool>>(4).unwrap_or(false),
            seen: row.get(5),
            network_ready: row.get(7),
            ingress_bind_ip: row.get::<_, String>(8).parse()?,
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
            if self.ready_for_vms() {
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
            architecture: self.sample.as_ref().map_or(crate::api::Architecture::default(), |sample| sample.architecture),
            name: self.endpoint.name.clone(),
            dxg_proxy_available: self.ready_for_vms()
                && self.sample.as_ref().is_some_and(|sample| sample.dxg_proxy_available),
            gpu_proxy: self.sample.as_ref().and_then(|sample| sample.gpu_proxy.clone()),
            gpu_devices: self.sample.as_ref().map_or_else(Vec::new, |sample| {
                let mut devices = sample.gpu_devices.clone();
                let assigned: std::collections::BTreeSet<_> = devices.iter().filter(|device| {
                    tracked.iter().any(|vm| vm.node == self.endpoint.name && !vm.guest.state.finished() && vm.guest.gpu_devices.contains(&device.address))
                }).filter_map(|device| device.iommu_group.clone()).collect();
                for device in &mut devices {
                    if !self.fresh || device.iommu_group.as_ref().is_some_and(|group| assigned.contains(group)) {
                        device.available = false;
                        device.reason = if self.fresh { "IOMMU group is assigned to an active VM" } else { "node is unavailable" }.into();
                    }
                }
                devices
            }),
            url: self.endpoint.url.clone(),
            underlay_ip: self.endpoint.underlay_ip,
            ingress_bind_ip: self.ingress_bind_ip,
            network_ready: self.network_ready,
            network_only: self.network_only(),
            vm_disabled: self.vm_disabled(),
            raw_boot_targets: self.sample.as_ref().map(|sample| sample.raw_boot_targets.clone()).unwrap_or_default(),
            storage_free_bytes: self.sample.as_ref().map_or(0, |sample| sample.disk_free_bytes),
            container_vms: self.container_vms() && !self.vm_disabled(),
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
    pub(super) async fn read_db(&self) -> Result<ReadConnection<'_>> {
        let pool = &self.0.read_pool;
        let permit = pool.permits.clone().acquire_owned().await?;
        let existing = {
            let mut idle = pool.idle.lock().unwrap();
            while idle.last().is_some_and(Client::is_closed) {
                idle.pop();
            }
            idle.pop()
        };
        let client = match existing {
            Some(client) => client,
            None => {
                let (client, connection) =
                    tokio::time::timeout(Duration::from_secs(5), self.0.database.connect(NoTls))
                        .await
                        .context("PostgreSQL read connection timed out")??;
                tokio::spawn(async move {
                    if let Err(error) = connection.await {
                        eprintln!("cluster read connection closed: {error}");
                    }
                });
                client
            }
        };
        Ok(ReadConnection {
            pool,
            client: Some(client),
            _permit: permit,
        })
    }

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
        let version_table: Option<String> = tx
            .query_one("SELECT to_regclass('remu_schema_version')::text", &[])
            .await?
            .get(0);
        let version: i32 = if version_table.is_some() {
            tx.query_one(
                "SELECT COALESCE(MAX(version),0) FROM remu_schema_version",
                &[],
            )
            .await?
            .get(0)
        } else {
            0
        };
        if version < 10 {
            tx.batch_execute(include_str!("schema.sql")).await?;
            tx.execute(
                "INSERT INTO remu_schema_version(version) VALUES(10) ON CONFLICT DO NOTHING",
                &[],
            )
            .await?;
        }
        if version < 11 {
            // Older node processes can still hold generations for deleted forwards.
            tx.batch_execute(
                "CREATE SEQUENCE remu_forward_generation AS bigint;
                 SELECT setval('remu_forward_generation', GREATEST(COALESCE(MAX(generation),0),
                     (extract(epoch FROM clock_timestamp()) * 1000000)::bigint))
                 FROM remu_cluster_forward;",
            )
            .await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(11)", &[])
                .await?;
        }
        if version < 12 {
            tx.batch_execute(include_str!("access.sql")).await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(12)", &[])
                .await?;
        }
        if version < 13 {
            tx.batch_execute(include_str!("access_dependencies.sql"))
                .await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(13)", &[])
                .await?;
        }
        if version < 14 {
            tx.batch_execute(include_str!("access_audit.sql")).await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(14)", &[])
                .await?;
        }
        if version < 15 {
            tx.batch_execute("ALTER TABLE remu_cluster_network ADD COLUMN IF NOT EXISTS deleting boolean NOT NULL DEFAULT false").await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(15)", &[])
                .await?;
        }
        if version < 16 {
            tx.batch_execute("ALTER TABLE remu_access_group ADD COLUMN nat_allowed boolean NOT NULL DEFAULT false; ALTER TABLE remu_access_group ADD COLUMN external_ports integer[] NOT NULL DEFAULT '{}'; ALTER TABLE remu_access_group ADD COLUMN ingress_domains text[] NOT NULL DEFAULT '{}'").await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(16)", &[])
                .await?;
        }
        if version < 17 {
            tx.batch_execute("ALTER TABLE remu_access_resource ADD COLUMN deleting boolean NOT NULL DEFAULT false").await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(17)", &[])
                .await?;
        }
        if version < 18 {
            tx.batch_execute(include_str!("access_recovery.sql"))
                .await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(18)", &[])
                .await?;
        }
        if version < 19 {
            tx.batch_execute("ALTER TABLE remu_access_idempotency ADD COLUMN linked boolean NOT NULL DEFAULT false; ALTER TABLE remu_access_operation ADD COLUMN next_attempt timestamptz NOT NULL DEFAULT clock_timestamp()").await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(19)", &[])
                .await?;
        }
        if version < 20 {
            tx.batch_execute(include_str!("access_recovery_upgrade.sql"))
                .await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(20)", &[])
                .await?;
        }
        if version < 21 {
            tx.batch_execute("ALTER TABLE remu_access_operation ADD COLUMN attempts integer NOT NULL DEFAULT 0; ALTER TABLE remu_access_operation ADD COLUMN last_error text").await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(21)", &[])
                .await?;
        }
        if version < 22 {
            tx.batch_execute("UPDATE remu_access_resource SET owner_id='system' WHERE kind='network' AND resource_key='default' AND owner_id<>'system';
                UPDATE remu_access_resource s SET visibility=v.visibility,description=v.description
                FROM remu_access_resource v WHERE s.cluster=v.cluster AND s.kind='snapshot' AND v.kind='vm' AND s.reference=v.resource_key
                AND (s.visibility IS DISTINCT FROM v.visibility OR s.description IS DISTINCT FROM v.description)").await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(22)", &[])
                .await?;
        }
        if version < 23 {
            tx.batch_execute("ALTER TABLE remu_cluster_vm ADD COLUMN restart_cleanup boolean NOT NULL DEFAULT false;
                ALTER TABLE remu_cluster_vm ADD COLUMN sample_after timestamptz NOT NULL DEFAULT '-infinity'").await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(23)", &[])
                .await?;
        }
        if version < 24 {
            tx.batch_execute(include_str!("container_jobs.sql")).await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(24)", &[])
                .await?;
        }
        if version < 25 {
            tx.batch_execute(include_str!("container_capabilities.sql"))
                .await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(25)", &[])
                .await?;
        }
        if version < 26 {
            tx.batch_execute(
                "CREATE TABLE remu_cluster_inventory_cache (
                cluster text NOT NULL REFERENCES remu_cluster(name) ON DELETE CASCADE,
                resource text NOT NULL, observed_at timestamptz NOT NULL, sample jsonb NOT NULL,
                PRIMARY KEY(cluster, resource))",
            )
            .await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(26)", &[])
                .await?;
        }
        if version < 27 {
            tx.batch_execute("ALTER TABLE remu_access_resource ADD COLUMN public_use boolean NOT NULL DEFAULT false
                CHECK (NOT public_use OR (visibility='public' AND (kind='raw' OR (kind='network' AND resource_key='default'))))").await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(27)", &[])
                .await?;
        }
        if version < 28 {
            tx.batch_execute("ALTER TABLE remu_cluster_service_group ADD COLUMN IF NOT EXISTS automatic_snapshot_id text;
                ALTER TABLE remu_cluster_service_group ADD COLUMN IF NOT EXISTS automatic_snapshot_vm text;
                ALTER TABLE remu_cluster_service_group ADD COLUMN IF NOT EXISTS snapshot_phase text;
                ALTER TABLE remu_cluster_service_group ADD COLUMN IF NOT EXISTS automatic_snapshot_boot jsonb").await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(28)", &[]).await?;
        }
        if version < 29 {
            tx.batch_execute(include_str!("hotplug.sql")).await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(29)", &[]).await?;
        }
        if version < 30 {
            tx.batch_execute(include_str!("archive.sql")).await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(30)", &[]).await?;
        }
        if version < 31 {
            tx.batch_execute("ALTER TABLE remu_cluster_service_group ALTER COLUMN source_node DROP NOT NULL;
                ALTER TABLE remu_cluster_service_member ADD COLUMN IF NOT EXISTS managed boolean NOT NULL DEFAULT true;").await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(31)", &[]).await?;
        }
        if version < 32 {
            // A recreated group with the same name must not accept an old confirmation.
            tx.batch_execute("CREATE SEQUENCE remu_service_policy_generation AS bigint;
                ALTER TABLE remu_cluster_service_group
                    ADD COLUMN policy_generation bigint NOT NULL DEFAULT nextval('remu_service_policy_generation'),
                    ADD COLUMN saved_autoscale jsonb;").await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(32)", &[]).await?;
        }
        if version < 33 {
            tx.batch_execute("CREATE TABLE remu_cluster_raw_boot (
                cluster text NOT NULL REFERENCES remu_cluster(name) ON DELETE CASCADE,
                node text NOT NULL, id text NOT NULL, name text NOT NULL,
                kind text NOT NULL CHECK (kind IN ('kernel','initrd')), format text NOT NULL,
                path text NOT NULL, size_bytes bigint NOT NULL CHECK (size_bytes>0),
                grouped boolean NOT NULL,
                PRIMARY KEY(cluster,node,id), UNIQUE(cluster,node,path));
                CREATE UNIQUE INDEX remu_raw_boot_name ON remu_cluster_raw_boot(cluster,node,name) WHERE NOT grouped;").await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(33)", &[]).await?;
        }
        if version < 34 {
            tx.batch_execute("ALTER TABLE remu_cluster_vm ADD COLUMN IF NOT EXISTS container_runtime text[]").await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(34)", &[]).await?;
        }
        if version < 35 {
            tx.batch_execute(include_str!("image_versions.sql")).await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(35)", &[]).await?;
        }
        if version < 36 {
            tx.batch_execute("ALTER TABLE remu_cluster_image_version ADD COLUMN raw_path text;
                ALTER TABLE remu_cluster_image_version ADD COLUMN artifact jsonb;").await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(36)", &[]).await?;
        }
        if version < 37 {
            tx.batch_execute(include_str!("rollouts.sql")).await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(37)", &[]).await?;
        }
        if version < 38 {
            tx.batch_execute("ALTER TABLE remu_cluster_service_member
                ADD COLUMN ever_ready boolean NOT NULL DEFAULT false,
                ADD COLUMN unready_since timestamptz,
                ADD COLUMN probe_failures integer NOT NULL DEFAULT 0,
                ADD COLUMN replacement_reason text;
                UPDATE remu_cluster_service_member SET ever_ready=true WHERE ready;").await?;
            tx.execute("INSERT INTO remu_schema_version(version) VALUES(38)", &[]).await?;
        }
        tx.execute(
            "INSERT INTO remu_cluster(name) VALUES($1) ON CONFLICT DO NOTHING",
            &[&self.0.name],
        )
        .await?;
        tx.execute(
            "INSERT INTO remu_cluster_network(cluster,name,vni,mtu,nat_enabled,gateway_ip) VALUES($1,'default',1,$2,true,'10.42.0.1') ON CONFLICT DO NOTHING",
            &[&self.0.name, &(self.0.default_network_mtu as i32)],
        ).await?;
        tx.execute("UPDATE remu_cluster_network SET gateway_ip='10.42.0.1'::inet WHERE cluster=$1 AND name='default' AND gateway_ip IS NULL",
            &[&self.0.name]).await?;
        let assigned = tx
            .execute(
                "UPDATE remu_cluster_network net
            SET gateway_node=(SELECT name FROM remu_cluster_node n
                WHERE n.cluster=net.cluster AND n.underlay_ip IS NOT NULL ORDER BY name LIMIT 1),
                generation=generation+1
            WHERE net.cluster=$1 AND net.name='default' AND net.gateway_node IS NULL
                AND EXISTS(SELECT 1 FROM remu_cluster_node n
                    WHERE n.cluster=net.cluster AND n.underlay_ip IS NOT NULL)",
                &[&self.0.name],
            )
            .await?;
        if assigned != 0 {
            tx.execute("UPDATE remu_cluster_node_network SET ready=false WHERE cluster=$1 AND network='default'",
                &[&self.0.name]).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn lock(&self, tx: &Transaction<'_>) -> Result<()> {
        tx.query_one(
            "SELECT name FROM remu_cluster WHERE name=$1 FOR NO KEY UPDATE",
            &[&self.0.name],
        )
        .await?;
        routes::access::set_audit_context(tx).await?;
        Ok(())
    }

    pub(super) async fn nodes(
        &self,
        client: &impl tokio_postgres::GenericClient,
    ) -> Result<Vec<StoredNode>> {
        let sql = format!(
            "SELECT name,url,token,sample,{FRESH},(extract(epoch FROM observed_at)*1000)::bigint,host(underlay_ip),
               NOT EXISTS (SELECT 1 FROM remu_cluster_node_network nn JOIN remu_cluster_network net ON net.cluster=nn.cluster AND net.name=nn.network
                           WHERE nn.cluster=n.cluster AND nn.node=n.name AND (NOT nn.ready OR nn.applied_generation < net.generation))
               AND underlay_ip IS NOT NULL,
               COALESCE(host(ingress_bind_ip),'0.0.0.0')
             FROM remu_cluster_node n WHERE cluster=$1 ORDER BY name"
        );
        let rows = client.query(&sql, &[&self.0.name]).await?;
        let gpu_observations = self.0.gpu_observations.lock().unwrap();
        rows
            .into_iter()
            .map(|row| {
                let name: String = row.get(0);
                StoredNode::from_row(row, gpu_observations.get(&name))
            })
            .collect()
    }

    pub(super) async fn tracked(
        &self,
        client: &impl tokio_postgres::GenericClient,
    ) -> Result<Vec<TrackedVm>> {
        client
            .query(
                "SELECT guest,node,observed,reserve_bytes,request->'boot' FROM remu_cluster_vm WHERE cluster=$1",
                &[&self.0.name],
            )
            .await?
            .into_iter()
            .map(|row| {
                let mut guest: Guest = serde_json::from_value(row.get(0))?;
                if let Some(boot) = row.get::<_, Option<Value>>(4).filter(Value::is_object) {
                    // GPU assignment is part of the saved boot configuration.
                    // Older controllers may omit it when recording guest state.
                    guest.dxg_proxy = boot
                        .get("dxg_proxy")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    guest.dxg_vram_max_mib = boot
                        .get("dxg_vram_max_mib")
                        .cloned()
                        .map(serde_json::from_value)
                        .transpose()?
                        .unwrap_or_default();
                    guest.dxg_vram_fixed_mib = boot
                        .get("dxg_vram_fixed_mib")
                        .cloned()
                        .map(serde_json::from_value)
                        .transpose()?
                        .unwrap_or_default();
                    guest.gpu_devices = boot
                        .get("gpu_devices")
                        .cloned()
                        .map(serde_json::from_value)
                        .transpose()?
                        .unwrap_or_default();
                }
                Ok(TrackedVm {
                    guest,
                    node: row.get(1),
                    observed: row.get(2),
                    reserve_bytes: row.get::<_, i64>(3) as u64,
                })
            })
            .collect()
    }

    pub(super) async fn inventory(&self) -> Result<(Vec<StoredNode>, Vec<TrackedVm>)> {
        let slot = self.read_db().await?;
        let client = slot.client();
        tokio::try_join!(self.nodes(client), self.tracked(client))
    }

    pub(super) async fn iso_node(&self, exclude: Option<&str>) -> Result<Option<Endpoint>> {
        let slot = self.db().await?;
        let row = slot
            .as_ref()
            .unwrap()
            .query_opt(
                &format!(
                    "SELECT name,url,token FROM remu_cluster_node
              WHERE cluster=$1 AND {FRESH} AND name IS DISTINCT FROM $2::text
                AND sample->>'network_only' IS DISTINCT FROM 'true' ORDER BY name LIMIT 1"
                ),
                &[&self.0.name, &exclude],
            )
            .await?;
        Ok(row.map(|row| Endpoint {
            name: row.get(0),
            url: row.get(1),
            token: row.get(2),
            underlay_ip: None,
        }))
    }

    pub(super) async fn sample(&self, endpoint: Endpoint) -> Result<NodeSample> {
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
            if let Err(error) = self.reconcile_networks().await {
                eprintln!("cluster network reconciliation: {error:#}");
            }
            if let Err(error) = self.reconcile_routers().await {
                eprintln!("cluster router reconciliation: {error:#}");
            }
        }
    }

    pub(super) async fn reconcile_networks(&self) -> Result<()> {
        struct Target {
            endpoint: Endpoint,
            network: String,
            generation: i64,
            instance: Option<String>,
            apply: NetworkApply,
        }
        let targets = {
            let slot = self.db().await?;
            let client = slot.as_ref().unwrap();
            let rows = client.query(
                "SELECT net.name,net.vni,net.mtu,net.generation,n.name,n.url,n.token,host(n.underlay_ip),
                        nn.ready,nn.applied_generation,nn.instance,n.sample->>'instance',net.cidr,net.nat_enabled,net.gateway_node
                 FROM remu_cluster_network net
                 JOIN remu_cluster_node_network nn ON nn.cluster=net.cluster AND nn.network=net.name
                 JOIN remu_cluster_node n ON n.cluster=nn.cluster AND n.name=nn.node
                 WHERE net.cluster=$1 AND NOT net.deleting AND n.underlay_ip IS NOT NULL
                 ORDER BY net.name,n.name",
                &[&self.0.name],
            ).await?;
            let mut targets = Vec::new();
            for row in &rows {
                let network: String = row.get(0);
                let generation: i64 = row.get(3);
                let name: String = row.get(4);
                let gateway_owner =
                    row.get::<_, Option<String>>(14).as_deref() == Some(name.as_str());
                let local: std::net::Ipv4Addr = row.get::<_, String>(7).parse()?;
                let instance: Option<String> = row.get(11);
                if row.get::<_, bool>(8)
                    && row.get::<_, i64>(9) == generation
                    && row.get::<_, Option<String>>(10) == instance
                {
                    continue;
                }
                let peers = rows
                    .iter()
                    .filter(|peer| {
                        peer.get::<_, String>(0) == network && peer.get::<_, String>(4) != name
                    })
                    .map(|peer| peer.get::<_, String>(7).parse())
                    .collect::<Result<Vec<std::net::Ipv4Addr>, _>>()?;
                targets.push(Target {
                    endpoint: Endpoint {
                        name,
                        url: row.get(5),
                        token: row.get(6),
                        underlay_ip: Some(local),
                    },
                    network: network.clone(),
                    generation,
                    instance,
                    apply: NetworkApply {
                        cluster: self.0.name.clone(),
                        name: network,
                        vni: row.get::<_, i32>(1) as u32,
                        mtu: row.get::<_, i32>(2) as u32,
                        generation,
                        local,
                        peers,
                        cidr: row.get(12),
                        nat_enabled: row.get(13),
                        gateway_owner,
                    },
                });
            }
            targets
        };
        let mut tasks = tokio::task::JoinSet::new();
        for target in targets {
            let controller = self.clone();
            tasks.spawn(async move {
                let reply = controller
                    .node_request(
                        target.endpoint.clone(),
                        Method::POST,
                        "/v1/node/networks/apply".into(),
                        Bytes::from(serde_json::to_vec(&target.apply)?),
                        None,
                    )
                    .await;
                let result = match reply {
                    Ok(reply) if reply.status.is_success() => {
                        match serde_json::from_slice::<NetworkApplied>(&reply.body) {
                            Ok(applied)
                                if applied.generation == target.generation
                                    && applied.peer_count == target.apply.peers.len() =>
                            {
                                Ok(())
                            }
                            _ => Err("invalid network apply response".to_owned()),
                        }
                    }
                    Ok(reply) => Err(serde_json::from_slice::<Value>(&reply.body)
                        .ok()
                        .and_then(|value| value["error"].as_str().map(str::to_owned))
                        .unwrap_or_else(|| format!("node returned {}", reply.status))),
                    Err(error) => Err(error.to_string()),
                };
                Ok::<_, anyhow::Error>((target, result))
            });
        }
        while let Some(result) = tasks.join_next().await {
            let (target, result) = result??;
            let slot = self.db().await?;
            if result.is_ok() {
                slot.as_ref().unwrap().execute(
                    "UPDATE remu_cluster_node_network nn SET ready=true,applied_generation=$4,error=NULL,updated_at=clock_timestamp(),instance=$5
                     FROM remu_cluster_network net WHERE nn.cluster=$1 AND nn.node=$2 AND nn.network=$3
                       AND net.cluster=nn.cluster AND net.name=nn.network AND net.generation=$4",
                    &[&self.0.name,&target.endpoint.name,&target.network,&target.generation,&target.instance],
                ).await?;
            } else {
                let error = result.err().unwrap();
                slot.as_ref().unwrap().execute(
                    "UPDATE remu_cluster_node_network nn SET ready=false,error=$5,updated_at=clock_timestamp()
                     FROM remu_cluster_network net WHERE nn.cluster=$1 AND nn.node=$2 AND nn.network=$3
                       AND net.cluster=nn.cluster AND net.name=nn.network AND net.generation=$4",
                    &[&self.0.name,&target.endpoint.name,&target.network,&target.generation,&error],
                ).await?;
            }
        }
        Ok(())
    }

    async fn poll_nodes(&self) -> Result<()> {
        // Monitoring only needs the endpoints. Deserializing the previous
        // samples here would also decode every guest and its device inventory.
        let nodes = {
            let slot = self.db().await?;
            slot.as_ref().unwrap()
                .query(
                    "SELECT name,url,token,host(underlay_ip),
                            (extract(epoch FROM statement_timestamp())*1000)::bigint
                     FROM remu_cluster_node WHERE cluster=$1 ORDER BY name",
                    &[&self.0.name],
                )
                .await?
        };
        let mut tasks = tokio::task::JoinSet::new();
        for node in nodes {
            let controller = self.clone();
            let endpoint = Endpoint {
                name: node.get(0),
                url: node.get(1),
                token: node.get(2),
                underlay_ip: node.get::<_, Option<String>>(3).map(|ip| ip.parse()).transpose()?,
            };
            let started = node.get::<_, i64>(4);
            tasks.spawn(async move {
                let sample = controller.sample(endpoint.clone()).await.ok()?;
                Some((endpoint, sample, started))
            });
        }
        while let Some(result) = tasks.join_next().await {
            if let Some((endpoint, sample, started)) = result? {
                {
                    let mut observations = self.0.gpu_observations.lock().unwrap();
                    observations.retain(|_, observation| {
                        observation.observed_at.elapsed() < Duration::from_secs(15)
                    });
                    observations.insert(
                        endpoint.name.clone(),
                        GpuObservation::new(&endpoint, &sample),
                    );
                }
                self.record_sample(&endpoint, &sample, started).await?;
            }
        }
        Ok(())
    }

    pub(super) async fn record_sample(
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
                let updated_vm = tx.execute(
                    "UPDATE remu_cluster_vm SET guest=$4,observed=true WHERE cluster=$1 AND node=$2 AND id=$3 AND instance=$5
                     AND NOT restart_cleanup
                     AND sample_after <= to_timestamp($6::bigint / 1000.0)
                     AND NOT (desired='stopped' AND guest->>'state' IN ('stopped','failed'))
                     AND (observed OR $4::jsonb->>'state' NOT IN ('stopped','failed'))",
                    &[&self.0.name, &endpoint.name, &guest.id, &serde_json::to_value(guest)?, &sample.instance, &started],
                ).await?;
                if updated_vm != 0 {
                    tx.execute("UPDATE remu_access_resource SET pending=false WHERE cluster=$1 AND kind='vm' AND resource_key=$2 AND NOT deleting AND NOT EXISTS(SELECT 1 FROM remu_access_operation o WHERE o.cluster=$1 AND o.kind='vm' AND o.resource_key=$2)", &[&self.0.name,&guest.id]).await?;
                    if guest.disk_bytes.is_some() {
                        // The node reports disk size only after opening the
                        // guest's disk. The VM can finish between two polls.
                        self.settle_inline_root(&tx, &guest.id).await?;
                    }
                }
                if updated_vm != 0 && guest.state.finished() {
                    self.release_leases(&tx, &guest.id).await?;
                }
            }
            let old = tx.query(
                "SELECT id,guest,observed FROM remu_cluster_vm WHERE cluster=$1 AND node=$2 AND instance<>$3
                 AND guest->>'state' NOT IN ('stopped','failed')
                 AND sample_after <= to_timestamp($4::bigint / 1000.0)",
                &[&self.0.name, &endpoint.name, &sample.instance, &started],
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
                    "UPDATE remu_cluster_vm SET guest=$3,observed=true,restart_cleanup=false WHERE cluster=$1 AND id=$2",
                    &[&self.0.name, &id, &serde_json::to_value(guest)?],
                )
                .await?;
                tx.execute("UPDATE remu_access_resource SET pending=false WHERE cluster=$1 AND kind='vm' AND resource_key=$2 AND NOT deleting AND NOT EXISTS(SELECT 1 FROM remu_access_operation o WHERE o.cluster=$1 AND o.kind='vm' AND o.resource_key=$2)", &[&self.0.name,&id]).await?;
                self.release_leases(&tx, &id).await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    async fn release_leases(
        &self,
        client: &impl tokio_postgres::GenericClient,
        id: &str,
    ) -> Result<()> {
        super::routes::hotplug::release_vm(client, &self.0.name, id).await?;
        client
            .execute(
                "DELETE FROM remu_cluster_disk_lease WHERE cluster=$1 AND vm_id=$2",
                &[&self.0.name, &id],
            )
            .await?;
        client
            .execute(
                "UPDATE remu_cluster_network_lease l SET state='held'
              WHERE l.cluster=$1 AND l.vm_id=$2 AND (EXISTS (
                SELECT 1 FROM remu_cluster_forward f
                WHERE f.cluster=l.cluster AND NOT f.deleting
                  AND f.config->'target'->>'type'='lan_ip'
                  AND f.config->'target'->>'lan'=l.network
                   AND f.config->'target'->>'ip'=host(l.address)) OR EXISTS (
                 SELECT 1 FROM remu_cluster_service_group g WHERE g.cluster=l.cluster
                   AND g.automatic_snapshot_vm=l.vm_id AND NOT g.deleting
                   AND g.snapshot_phase IN ('capturing','stopping','restoring')))",
                &[&self.0.name, &id],
            )
            .await?;
        client
            .execute(
                "DELETE FROM remu_cluster_network_lease l
             WHERE l.cluster=$1 AND l.vm_id=$2 AND NOT EXISTS (
                SELECT 1 FROM remu_cluster_forward f
                WHERE f.cluster=l.cluster AND NOT f.deleting
                  AND f.config->'target'->>'type'='lan_ip'
                  AND f.config->'target'->>'lan'=l.network
                   AND f.config->'target'->>'ip'=host(l.address)) AND NOT EXISTS (
                 SELECT 1 FROM remu_cluster_service_group g WHERE g.cluster=l.cluster
                   AND g.automatic_snapshot_vm=l.vm_id AND NOT g.deleting
                   AND g.snapshot_phase IN ('capturing','stopping','restoring'))",
                &[&self.0.name, &id],
            )
            .await?;
        Ok(())
    }

    async fn settle_inline_root(&self, tx: &Transaction<'_>, vm: &str) -> Result<()> {
        tx.execute("UPDATE remu_access_resource r SET pending=false FROM remu_access_operation o
            WHERE r.cluster=$1 AND r.kind='raw' AND r.pending AND NOT r.deleting AND r.reference IS NOT NULL
            AND o.cluster=r.cluster AND o.kind=r.kind AND o.resource_key=r.resource_key AND o.operation='create' AND o.detail->>'inline_vm'=$2", &[&self.0.name,&vm]).await?;
        tx.execute("DELETE FROM remu_access_operation o USING remu_access_resource r
            WHERE o.cluster=$1 AND o.kind='raw' AND o.operation='create' AND o.detail->>'inline_vm'=$2
            AND r.cluster=o.cluster AND r.kind=o.kind AND r.resource_key=o.resource_key AND NOT r.pending", &[&self.0.name,&vm]).await?;
        Ok(())
    }

    pub(super) async fn reserve(
        &self,
        request: Request,
        candidates: &[(String, String, DiskDemand)],
        request_key: Option<&str>,
        target: Option<&str>,
        group: Option<(&str, i64)>,
        original: Option<&Request>,
        restart: Option<(&str, &Value)>,
    ) -> Result<Reservation> {
        let boot = request.boot.as_ref().context("missing boot settings")?;
        let payload = serde_json::to_value(original.unwrap_or(&request))?;
        let requested_lans = if boot.no_network {
            Vec::new()
        } else {
            crate::net::lan_requests(&request)?
        };
        let mut slot = self.db().await?;
        let tx = slot.as_mut().unwrap().transaction().await?;
        self.lock(&tx).await?;
        let restart_id = restart.map(|(id, _)| id);
        if let Some((service, _)) = group {
            tx.query_one("SELECT set_config('remu.service_id',$1,true)", &[&service])
                .await?;
        }
        let placement_nodes = if restart_id.is_none() {
            match routes::access::vm_placement_nodes(&tx, &self.0.name, group.map(|(name, _)| name))
                .await
            {
                Ok(nodes) => nodes,
                Err(error) => return Ok(Reservation::AccessDenied(error)),
            }
        } else {
            None
        };
        let restart_node = if let Some((id, expected_request)) = restart {
            if let Err(error) = routes::access::require_vm_control(&tx, &self.0.name, id).await {
                return Ok(Reservation::AccessDenied(error));
            }
            let Some(row) = tx.query_opt(
                "SELECT node,guest,observed,request FROM remu_cluster_vm WHERE cluster=$1 AND id=$2 FOR UPDATE",
                &[&self.0.name, &id],
            ).await? else { return Ok(Reservation::Unavailable) };
            let guest: Guest = serde_json::from_value(row.get(1))?;
            if !guest.state.finished()
                || !row.get::<_, bool>(2)
                || &row.get::<_, Value>(3) != expected_request
            {
                return Ok(Reservation::Unavailable);
            }
            Some(row.get::<_, String>(0))
        } else {
            None
        };
        if let Some((name, _)) = group {
            if tx
                .query_opt(
                    "SELECT 1 FROM remu_cluster_service_group
                WHERE cluster=$1 AND name=$2 AND NOT deleting FOR UPDATE",
                    &[&self.0.name, &name],
                )
                .await?
                .is_none()
            {
                return Ok(Reservation::Unavailable);
            }
        }
        if let Some(key) = request_key
            && let Some(row) = tx.query_opt(
                "SELECT COALESCE(source_request,request),requested_node,guest,node FROM remu_cluster_vm WHERE cluster=$1 AND request_key=$2",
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
        let rbd_disks: Vec<_> = std::iter::once(&boot.disk)
            .chain(&boot.data_disks)
            .filter(|uri| crate::rbd::is_uri(uri))
            .collect();
        for uri in &rbd_disks {
            if let Some(row) = tx
                .query_opt(
                    "SELECT vm_id FROM remu_cluster_disk_lease WHERE cluster=$1 AND uri=$2",
                    &[&self.0.name, uri],
                )
                .await?
            {
                if restart_id != Some(row.get::<_, &str>(0)) {
                    return Ok(Reservation::DiskInUse((*uri).clone()));
                }
            }
        }
        let mut networks = Vec::new();
        for entry in &requested_lans {
            let Some(row) = tx.query_opt(
                "SELECT net.cidr,net.nat_enabled,
                    EXISTS(SELECT 1 FROM remu_cluster_node_network nn
                        JOIN remu_cluster_node n ON n.cluster=nn.cluster AND n.name=nn.node
                        WHERE nn.cluster=net.cluster AND nn.network=net.name
                          AND nn.node=net.gateway_node AND nn.ready
                          AND nn.applied_generation=net.generation
                          AND nn.instance=n.sample->>'instance'
                          AND n.observed_at>clock_timestamp()-interval '15 seconds'),net.mtu
                 FROM remu_cluster_network net WHERE net.cluster=$1 AND net.name=$2 AND net.kind='overlay' AND NOT net.deleting",
                &[&self.0.name,&entry.name],
            ).await? else {
                return Ok(Reservation::InvalidNetwork(format!("LAN {} does not exist", entry.name)));
            };
            let cidr: String = row.get(0);
            let nat: bool = row.get(1);
            if !entry.cidr.is_empty() && entry.cidr != cidr {
                return Ok(Reservation::InvalidNetwork(format!(
                    "LAN {} uses {cidr}",
                    entry.name
                )));
            }
            if nat && !row.get::<_, bool>(2) {
                return Ok(Reservation::NetworkUnavailable(format!(
                    "LAN {} requires the shared NAT gateway, which is not ready",
                    entry.name
                )));
            }
            networks.push((entry.name.clone(), cidr, nat, row.get::<_, i32>(3) as u32));
        }
        let ready_rows = tx
            .query(
                "SELECT nn.node,nn.network FROM remu_cluster_node_network nn
             JOIN remu_cluster_network net ON net.cluster=nn.cluster AND net.name=nn.network
             WHERE nn.cluster=$1 AND nn.ready AND nn.applied_generation=net.generation",
                &[&self.0.name],
            )
            .await?;
        let ready_networks: HashSet<(String, String)> = ready_rows
            .into_iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect();
        let nodes = self.nodes(&tx).await?;
        let tracked = self.tracked(&tx).await?;
        let selected = nodes
            .iter()
            .filter_map(|node| {
                let sample = node.sample.as_ref()?;
                let (_, _, disk) = candidates.iter().find(|(name, instance, _)| {
                    name == &node.endpoint.name && instance == &sample.instance
                })?;
                let status = node.status(&tracked);
                let available = status.available;
                if !node.ready_for_vms()
                    || sample.architecture != boot.architecture
                    || boot.dxg_proxy && !status.dxg_proxy_available
                    || boot.gpu_devices.iter().any(|address| {
                        !status.gpu_devices.iter().any(|device| device.address == *address && device.available)
                    })
                    || placement_nodes
                        .as_ref()
                        .is_some_and(|nodes| !nodes.contains(&node.endpoint.name))
                    || restart_node
                        .as_ref()
                        .is_some_and(|name| name != &node.endpoint.name)
                    || networks.iter().any(|(name, _, _, _)| {
                        !ready_networks.contains(&(node.endpoint.name.clone(), name.clone()))
                    })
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
        for path in std::iter::once(&boot.disk).chain(&boot.data_disks) {
            if tx.query_opt("SELECT 1 FROM remu_cluster_archive WHERE cluster=$1 AND phase IN ('backing_up','cleanup','restoring') AND ($3 OR node=$4) AND (plan->'disks') ? $2 LIMIT 1", &[&self.0.name,path,&crate::rbd::is_uri(path),&node.endpoint.name]).await?.is_some() {
                return Ok(Reservation::DiskInUse(path.clone()));
            }
        }
        if !boot.disk.is_empty() && !crate::rbd::is_uri(&boot.disk)
            && tx.query_opt("SELECT 1 FROM remu_cluster_hot_disk WHERE cluster=$1 AND node=$2 AND kind='raw' AND path=$3",
                &[&self.0.name, &node.endpoint.name, &boot.disk]).await?.is_some()
        {
            return Ok(Reservation::DiskInUse(boot.disk.clone()));
        }
        let access = if restart_id.is_none() {
            match routes::access::vm_admission(
                &tx,
                &self.0.name,
                group.map(|(name, _)| name),
                &request,
                original,
                &node.endpoint.name,
            )
            .await
            {
                Ok(access) => access,
                Err(error) => return Ok(Reservation::AccessDenied(error)),
            }
        } else {
            None
        };
        let mut guest = Guest {
            gpu_devices: boot.gpu_devices.clone(),
            dxg_proxy: boot.dxg_proxy,
            dxg_vram_max_mib: boot.dxg_vram_max_mib,
            dxg_vram_fixed_mib: boot.dxg_vram_fixed_mib,
            id: match restart_id {
                Some(id) => id.to_owned(),
                None => format!("vm-{}", api::random_id()?),
            },
            name: request.name.clone(),
            vm_type: request.vm_type,
            image_version: request.image_version.clone(),
            file_transfer: request.boot.as_ref().is_some_and(|boot| boot.file_transfer),
            state: State::Starting,
            can_snapshot: false,
            serial_log: boot.serial_log,
            graphics: boot.graphics,
            vram_mib: boot.graphics.then_some(boot.vram_mib),
            max_width: boot.graphics.then_some(boot.max_width),
            max_height: boot.graphics.then_some(boot.max_height),
            cdrom: request
                .boot
                .as_ref()
                .map_or(String::new(), |boot| boot.cdrom.clone()),
            node: Some(node.endpoint.name.clone()),
            unreachable: false,
            cpus: Some(boot.cpus),
            memory_mib: Some(boot.memory_mib),
            memory_stats_enabled: boot.memory_stats,
            disk_bytes: (disk.bytes != 0).then_some(disk.bytes),
            disk_allocated_bytes: None,
            cpu_percent: None,
            memory_percent: None,
            memory_used_bytes: None,
            memory_total_bytes: None,
            host_memory_resident_bytes: None,
            cow_ram_private_bytes: None,
            cow_ram_pss_bytes: None,
            lan: None,
            lans: vec![],
            network_stats: Default::default(),
            reported_pages: 0,
            snapshot_base: String::new(),
            error: String::new(),
        };
        if let Some(access) = &access {
            let new_disk_bytes = if request.template_disk
                || boot.create_disk_gib != 0
                || !boot.overlay_base.is_empty()
                || disk_artifact(&boot.disk).is_some()
            {
                disk.bytes
            } else {
                0
            };
            if let Err(error) =
                routes::access::reserve_vm(&tx, &self.0.name, access, &guest, new_disk_bytes, boot)
                    .await
            {
                return Ok(Reservation::AccessDenied(error));
            }
        }
        for uri in &rbd_disks {
            tx.execute(
                "INSERT INTO remu_cluster_disk_lease(cluster,uri,vm_id) VALUES($1,$2,$3) ON CONFLICT DO NOTHING",
                &[&self.0.name, uri, &guest.id],
            )
            .await?;
        }
        let mut dispatch_request = request.clone();
        dispatch_request.lan.clear();
        dispatch_request.lan_cidr.clear();
        dispatch_request.lan_nat = false;
        dispatch_request.lans.clear();
        dispatch_request.cluster_leases.clear();
        dispatch_request.source_node.clear();
        if request.snapshot_memory_clone
            && (restart_id.is_some() || request.snapshot_id.is_empty() || !networks.is_empty() || !request.cluster_leases.is_empty())
        {
            return Ok(Reservation::InvalidNetwork("CUDA memory clones require a new VM without LAN attachments".into()));
        }
        let restoring = !request.snapshot_id.is_empty() && !request.snapshot_memory_clone && !request.service_snapshot_clone;
        if restoring && (restart_id.is_none() || request.cluster_leases.len() != networks.len()) {
            return Ok(Reservation::InvalidNetwork(
                "snapshot LAN attachments differ from VM".into(),
            ));
        }
        for (index, (name, cidr, nat, mtu)) in networks.iter().enumerate() {
            let saved = if restoring {
                let lease = &request.cluster_leases[index];
                if &lease.name != name
                    || &lease.cidr != cidr
                    || lease.nat != *nat
                    || lease.mtu.is_some_and(|saved| saved != *mtu)
                {
                    return Ok(Reservation::InvalidNetwork(
                        "snapshot LAN configuration differs from current network".into(),
                    ));
                }
                Some(lease.address)
            } else {
                None
            };
            if restart_id.is_some() {
                if let Some(row) = tx.query_opt(
                    "SELECT network,host(address) FROM remu_cluster_network_lease WHERE cluster=$1 AND vm_id=$2 AND nic_index=$3 FOR UPDATE",
                    &[&self.0.name, &guest.id, &(index as i32)],
                ).await? {
                    if row.get::<_, String>(0) != *name {
                        return Ok(Reservation::InvalidNetwork("held LAN lease does not match VM network".into()));
                    }
                    let address: Ipv4Addr = row.get::<_, String>(1).parse()?;
                    if saved.is_some_and(|saved| saved != address) {
                        return Ok(Reservation::NetworkUnavailable(format!("LAN {name} holds a different address for this VM")));
                    }
                    tx.execute(
                        "UPDATE remu_cluster_network_lease SET state='reserved' WHERE cluster=$1 AND vm_id=$2 AND nic_index=$3",
                        &[&self.0.name, &guest.id, &(index as i32)],
                    ).await?;
                    dispatch_request.lans.push(crate::api::LanAttachment {
                        name: name.clone(), cidr: cidr.clone(), nat: *nat,
                    });
                    dispatch_request.cluster_leases.push(crate::api::LanLease {
                        name: name.clone(), cidr: cidr.clone(), address, nat: *nat, mtu: Some(*mtu),
                    });
                    continue;
                }
            }
            let (_, first, end) = crate::net::network_range(cidr)?;
            let rows = tx.query(
                "SELECT host(address) FROM remu_cluster_network_lease WHERE cluster=$1 AND network=$2",
                &[&self.0.name,name],
            ).await?;
            let used: HashSet<u32> = rows
                .into_iter()
                .map(|row| {
                    let ip: String = row.get(0);
                    ip.parse::<Ipv4Addr>().map(u32::from)
                })
                .collect::<Result<_, _>>()?;
            let range = u32::from(first)..u32::from(end);
            let address = if let Some(saved) = saved {
                let ip = u32::from(saved);
                if !range.contains(&ip) || used.contains(&ip) {
                    return Ok(Reservation::NetworkUnavailable(format!(
                        "snapshot address {saved} on LAN {name} is unavailable"
                    )));
                }
                Some(saved)
            } else {
                range
                    .into_iter()
                    .find(|address| !used.contains(address))
                    .map(Ipv4Addr::from)
            };
            let Some(address) = address else {
                return Ok(Reservation::NetworkUnavailable(format!(
                    "LAN {name} has no free IPv4 addresses"
                )));
            };
            tx.execute(
                "INSERT INTO remu_cluster_network_lease(cluster,network,vm_id,nic_index,address)
                VALUES($1,$2,$3,$4,NULLIF($5,'')::inet)",
                &[
                    &self.0.name,
                    name,
                    &guest.id,
                    &(index as i32),
                    &address.to_string(),
                ],
            )
            .await?;
            dispatch_request.lans.push(crate::api::LanAttachment {
                name: name.clone(),
                cidr: cidr.clone(),
                nat: *nat,
            });
            dispatch_request.cluster_leases.push(crate::api::LanLease {
                name: name.clone(),
                cidr: cidr.clone(),
                address,
                nat: *nat,
                mtu: Some(*mtu),
            });
        }
        guest.lan = dispatch_request.cluster_leases.first().cloned();
        guest.lans = dispatch_request.cluster_leases.clone();
        if restart_id.is_some() {
            tx.execute(
                "UPDATE remu_cluster_vm SET request=$3,guest=$4,reserve_bytes=$5,instance=$6,desired='running',observed=false,restart_cleanup=true,sample_after=clock_timestamp(),next_attempt=clock_timestamp(),request_key=NULL,source_request=$7 WHERE cluster=$1 AND id=$2",
                &[&self.0.name, &guest.id, &serde_json::to_value(&dispatch_request)?,
                  &serde_json::to_value(&guest)?, &(disk.reserve_bytes as i64), &sample.instance, &payload],
            ).await?;
            tx.execute("UPDATE remu_access_resource SET pending=true WHERE cluster=$1 AND kind='vm' AND resource_key=$2", &[&self.0.name, &guest.id]).await?;
        } else {
            // Only the controller can derive these from a copied container disk.
            // Explicitly requested boot files still require artifact authorization.
            let runtime = original
                .filter(|source| !source.source_node.is_empty())
                .and_then(|source| source.boot.as_ref())
                .filter(|source| {
                    source.architecture == crate::api::Architecture::Aarch64
                        && source.kernel.is_empty() && source.initrd.is_empty()
                        && disk_artifact(&boot.kernel).is_some()
                        && disk_artifact(&boot.initrd).is_some()
                })
                .map(|_| vec![&boot.kernel, &boot.initrd]);
            tx.execute(
            "INSERT INTO remu_cluster_vm(cluster,id,node,name,request,guest,reserve_bytes,instance,request_key,requested_node,source_request,container_runtime)
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)",
            &[
                &self.0.name,
                &guest.id,
                &node.endpoint.name,
                &guest.name,
                &serde_json::to_value(&dispatch_request)?,
                &serde_json::to_value(&guest)?,
                &(disk.reserve_bytes as i64),
                &sample.instance,
                &request_key,
                &target,
                &payload,
                &runtime,
            ],
        )
        .await?;
        }
        if let Err(error) = routes::access::check_boot_artifacts(
            &tx, &self.0.name, boot, Some(&node.endpoint.name), Some(("vm", &guest.id)),
        ).await {
            return Ok(Reservation::AccessDenied(error));
        }
        if let Some((name, index)) = group {
            tx.execute(
                "INSERT INTO remu_cluster_service_member
                (cluster,group_name,vm_id,member_index,revision)
                 SELECT $1,$2,$3,$4,COALESCE(target_revision,active_revision)
                 FROM remu_cluster_service_group WHERE cluster=$1 AND name=$2",
                &[&self.0.name, &name, &guest.id, &index],
            )
            .await?;
        }
        tx.commit().await?;
        self.0.dispatch_wake.notify_one();
        Ok(Reservation::Guest(guest))
    }

    pub(super) async fn dispatch(self) {
        loop {
            // Local requests wake the dispatcher on commit. Keep a bounded
            // recovery scan for other controllers, delayed retries and crashes.
            let delay = match self.dispatch_one().await {
                Ok(true) => Duration::from_millis(150),
                Ok(false) => Duration::from_secs(2),
                Err(error) => {
                    eprintln!("cluster VM dispatch: {error:#}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = self.0.dispatch_wake.notified() => {}
            }
        }
    }

    async fn dispatch_one(&self) -> Result<bool> {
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
                   RETURNING vm.id,vm.request,vm.guest,vm.instance,n.name,n.url,n.token,vm.desired,
                             vm.source_request->>'snapshot_template_id',vm.restart_cleanup",
                &[&self.0.name],
            ).await?
        };
        let Some(row) = row else { return Ok(false) };
        self.dispatch_job(row).await?;
        Ok(true)
    }

    async fn dispatch_job(&self, row: Row) -> Result<()> {
        let endpoint = Endpoint {
            name: row.get(4),
            url: row.get(5),
            token: row.get(6),
            underlay_ip: None,
        };
        let id: String = row.get(0);
        let Some(_operation) = routes::access::operations::try_lock(self, "vm", &id).await? else {
            return Ok(());
        };
        // Another controller can have settled this job while this one was
        // waiting for the resource lock. Re-read the current dispatch state.
        let (observed, desired, restart_cleanup) = {
            let slot = self.db().await?;
            let Some(current) = slot.as_ref().unwrap().query_opt(
                "SELECT observed,desired,restart_cleanup FROM remu_cluster_vm WHERE cluster=$1 AND id=$2 AND request=$3 AND instance=$4",
                &[&self.0.name, &id, &row.get::<_, Value>(1), &row.get::<_, String>(3)],
            ).await? else { return Ok(()) };
            (
                current.get::<_, bool>(0),
                current.get::<_, String>(1),
                current.get::<_, bool>(2),
            )
        };
        if desired == "stopped" {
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
        if observed {
            return Ok(());
        }
        let stored_request: Value = row.get(1);
        let instance: String = row.get(3);
        if restart_cleanup {
            let reply = self
                .node_request(
                    endpoint.clone(),
                    Method::DELETE,
                    format!("/v1/vms/{id}"),
                    Bytes::new(),
                    Some((id.clone(), instance.clone())),
                )
                .await?;
            if !matches!(reply.status, StatusCode::NO_CONTENT | StatusCode::NOT_FOUND) {
                return Ok(());
            }
            let slot = self.db().await?;
            let updated = slot.as_ref().unwrap().execute(
                "UPDATE remu_cluster_vm SET restart_cleanup=false,sample_after=clock_timestamp() WHERE cluster=$1 AND id=$2 AND request=$3 AND instance=$4 AND NOT observed AND restart_cleanup",
                &[&self.0.name, &id, &stored_request, &instance],
            ).await?;
            if updated == 0 {
                return Ok(());
            }
        }
        let mut request = stored_request.clone();
        let source = request["boot"]["disk"]
            .as_str()
            .filter(|disk| disk_artifact(disk).is_some())
            .filter(|_| request["template_disk"].as_bool() != Some(true));
        // Recoveries can dispatch reservations written before the group policy
        // was enabled. Settle denied starts through the normal failure path.
        let authorization = {
            let slot = self.read_db().await?;
            let boot = serde_json::from_value(request["boot"].clone())?;
            routes::access::check_boot_artifacts(
                slot.client(), &self.0.name, &boot, Some(&endpoint.name), Some(("vm", &id)),
            ).await
        };
        let disk_error = if let Err(error) = authorization {
            if error.0 != StatusCode::FORBIDDEN {
                return Ok(());
            }
            Some(NodeReply {
                status: StatusCode::BAD_REQUEST,
                headers: Default::default(),
                body: serde_json::to_vec(&serde_json::json!({"error": error.1}))?,
            })
        } else if let Some(source) = source {
            let copy = DiskCopy {
                vm: id.clone(),
                source: source.to_owned(),
                snapshot_id: row.get(8),
            };
            let Ok(reply) = self
                .node_request(
                    endpoint.clone(),
                    Method::POST,
                    "/v1/node/artifacts/disk-copy".into(),
                    Bytes::from(serde_json::to_vec(&copy)?),
                    None,
                )
                .await
            else {
                return Ok(());
            };
            if reply.status.is_success() {
                let disk: WritableDisk = serde_json::from_slice(&reply.body)?;
                request["boot"]["disk"] = serde_json::to_value(&disk.path)?;
                let mut slot = self.db().await?;
                let tx = slot.as_mut().unwrap().transaction().await?;
                self.lock(&tx).await?;
                let updated = tx
                    .execute(
                        "UPDATE remu_cluster_vm SET request=$5
                     WHERE cluster=$1 AND id=$2 AND instance=$3 AND request=$4
                       AND NOT observed AND desired='running'",
                        &[&self.0.name, &id, &instance, &stored_request, &request],
                    )
                    .await?;
                if updated == 0 {
                    return Ok(());
                }
                let old_key = format!("{}/{}", endpoint.name, id);
                if tx.query_opt("SELECT 1 FROM remu_access_resource WHERE cluster=$1 AND kind='raw' AND resource_key=$2 AND reference IS NULL",&[&self.0.name,&old_key]).await?.is_some() {
                    let filename=disk.path.file_stem().and_then(|name|name.to_str()).context("invalid writable volume name")?;
                    let new_key=format!("{}/{filename}",endpoint.name);
                    let path=disk.path.to_str().context("invalid writable volume path")?;
                    tx.execute("DELETE FROM remu_access_dependency WHERE cluster=$1 AND consumer_kind='vm' AND consumer_key=$2 AND target_kind='raw' AND target_key=$3",&[&self.0.name,&id,&old_key]).await?;
                    tx.execute("DELETE FROM remu_access_operation WHERE cluster=$1 AND kind='raw' AND resource_key=$2",&[&self.0.name,&old_key]).await?;
                    tx.execute("UPDATE remu_access_resource SET resource_key=$3,reference=$4,pending=false WHERE cluster=$1 AND kind='raw' AND resource_key=$2",&[&self.0.name,&old_key,&new_key,&path]).await?;
                    tx.execute("INSERT INTO remu_access_dependency(cluster,consumer_kind,consumer_key,target_kind,target_key) VALUES($1,'vm',$2,'raw',$3) ON CONFLICT DO NOTHING",&[&self.0.name,&id,&new_key]).await?;
                }
                tx.commit().await?;
                None
            } else {
                Some(reply)
            }
        } else {
            None
        };
        let reply = if let Some(error) = disk_error {
            Ok(error)
        } else {
            self.node_request(
                endpoint.clone(),
                Method::POST,
                "/v1/vms".into(),
                Bytes::from(serde_json::to_vec(&request)?),
                Some((id.clone(), instance)),
            )
            .await
        };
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
        let disk_observed = reply.status.is_success() && guest.disk_bytes.is_some();
        let expected: Guest = serde_json::from_value(row.get(2))?;
        guest.node = expected.node;
        guest.disk_bytes = guest.disk_bytes.or(expected.disk_bytes);
        let mut slot = self.db().await?;
        let tx = slot.as_mut().unwrap().transaction().await?;
        self.lock(&tx).await?;
        let updated = tx
            .execute(
                "UPDATE remu_cluster_vm SET observed=true,guest=$3
             WHERE cluster=$1 AND id=$2 AND NOT observed AND request=$4",
                &[&self.0.name, &id, &serde_json::to_value(&guest)?, &request],
            )
            .await?;
        if updated != 0 {
            tx.execute("UPDATE remu_access_resource SET pending=false WHERE cluster=$1 AND kind='vm' AND resource_key=$2 AND NOT deleting AND NOT EXISTS(SELECT 1 FROM remu_access_operation o WHERE o.cluster=$1 AND o.kind='vm' AND o.resource_key=$2)", &[&self.0.name,&id]).await?;
            if disk_observed {
                self.settle_inline_root(&tx, &id).await?;
            }
        }
        if updated != 0 && guest.state.finished() {
            self.release_leases(&tx, &id).await?;
        }
        tx.commit().await?;
        drop(slot);
        if updated != 0 && !guest.state.finished() {
            self.watch_service_start(endpoint, id).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_observation_survives_legacy_controller_sample() -> Result<()> {
        let endpoint = Endpoint {
            name: "node-b".into(),
            url: "http://127.0.0.1:18081".into(),
            token: "test".into(),
            underlay_ip: None,
        };
        let mut observation = GpuObservation {
            endpoint: endpoint.clone(),
            instance: "instance".into(),
            observed_at: Instant::now(),
            devices: Vec::new(),
            dxg_proxy_available: true,
            gpu_proxy: Some(crate::gpu::ProxyInfo {
                backend: crate::gpu::ProxyBackend::Cuda,
                cuda: None,
            }),
        };
        let mut legacy = serde_json::json!({"instance": "instance"});
        observation.apply(&endpoint, &mut legacy)?;
        assert_eq!(legacy["dxg_proxy_available"], true);
        assert_eq!(legacy["gpu_devices"], serde_json::json!([]));
        assert_eq!(legacy["gpu_proxy"]["backend"], "cuda");

        let mut updated = serde_json::json!({"instance": "instance", "dxg_proxy_available": false, "gpu_proxy": null});
        observation.apply(&endpoint, &mut updated)?;
        assert_eq!(updated["dxg_proxy_available"], false);
        assert!(updated["gpu_proxy"].is_null());

        let mut restarted = serde_json::json!({"instance": "new-instance"});
        observation.apply(&endpoint, &mut restarted)?;
        assert!(restarted.get("dxg_proxy_available").is_none());

        let mut changed_endpoint = endpoint.clone();
        changed_endpoint.token = "new-token".into();
        let mut legacy = serde_json::json!({"instance": "instance"});
        observation.apply(&changed_endpoint, &mut legacy)?;
        assert!(legacy.get("dxg_proxy_available").is_none());

        observation.observed_at -= Duration::from_secs(15);
        observation.apply(&endpoint, &mut legacy)?;
        assert!(legacy.get("dxg_proxy_available").is_none());
        Ok(())
    }

    #[test]
    fn dxg_remains_available_with_running_gpu_vms() -> Result<()> {
        let guest: Guest = serde_json::from_value(serde_json::json!({
            "id": "vm-sharing",
            "name": "gpu-sharing",
            "state": "running",
            "dxg_proxy": true,
            "cpus": 2,
            "memory_mib": 4096
        }))?;
        let tracked = [TrackedVm {
            guest: guest.clone(),
            node: "node-b".into(),
            observed: true,
            reserve_bytes: 0,
        }];
        let mut node = StoredNode {
            endpoint: Endpoint {
                name: "node-b".into(),
                url: "http://127.0.0.1:8081".into(),
                token: "test".into(),
                underlay_ip: None,
            },
            sample: Some(NodeSample {
                architecture: crate::api::Architecture::X86_64,
                instance: "instance".into(),
                container_vms: true,
                network_only: false,
                vm_disabled: false,
                raw_boot_targets: Default::default(),
                total: Resources {
                    cpus: 8,
                    memory_mib: 16384,
                    disk_bytes: 1 << 30,
                },
                memory_available_mib: 12288,
                disk_free_bytes: 1 << 30,
                guests: vec![guest],
                gpu_devices: Vec::new(),
                dxg_proxy_available: true,
                gpu_proxy: None,
                forwards: Vec::new(),
            }),
            fresh: true,
            seen: Some(0),
            network_ready: true,
            ingress_bind_ip: Ipv4Addr::LOCALHOST,
        };
        let status = node.status(&tracked);
        assert!(status.dxg_proxy_available);
        assert_eq!(status.available.memory_mib, 12288);
        node.fresh = false;
        assert!(!node.status(&tracked).dxg_proxy_available);
        node.fresh = true;
        node.sample.as_mut().unwrap().dxg_proxy_available = false;
        assert!(!node.status(&tracked).dxg_proxy_available);
        Ok(())
    }

    #[tokio::test]
    async fn cluster_ipam_reserves_unique_addresses_and_retries() -> Result<()> {
        let Ok(database) = std::env::var("REMU_DATABASE_URL") else {
            return Ok(());
        };
        let name = format!("ipam-{}", api::random_id()?);
        let controller = Controller(Arc::new(Inner {
            name: name.clone(),
            default_network_mtu: 1450,
            token: "test".into(),
            database: database.parse()?,
            client: Mutex::new(None),
            read_pool: ReadPool::new(),
            gpu_observations: Default::default(),
            local_iso_node: None,
            ingress: crate::cluster::ingress::Ingress::new(Ipv4Addr::LOCALHOST.into())?,
            dispatch_wake: Default::default(),
            agent: ureq::Agent::config_builder()
                .proxy(None)
                .build()
                .new_agent(),
            hotplug_agent: ureq::Agent::config_builder()
                .proxy(None)
                .build()
                .new_agent(),
            artifact_agent: ureq::Agent::config_builder()
                .proxy(None)
                .build()
                .new_agent(),
        }));
        controller.init().await?;
        {
            let slot = controller.db().await?;
            let client = slot.as_ref().unwrap();
            let sample = NodeSample {
                architecture: crate::api::Architecture::X86_64,
                gpu_devices: Vec::new(),
                dxg_proxy_available: false,
                gpu_proxy: None,
                instance: "instance".into(),
                container_vms: true,
                network_only: false,
                vm_disabled: false,
                raw_boot_targets: Default::default(),
                total: Resources {
                    cpus: 4,
                    memory_mib: 4096,
                    disk_bytes: 1 << 30,
                },
                memory_available_mib: 4096,
                disk_free_bytes: 1 << 30,
                guests: Vec::new(),
                forwards: Vec::new(),
            };
            client.execute("INSERT INTO remu_cluster_node(cluster,name,url,token,sample,observed_at,underlay_ip)
                VALUES($1,'node','http://127.0.0.1:1','test',$2,clock_timestamp(),'10.1.0.1')",
                &[&name,&serde_json::to_value(sample)?]).await?;
            client
                .execute(
                    "INSERT INTO remu_cluster_network(cluster,name,vni,mtu,cidr)
                VALUES($1,'app',2,1450,'10.77.0.0/24')",
                    &[&name],
                )
                .await?;
            client.execute("INSERT INTO remu_cluster_node_network(cluster,node,network,ready,applied_generation,instance)
                VALUES($1,'node','app',true,1,'instance')", &[&name]).await?;
        }
        assert!(!controller.dispatch_one().await?, "empty queue should use the idle delay");
        let request = Request {
            name: "web".into(),
            boot: Some(crate::api::Boot::default()),
            network: "lan".into(),
            lan: "app".into(),
            ..Request::default()
        };
        let candidates = vec![("node".into(), "instance".into(), DiskDemand::default())];
        let first = match controller
            .reserve(
                request.clone(),
                &candidates,
                Some("retry"),
                None,
                None,
                None,
                None,
            )
            .await?
        {
            Reservation::Guest(guest) => guest,
            _ => anyhow::bail!("first VM was not reserved"),
        };
        let retried = match controller
            .reserve(
                request.clone(),
                &candidates,
                Some("retry"),
                None,
                None,
                None,
                None,
            )
            .await?
        {
            Reservation::Guest(guest) => guest,
            _ => anyhow::bail!("retry was not found"),
        };
        assert_eq!(first.id, retried.id);
        let second = match controller
            .reserve(
                Request {
                    name: "web-2".into(),
                    ..request
                },
                &candidates,
                None,
                None,
                None,
                None,
                None,
            )
            .await?
        {
            Reservation::Guest(guest) => guest,
            _ => anyhow::bail!("second VM was not reserved"),
        };
        assert_eq!(
            first.lan.as_ref().unwrap().address,
            "10.77.0.2".parse::<Ipv4Addr>()?
        );
        assert_eq!(
            second.lan.as_ref().unwrap().address,
            "10.77.0.3".parse::<Ipv4Addr>()?
        );
        // Existing members use the reserved LAN addresses without taking ownership of the VMs.
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("authorization", "Bearer test".parse()?);
        let mut config: ServiceGroupConfig = serde_json::from_value(serde_json::json!({
            "name":"selected", "lan":"app", "guest_port":8080, "vm_ids":[first.id,second.id]
        }))?;
        let state = axum::extract::State(controller.clone());
        let (_, axum::Json(created)) = routes::service_group_create(
            state.clone(), headers.clone(), axum::Json(config.clone())
        ).await.map_err(|e| anyhow::anyhow!(e.1))?;
        assert_eq!(created.members.len(), 2);
        let scale = |body: serde_json::Value| {
            use tower::ServiceExt;
            let router = routes::router(controller.clone());
            async move {
                let request = axum::http::Request::put("/v1/service-groups/selected/scale")
                    .header("authorization", "Bearer test")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body.to_string())).unwrap();
                router.oneshot(request).await.unwrap().status()
            }
        };
        assert_eq!(scale(serde_json::json!({"replicas":2,"expected_generation":created.policy_generation})).await,
            StatusCode::CONFLICT);
        config.expected_generation = Some(created.policy_generation);
        // A successful probe cannot publish a starting or draining VM.
        controller.set_member_ready(&created.config, &first.id, true).await?;
        {
            let slot = controller.db().await?;
            let client = slot.as_ref().unwrap();
            let ready = client.query_one("SELECT ready FROM remu_cluster_service_member
                WHERE cluster=$1 AND group_name='selected' AND vm_id=$2", &[&name, &first.id]).await?;
            assert!(!ready.get::<_, bool>(0));
            client.execute("UPDATE remu_cluster_vm SET observed=true,
                guest=jsonb_set(guest,'{state}','\"running\"') WHERE cluster=$1 AND id=$2",
                &[&name, &first.id]).await?;
        }
        controller.set_member_ready(&created.config, &first.id, true).await?;
        {
            let slot = controller.db().await?;
            let ready = slot.as_ref().unwrap().query_one("SELECT ready FROM remu_cluster_service_member
                WHERE cluster=$1 AND group_name='selected' AND vm_id=$2", &[&name, &first.id]).await?;
            assert!(ready.get::<_, bool>(0));
        }
        let path = || axum::extract::Path("selected".to_owned());
        let mut invalid = config.clone();
        invalid.lan = "default".into();
        assert!(routes::service_group_update(state.clone(), headers.clone(), path(), axum::Json(invalid)).await.is_err());
        config.vm_ids = Some(vec![second.id.clone()]);
        let axum::Json(updated) = routes::service_group_update(
            state.clone(), headers.clone(), path(), axum::Json(config)
        ).await.map_err(|e| anyhow::anyhow!(e.1))?;
        assert_eq!(updated.members.len(), 1);
        assert_eq!(updated.members[0].vm_id, second.id);
        {
            let slot = controller.db().await?;
            slot.as_ref().unwrap().execute("UPDATE remu_cluster_vm SET desired='stopped',
                guest=jsonb_set(guest,'{state}','\"stopped\"'),observed=true WHERE cluster=$1 AND id=$2",
                &[&name,&second.id]).await?;
        }
        controller.reconcile_group_once().await?;
        let clone: ServiceGroupConfig = serde_json::from_value(serde_json::json!({
            "name":"selected", "lan":"app", "guest_port":8080, "source_vm_id":second.id,
            "expected_generation":updated.policy_generation,
            "autoscale":{"min":2,"max":8,"connections_per_second":1,"cpu_target_percent":67,"scale_in_delay_secs":90}
        }))?;
        let axum::Json(converted) = routes::service_group_update(
            state.clone(), headers.clone(), path(), axum::Json(clone.clone())
        ).await.map_err(|e| anyhow::anyhow!(e.1))?;
        assert!(converted.members.is_empty());
        assert_eq!(converted.config.source_node, "node");
        assert_eq!(converted.snapshot_phase.as_deref(), Some("warming"));
        let show = || routes::service_group_show(state.clone(), headers.clone(), path());
        let initial = converted.policy_generation;
        assert_eq!(scale(serde_json::json!({"replicas":4,"expected_generation":initial})).await,
            StatusCode::ACCEPTED);
        let fixed = show().await.map_err(|e| anyhow::anyhow!(e.1))?.0;
        assert_eq!((fixed.config.autoscale.min, fixed.config.autoscale.max), (4, 4));
        assert!(fixed.policy_generation > initial);
        assert_eq!(serde_json::to_value(fixed.saved_autoscale)?, serde_json::to_value(&converted.config.autoscale)?);
        assert_eq!(scale(serde_json::json!({"replicas":6,"expected_generation":initial})).await,
            StatusCode::CONFLICT);
        let mut stale = clone.clone();
        stale.expected_generation = Some(initial);
        assert!(routes::service_group_update(state.clone(), headers.clone(), path(), axum::Json(stale)).await.is_err());
        assert_eq!(scale(serde_json::json!({"mode":"auto","expected_generation":fixed.policy_generation})).await,
            StatusCode::ACCEPTED);
        let restored = show().await.map_err(|e| anyhow::anyhow!(e.1))?.0;
        assert_eq!(serde_json::to_value(restored.config.autoscale)?, serde_json::to_value(&converted.config.autoscale)?);
        assert!(restored.saved_autoscale.is_none());
        assert_eq!(scale(serde_json::json!({"replicas":129})).await, StatusCode::BAD_REQUEST);
        let simultaneous = |replicas: u16| scale(serde_json::json!({
            "replicas":replicas, "expected_generation":restored.policy_generation
        }));
        let (first_write, second_write) = tokio::join!(simultaneous(3), simultaneous(5));
        assert!(matches!((first_write, second_write),
            (StatusCode::ACCEPTED, StatusCode::CONFLICT) | (StatusCode::CONFLICT, StatusCode::ACCEPTED)));
        let latest = show().await.map_err(|e| anyhow::anyhow!(e.1))?.0;
        let mut edit = clone.clone();
        edit.expected_generation = Some(latest.policy_generation);
        edit.autoscale = latest.config.autoscale;
        edit.guest_port = 8081;
        let edited = routes::service_group_update(state.clone(), headers.clone(), path(), axum::Json(edit))
            .await.map_err(|e| anyhow::anyhow!(e.1))?.0;
        assert_eq!(edited.saved_autoscale.unwrap().cpu_target_percent, 67);
        assert_eq!(scale(serde_json::json!({"replicas":1})).await, StatusCode::ACCEPTED);
        assert_eq!(scale(serde_json::json!({"replicas":0})).await, StatusCode::ACCEPTED);
        let zero = show().await.map_err(|e| anyhow::anyhow!(e.1))?.0;
        assert_eq!(zero.config.autoscale.max, 0);
        assert_eq!(zero.saved_autoscale.unwrap().max, 8);
        let mut changed = clone;
        changed.expected_generation = Some(zero.policy_generation);
        changed.source_vm_id = Some(first.id.clone());
        assert!(routes::service_group_update(state.clone(), headers.clone(), path(), axum::Json(changed)).await.is_err());
        let status = routes::service_group_delete(state, headers, axum::extract::Path("selected".into()))
            .await.map_err(|e| anyhow::anyhow!(e.1))?;
        assert_eq!(status, StatusCode::NO_CONTENT);
        {
            let slot = controller.db().await?;
            let client = slot.as_ref().unwrap();
            assert_eq!(client.query_one("SELECT count(*) FROM remu_cluster_vm WHERE cluster=$1",
                &[&name]).await?.get::<_, i64>(0), 2);
            client
                .execute(
                    "DELETE FROM remu_cluster_network_lease WHERE cluster=$1",
                    &[&name],
                )
                .await?;
            client
                .execute("DELETE FROM remu_cluster_vm WHERE cluster=$1", &[&name])
                .await?;
            client
                .execute(
                    "DELETE FROM remu_cluster_node_network WHERE cluster=$1",
                    &[&name],
                )
                .await?;
            client
                .execute(
                    "DELETE FROM remu_cluster_network WHERE cluster=$1",
                    &[&name],
                )
                .await?;
            client
                .execute("DELETE FROM remu_cluster_node WHERE cluster=$1", &[&name])
                .await?;
            client
                .execute("DELETE FROM remu_access_audit WHERE cluster=$1", &[&name])
                .await?;
            client
                .execute("DELETE FROM remu_cluster WHERE name=$1", &[&name])
                .await?;
        }
        Ok(())
    }
}
