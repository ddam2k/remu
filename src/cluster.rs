mod artifacts;
mod db;
mod forwards;
mod groups;
mod ingress;
mod routers;
mod rollouts;
mod routes;

use crate::api::{Boot, Guest};
use anyhow::{Context, Result, ensure};
use axum::{
    body::Bytes,
    http::{HeaderMap, Method, StatusCode},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::sync::Mutex;
use tokio_postgres::{Client, Config};

pub const VM_ID_HEADER: &str = "x-remu-vm-id";
pub const INSTANCE_HEADER: &str = "x-remu-node-instance";
pub(crate) const ORDERED_FORWARD_HEADER: &str = "x-remu-ordered-forward";

pub(crate) fn valid_vm_id(id: &str) -> bool {
    id.strip_prefix("vm-")
        .is_some_and(|value| value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit()))
}

pub fn valid_name(value: &str) -> bool {
    (1..=48).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub struct Resources {
    pub cpus: u64,
    pub memory_mib: u64,
    pub disk_bytes: u64,
}

impl Resources {
    fn add(self, other: Self) -> Self {
        Self {
            cpus: self.cpus.saturating_add(other.cpus),
            memory_mib: self.memory_mib.saturating_add(other.memory_mib),
            disk_bytes: self.disk_bytes.saturating_add(other.disk_bytes),
        }
    }
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub(crate) struct DiskDemand {
    pub bytes: u64,
    pub reserve_bytes: u64,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct NodeSample {
    pub instance: String,
    #[serde(default)]
    pub architecture: crate::api::Architecture,
    #[serde(default)]
    pub container_vms: bool,
    #[serde(default)]
    pub network_only: bool,
    #[serde(default)]
    pub vm_disabled: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub raw_boot_targets: BTreeMap<crate::api::Architecture, String>,
    pub total: Resources,
    pub memory_available_mib: u64,
    pub disk_free_bytes: u64,
    pub guests: Vec<Guest>,
    #[serde(default)]
    pub gpu_devices: Vec<crate::gpu::Device>,
    #[serde(default)]
    pub dxg_proxy_available: bool,
    #[serde(default)]
    pub gpu_proxy: Option<crate::gpu::ProxyInfo>,
    #[serde(default)]
    pub forwards: Vec<crate::net::ForwardLoad>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RegisterNode {
    pub name: String,
    pub url: String,
    pub token: String,
    #[serde(default)]
    pub underlay_ip: Option<Ipv4Addr>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkApply {
    pub cluster: String,
    pub name: String,
    pub vni: u32,
    pub mtu: u32,
    pub generation: i64,
    pub local: Ipv4Addr,
    pub peers: Vec<Ipv4Addr>,
    #[serde(default)]
    pub cidr: String,
    #[serde(default)]
    pub nat_enabled: bool,
    #[serde(default)]
    pub gateway_owner: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NetworkRemove {
    pub cluster: String,
    pub name: String,
    pub vni: u32,
    pub generation: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NatConfig {
    pub enabled: bool,
    #[serde(default)]
    pub gateway_ip: Option<Ipv4Addr>,
    #[serde(default)]
    pub owner_node: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CreateNetwork {
    pub name: String,
    #[serde(default = "overlay_kind")]
    pub kind: String,
    pub cidr: String,
    #[serde(default = "default_network_mtu")]
    pub mtu: u32,
    #[serde(default)]
    pub nat: Option<NatConfig>,
}

fn default_network_mtu() -> u32 {
    1450
}

fn overlay_kind() -> String {
    "overlay".into()
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct NetworkApplied {
    pub generation: i64,
    pub peer_count: usize,
    pub bridge: String,
    pub vxlan: String,
    pub tap: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct NetworkNodeStatus {
    pub name: String,
    pub underlay_ip: Ipv4Addr,
    pub applied_generation: i64,
    pub ready: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct NetworkStatus {
    pub name: String,
    pub vni: u32,
    pub mtu: u32,
    pub desired_generation: i64,
    pub nodes: Vec<NetworkNodeStatus>,
    pub cidr: String,
    pub kind: String,
    pub nat: NatConfig,
    pub gateway_ready: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RouterNodeStatus {
    pub name: String,
    pub applied_generation: i64,
    pub ready: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ForwardApply {
    pub cluster: String,
    pub name: String,
    pub lan: String,
    pub generation: i64,
    pub bind_ip: Ipv4Addr,
    pub external_port: u16,
    pub protocol: String,
    pub targets: Vec<std::net::SocketAddrV4>,
    #[serde(default)]
    pub request_timeout_secs: u32,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ForwardDelete {
    pub cluster: String,
    pub name: String,
    pub lan: String,
    pub generation: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ForwardApplied {
    pub generation: i64,
    pub ready: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ForwardTarget {
    LanIp {
        lan: String,
        ip: Ipv4Addr,
        port: u16,
    },
    ServiceGroup {
        name: String,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkForwardConfig {
    pub name: String,
    pub protocol: String,
    pub external_port: u16,
    pub target: ForwardTarget,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct NetworkForwardNodeStatus {
    pub name: String,
    pub applied_generation: i64,
    pub ready: bool,
    pub bind_ip: Option<Ipv4Addr>,
    pub targets: Vec<std::net::SocketAddrV4>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct NetworkForwardStatus {
    #[serde(flatten)]
    pub config: NetworkForwardConfig,
    pub generation: i64,
    pub deleting: bool,
    pub nodes: Vec<NetworkForwardNodeStatus>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct NodeStatus {
    pub name: String,
    #[serde(default)]
    pub architecture: crate::api::Architecture,
    #[serde(default)]
    pub gpu_devices: Vec<crate::gpu::Device>,
    #[serde(default)]
    pub dxg_proxy_available: bool,
    #[serde(default)]
    pub gpu_proxy: Option<crate::gpu::ProxyInfo>,
    #[serde(default)]
    pub container_vms: bool,
    pub url: String,
    pub underlay_ip: Option<Ipv4Addr>,
    pub ingress_bind_ip: Ipv4Addr,
    pub network_ready: bool,
    #[serde(default)]
    pub network_only: bool,
    #[serde(default)]
    pub vm_disabled: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub raw_boot_targets: BTreeMap<crate::api::Architecture, String>,
    #[serde(default)]
    pub storage_free_bytes: u64,
    pub state: String,
    pub total: Resources,
    pub allocated: Resources,
    pub available: Resources,
    pub active_vms: usize,
    pub last_seen_unix_ms: Option<i64>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateNode {
    pub ingress_bind_ip: Ipv4Addr,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GroupAutoscale {
    pub min: u16,
    pub max: u16,
    #[serde(default)]
    pub connections_per_second: u32,
    #[serde(default)]
    pub cpu_target_percent: u8,
    #[serde(default)]
    pub memory_target_percent: u8,
    #[serde(default = "default_group_timeout")]
    pub request_timeout_secs: u32,
    #[serde(default = "default_group_timeout")]
    pub scale_in_delay_secs: u32,
}

fn default_group_timeout() -> u32 {
    120
}

impl Default for GroupAutoscale {
    fn default() -> Self {
        Self {
            min: 0,
            max: 0,
            connections_per_second: 0,
            cpu_target_percent: 0,
            memory_target_percent: 0,
            request_timeout_secs: default_group_timeout(),
            scale_in_delay_secs: default_group_timeout(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceGroupConfig {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_version_id: Option<String>,
    /// Only supplied on edits. Never persisted in the effective configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_generation: Option<i64>,
    pub lan: String,
    #[serde(default)]
    pub source_node: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_ids: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_vm_id: Option<String>,
    #[serde(default = "tcp_protocol")]
    pub protocol: String,
    pub guest_port: u16,
    #[serde(default)]
    pub snapshot_id: String,
    #[serde(default)]
    pub boot: Option<Boot>,
    #[serde(default)]
    pub readiness: Option<GroupReadiness>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub live_snapshot: bool,
    #[serde(default)]
    pub autoscale: GroupAutoscale,
}

fn tcp_protocol() -> String {
    "tcp".into()
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GroupReadiness {
    #[serde(rename = "type")]
    pub kind: String,
    pub port: u16,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub path: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ServiceGroupMember {
    pub vm_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<i64>,
    pub node: String,
    pub state: String,
    pub ready: bool,
    pub draining: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unready_seconds: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replacement_reason: Option<String>,
    pub address: Option<Ipv4Addr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cow_ram_private_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cow_ram_pss_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_allocated_bytes: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ServiceGroupStatus {
    #[serde(flatten)]
    pub config: ServiceGroupConfig,
    #[serde(default)]
    pub policy_generation: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_revision: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_revision: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_revision: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_autoscale: Option<GroupAutoscale>,
    pub members: Vec<ServiceGroupMember>,
    pub error: Option<String>,
    pub deleting: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automatic_snapshot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_vm_id: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub struct ClusterStatus {
    pub name: String,
    pub nodes: usize,
    pub ready_nodes: usize,
    pub vms: usize,
    pub active_vms: usize,
    pub available: Resources,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ceph: Option<CephSpace>,
}

#[derive(Deserialize, Serialize)]
pub struct CephSpace {
    pub total_bytes: u64,
    pub available_bytes: u64,
}

#[derive(Clone)]
struct Endpoint {
    name: String,
    url: String,
    token: String,
    underlay_ip: Option<Ipv4Addr>,
}

#[derive(Clone)]
struct Controller(Arc<Inner>);

pub struct LocalNode {
    pub registration: RegisterNode,
    pub listen: SocketAddr,
    pub shared_iso: bool,
}

struct Inner {
    name: String,
    default_network_mtu: u32,
    token: String,
    database: Config,
    client: Mutex<Option<Client>>,
    read_pool: db::ReadPool,
    gpu_observations: std::sync::Mutex<std::collections::HashMap<String, db::GpuObservation>>,
    local_iso_node: Option<Endpoint>,
    agent: ureq::Agent,
    hotplug_agent: ureq::Agent,
    artifact_agent: ureq::Agent,
    ingress: ingress::Ingress,
    dispatch_wake: tokio::sync::Notify,
}

struct NodeReply {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Controller {
    async fn node_request(
        &self,
        node: Endpoint,
        method: Method,
        path: String,
        body: Bytes,
        identity: Option<(String, String)>,
    ) -> Result<NodeReply> {
        let iso_path = path.starts_with("/v1/node/storage/iso/");
        let iso_chunk = method == Method::PUT && iso_path;
        let hotplug = path.starts_with("/v1/vms/")
            && (path.ends_with("/hotplug") || path.contains("/hotplug/") || path.ends_with("/development"));
        let agent = if hotplug {
            self.0.hotplug_agent.clone()
        } else if (iso_path
            && (iso_chunk || method == Method::POST || path.ends_with("/upload")))
            || path.starts_with("/v1/node/artifacts/")
            || path == "/v1/node/boot-profile"
            || path == "/v1/node/storage/docker-config"
            || path.starts_with("/v1/node/storage/cephfs")
            || (path.starts_with("/v1/node/storage/raw/")
                && (path.ends_with("/volumes")
                    || path.contains("/files?")
                    || path.contains("/file?")))
            || (method == Method::POST
                && path.starts_with("/v1/node/storage/raw/")
                && path.ends_with("/docker"))
        {
            self.0.artifact_agent.clone()
        } else {
            self.0.agent.clone()
        };
        tokio::task::spawn_blocking(move || {
            let url = format!("{}{path}", node.url);
            let auth = format!("Bearer {}", node.token);
            let mut response = match method {
                Method::GET => {
                    let mut request = agent.get(url).header("Authorization", auth);
                    if let Some((id, instance)) = identity {
                        request = request.header(VM_ID_HEADER, id).header(INSTANCE_HEADER, instance);
                    }
                    request.call()?
                }
                Method::OPTIONS => agent.options(url).header("Authorization", auth).call()?,
                Method::POST => {
                    let mut request = agent.post(url).header("Authorization", auth).header(
                        "Content-Type",
                        if path.ends_with("/screen/delta") {
                            "application/octet-stream"
                        } else {
                            "application/json"
                        },
                    );
                    if let Some((id, instance)) = identity {
                        request = request
                            .header(VM_ID_HEADER, id)
                            .header(INSTANCE_HEADER, instance);
                    }
                    if path.starts_with("/v1/node/network-forwards/") {
                        request = request.header(ORDERED_FORWARD_HEADER, "1");
                    }
                    request.send(body.as_ref())?
                }
                Method::PUT => agent
                    .put(url)
                    .header("Authorization", auth)
                    .header(
                        "Content-Type",
                        if iso_chunk {
                            "application/octet-stream"
                        } else {
                            "application/json"
                        },
                    )
                    .send(body.as_ref())?,
                Method::DELETE => {
                    let mut request = agent.delete(url).header("Authorization", auth);
                    if let Some((id, instance)) = identity {
                        request = request.header(VM_ID_HEADER, id).header(INSTANCE_HEADER, instance);
                    }
                    request.call()?
                }
                _ => anyhow::bail!("unsupported node method"),
            };
            Ok(NodeReply {
                status: response.status(),
                headers: response.headers().clone(),
                body: response
                    .body_mut()
                    .with_config()
                    .limit(
                        if path.ends_with("/screen") || path.ends_with("/screen/delta") {
                            40 << 20
                        } else {
                            16 << 20
                        },
                    )
                    .read_to_vec()?,
            })
        })
        .await?
    }
}

pub async fn serve(
    listen: SocketAddr,
    token_file: PathBuf,
    database: String,
    name: String,
    local: Option<LocalNode>,
    default_network_mtu: u32,
    ingress_bind: IpAddr,
) -> Result<()> {
    ensure!(
        listen.ip().is_loopback(),
        "cluster REST listener must use a loopback IP"
    );
    ensure!(valid_name(&name), "invalid cluster name");
    ensure!(
        (576..=9000).contains(&default_network_mtu),
        "default network MTU must be 576–9000"
    );
    let database: Config = database
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid PostgreSQL connection configuration"))?;
    let local_iso_node = local
        .as_ref()
        .filter(|node| node.shared_iso)
        .map(|node| Endpoint {
            name: node.registration.name.clone(),
            url: format!("http://{}", local_node_address(node.listen)),
            token: node.registration.token.clone(),
            underlay_ip: node.registration.underlay_ip,
        });
    let controller = Controller(Arc::new(Inner {
        token: crate::server::token_at(&token_file)?,
        database,
        name,
        default_network_mtu,
        client: Mutex::new(None),
        read_pool: db::ReadPool::new(),
        gpu_observations: Default::default(),
        local_iso_node,
        ingress: ingress::Ingress::new(ingress_bind)?,
        dispatch_wake: Default::default(),
        agent: ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(3)))
            .max_redirects(0)
            .proxy(None)
            .build()
            .new_agent(),
        hotplug_agent: ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(30)))
            .max_redirects(0)
            .proxy(None)
            .build()
            .new_agent(),
        artifact_agent: ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(600)))
            .max_redirects(0)
            .proxy(None)
            .build()
            .new_agent(),
    }));
    controller
        .init()
        .await
        .context("initialize cluster database")?;
    let listener = tokio::net::TcpListener::bind(listen).await?;
    if let Some(local) = local {
        routes::register_local(&controller, local.registration, local.listen).await?;
    }
    let monitor = tokio::spawn(controller.clone().monitor());
    let inventory_cache = tokio::spawn(routes::inventory_cache::refresh_loop(controller.clone()));
    let dispatch = tokio::spawn(controller.clone().dispatch());
    let groups = tokio::spawn(controller.clone().reconcile_groups_loop());
    let forwards = tokio::spawn(controller.clone().reconcile_forwards_loop());
    let ingress = tokio::spawn(controller.clone().reconcile_ingress_loop());
    let traffic = tokio::spawn(controller.clone().publish_ingress_load());
    let notifications = tokio::spawn(controller.clone().listen_for_ingress_changes());
    let access_controller = controller.clone();
    let access_operations = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(2));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            if let Err(error) = routes::access::reconcile_operations(&access_controller).await {
                eprintln!("cluster resource reconciliation: {error:#}");
            }
            if let Err(error) = routes::container_jobs::reconcile(&access_controller).await {
                eprintln!("container job reconciliation: {error:#}");
            }
        }
    });
    eprintln!(
        "remud cluster listening at http://{}",
        listener.local_addr()?
    );
    let result = axum::serve(listener, routes::router(controller.clone()))
        .with_graceful_shutdown(async {
            let mut term =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("register SIGTERM");
            tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = term.recv() => {} }
        })
        .await;
    monitor.abort();
    inventory_cache.abort();
    dispatch.abort();
    groups.abort();
    forwards.abort();
    ingress.abort();
    traffic.abort();
    notifications.abort();
    access_operations.abort();
    let _ = ingress.await;
    let _ = traffic.await;
    controller.close_ingress().await?;
    result?;
    Ok(())
}

pub fn local_node_address(mut listen: SocketAddr) -> SocketAddr {
    use std::net::{IpAddr, Ipv6Addr};
    match listen.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => listen.set_ip(Ipv4Addr::LOCALHOST.into()),
        IpAddr::V6(ip) if ip.is_unspecified() => listen.set_ip(Ipv6Addr::LOCALHOST.into()),
        _ => {}
    }
    listen
}
