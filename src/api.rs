use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;

pub const LISTEN: &str = "127.0.0.1:8080";
pub const ROOT: &str = "remu-snapshots";
pub const TOKEN: &str = "remu-snapshots/api.token";
pub const CONSOLE_OFFSET: &str = "X-Remu-Console-Offset";
pub const CONSOLE_INPUT_LIMIT: usize = 4096;
pub const CONSOLE_FRAME_LIMIT: usize = (64 << 10) + 40;
pub(crate) const SCREEN_WHEEL_HEADER: &str = "x-remu-screen-wheel";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConsoleRead {
    #[serde(default)]
    pub offset: u64,
    #[serde(default)]
    pub port: u8,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConsoleCursor {
    #[serde(default)]
    pub offset: u64,
    #[serde(default)]
    pub stream: String,
    #[serde(default)]
    pub port: u8,
}

impl ConsoleCursor {
    pub fn valid(&self) -> bool {
        self.port <= 1
            && (self.stream.is_empty()
                || (self.stream.len() == 32
                    && self.stream.bytes().all(|byte| byte.is_ascii_hexdigit())))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateOverlay<S> {
    pub source: S,
    pub size_bytes: Option<u64>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum OverlaySource {
    Raw { name: String },
    Snapshot { id: String, node: String },
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum NodeOverlaySource {
    Raw { name: String },
    Snapshot { id: String, sha256: String },
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum DockerArchitecture {
    #[default]
    Amd64,
    Arm64,
}

impl DockerArchitecture {
    pub(crate) fn platform(self) -> &'static str {
        match self {
            Self::Amd64 => "amd64",
            Self::Arm64 => "arm64",
        }
    }

    pub(crate) fn guest(self) -> Architecture {
        match self {
            Self::Amd64 => Architecture::X86_64,
            Self::Arm64 => Architecture::Aarch64,
        }
    }

    fn is_default(&self) -> bool {
        *self == Self::Amd64
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateDockerRaw {
    pub image: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<ImageVersion>,
    #[serde(default, skip_serializing_if = "DockerArchitecture::is_default")]
    pub architecture: DockerArchitecture,
    pub size_bytes: u64,
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
}

impl CreateDockerRaw {
    pub(crate) fn valid(&self) -> bool {
        Self::valid_image(&self.image)
            && (512..=crate::disk::MAX_DISK).contains(&self.size_bytes)
            && self.size_bytes % 512 == 0
            && self.env.iter().all(|(key, value)| {
                !key.is_empty() && !key.contains(['=', '\0']) && !value.contains('\0')
            })
    }

    pub(crate) fn valid_image(image: &str) -> bool {
        (1..=512).contains(&image.len())
            && !image.starts_with('-')
            && !image.contains("://")
            && image
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-:/@[]".contains(&byte))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DockerImageReference {
    pub image: String,
    #[serde(default, skip_serializing_if = "DockerArchitecture::is_default")]
    pub architecture: DockerArchitecture,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedImage {
    pub requested: String,
    pub repository: String,
    pub architecture: DockerArchitecture,
    pub manifest_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_digest: Option<String>,
    pub reference: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ImageVersion {
    pub image_version_id: String,
    pub resolved_image: ResolvedImage,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct DockerImageSettings {
    pub env: ContainerEnv,
    pub autostart: Autostart,
    pub resolved_image: ResolvedImage,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConsoleSize {
    pub stream: String,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BootProfileRequest {
    pub disk: String,
    pub extract: bool,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct BootProfileResult {
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(transparent)]
pub struct ContainerEnv(pub std::collections::BTreeMap<String, String>);

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ContainerDiskEnv {
    pub disk: String,
}

impl std::fmt::Debug for ContainerEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContainerEnv")
            .field("count", &self.0.len())
            .finish()
    }
}

impl ContainerEnv {
    pub(crate) fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.0.iter().all(|(name, value)| !name.is_empty()
                && !name.contains(['=', '\0'])
                && !value.contains('\0')),
            "invalid container environment variable name or value"
        );
        anyhow::ensure!(
            self.0
                .iter()
                .map(|(name, value)| name.len() + value.len() + 2)
                .sum::<usize>()
                < crate::disk::container::MAX_CONFIG,
            "container environment exceeds the configuration size limit"
        );
        Ok(())
    }

    pub(crate) fn encode(&self) -> anyhow::Result<Vec<u8>> {
        self.validate()?;
        let mut data = Vec::new();
        for (name, value) in &self.0 {
            data.extend_from_slice(name.as_bytes());
            data.push(b'=');
            data.extend_from_slice(value.as_bytes());
            data.push(0);
        }
        data.push(0);
        Ok(data)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Autostart {
    pub enabled: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub restart_on_failure: bool,
    pub container: bool,
    pub entrypoint: Vec<String>,
    pub command: Vec<String>,
}

impl Autostart {
    pub(crate) fn linux_script(&self) -> String {
        let command = self
            .command
            .iter()
            .map(|arg| format!("'{}'", arg.replace('\'', "'\"'\"'")))
            .collect::<Vec<_>>()
            .join(" ");
        format!(
            "#!/bin/sh\nrestart={}\nset -- {command}\n{}",
            u8::from(self.restart_on_failure),
            include_str!("boot/autostart.sh")
        )
    }

    pub(crate) fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.container || self.entrypoint.is_empty(),
            "ENTRYPOINT requires a Docker image"
        );
        let args = self.entrypoint.iter().chain(&self.command);
        anyhow::ensure!(
            !self.enabled || args.clone().next().is_some_and(|arg| !arg.is_empty()),
            "autostart requires an executable"
        );
        anyhow::ensure!(
            args.clone().all(|arg| !arg.contains('\0'))
                && args.clone().map(|arg| arg.len() + 1).sum::<usize>()
                    < crate::disk::container::MAX_CONFIG,
            "invalid or oversized autostart command"
        );
        Ok(())
    }

    pub(crate) fn encode(&self) -> anyhow::Result<Vec<u8>> {
        self.validate()?;
        let mut data = vec![u8::from(self.enabled)];
        for arg in self.entrypoint.iter().chain(&self.command) {
            data.extend_from_slice(arg.as_bytes());
            data.push(0);
        }
        Ok(data)
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Ord, PartialOrd, PartialEq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Architecture {
    #[default]
    #[value(name = "x86_64")]
    X86_64,
    Aarch64,
}

impl Architecture {
    pub(crate) const fn native() -> Self {
        if cfg!(target_arch = "aarch64") { Self::Aarch64 } else { Self::X86_64 }
    }

    fn is_x86_64(&self) -> bool {
        *self == Self::X86_64
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Boot {
    #[serde(skip_serializing_if = "Architecture::is_x86_64")]
    pub architecture: Architecture,
    pub disk: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gpu_devices: Vec<String>,
    /// Experimental VirtIO GPU proxy (DXG or node-configured CUDA API backend).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub dxg_proxy: bool,
    /// Maximum GPU memory mapped by the DXG guest, in MiB (0 = unrestricted).
    #[serde(skip_serializing_if = "is_zero_u32")]
    pub dxg_vram_max_mib: u32,
    /// Requested WDDM local video-memory reservation, in MiB (0 = none).
    #[serde(skip_serializing_if = "is_zero_u32")]
    pub dxg_vram_fixed_mib: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub autostart: Option<Autostart>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_env: Option<ContainerEnv>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub overlay_base: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overlay_size_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub data_disks: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub shared_folder: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub file_transfer: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub guest_agent: bool,
    /// Provision the trusted node-supplied agent at boot. Device-only mode
    /// remains available for guests with a manually managed agent.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub guest_agent_install: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub shared_mount_path: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub shared_group_users: Vec<String>,
    pub disk_controller: String,
    pub create_disk_gib: u16,
    pub cdrom: String,
    pub seed: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cloud_init: Option<CloudInit>,
    pub order: String,
    pub firmware: String,
    pub bios: String,
    pub kernel: String,
    pub initrd: String,
    pub append: String,
    pub fast_boot: bool,
    pub memory_mib: u32,
    pub cpus: u8,
    pub nic: String,
    pub no_network: bool,
    pub free_page_reporting: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub memory_stats: bool,
    pub debug_firmware: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub serial_log: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub graphics: bool,
    pub vram_mib: u16,
    pub max_width: u16,
    pub max_height: u16,
}

impl Default for Boot {
    fn default() -> Self {
        Self {
            architecture: Architecture::X86_64,
            disk: String::new(),
            gpu_devices: Vec::new(),
            dxg_proxy: false,
            dxg_vram_max_mib: 0,
            dxg_vram_fixed_mib: 0,
            autostart: None,
            container_env: None,
            overlay_base: String::new(),
            overlay_size_bytes: None,
            data_disks: Vec::new(),
            shared_folder: String::new(),
            file_transfer: false,
            guest_agent: false,
            guest_agent_install: false,
            shared_mount_path: String::new(),
            shared_group_users: Vec::new(),
            disk_controller: "ide".into(),
            create_disk_gib: 0,
            cdrom: String::new(),
            seed: String::new(),
            cloud_init: None,
            order: "disk".into(),
            firmware: "bios".into(),
            bios: String::new(),
            kernel: String::new(),
            initrd: String::new(),
            append: String::new(),
            fast_boot: false,
            memory_mib: 2048,
            cpus: 1,
            nic: "rtl8139".into(),
            no_network: false,
            free_page_reporting: false,
            memory_stats: false,
            debug_firmware: false,
            serial_log: false,
            graphics: false,
            vram_mib: 16,
            max_width: 1920,
            max_height: 1080,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CloudInit {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub password_hash: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ssh_public_key: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ssh_password_auth: bool,
}

impl std::fmt::Debug for CloudInit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudInit")
            .field("password_configured", &!self.password_hash.is_empty())
            .field("ssh_key_configured", &!self.ssh_public_key.is_empty())
            .field("ssh_password_auth", &self.ssh_password_auth)
            .finish()
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VmType {
    #[default]
    Vm,
    Container,
}

impl VmType {
    fn is_vm(&self) -> bool {
        *self == Self::Vm
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Request {
    pub name: String,
    #[serde(skip_serializing_if = "VmType::is_vm")]
    pub vm_type: VmType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_version: Option<ImageVersion>,
    pub boot: Option<Boot>,
    pub snapshot_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub snapshot_template_id: String,
    /// Restore full CUDA execution state into a new, isolated VM from a local
    /// snapshot template. The controller passes the source snapshot ID to the node.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub snapshot_memory_clone: bool,
    /// Internal service-group restore of a shared, local execution snapshot.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub service_snapshot_clone: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub source_node: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore_clock: Option<RestoreClock>,
    pub network: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub lan: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub lan_cidr: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub lan_nat: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub lans: Vec<LanAttachment>,
    pub bridge_interface: String,
    pub bridge_link: String,
    pub bridge_key: String,
    pub bridge_helper: String,
    pub hostfwd: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cluster_leases: Vec<LanLease>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub template_disk: bool,
    pub exit_on_reboot: bool,
}

pub const ROUTERS_PATH: &str = "/v1/routers";

pub(crate) fn valid_health_path(path: &str) -> bool {
    path.starts_with('/') && path.len() <= 2048 && path.bytes().all(|byte| byte.is_ascii_graphic())
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RouterConfig {
    pub name: String,
    pub interfaces: Vec<RouterInterface>,
    #[serde(default)]
    pub rules: Vec<RouterRule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_node: Option<String>,
    #[serde(default = "router_gateway_owner")]
    pub gateway_owner: bool,
}

fn router_gateway_owner() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RouterInterface {
    pub lan: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cidr: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway: Option<Ipv4Addr>,
    #[serde(default = "advertise_routes")]
    pub advertise_routes: bool,
}

fn advertise_routes() -> bool {
    true
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RouterProtocol {
    Tcp,
    Udp,
    Icmp,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RouterAction {
    Allow,
    Deny,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RouterRule {
    pub from: String,
    pub to: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
    pub protocol: RouterProtocol,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    pub action: RouterAction,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum RestoreClock {
    /// Preserve the saved RTC and kvmclock.
    Snapshot,
    /// Set the RTC to host UTC and preserve the saved kvmclock.
    #[default]
    Rtc,
    /// Set the RTC to host UTC and add elapsed host time to kvmclock.
    Realtime,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Starting,
    Running,
    Pausing,
    Paused,
    Resuming,
    Stopping,
    Stopped,
    Failed,
}

impl State {
    pub fn finished(self) -> bool {
        matches!(self, Self::Stopped | Self::Failed)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LanAttachment {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cidr: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nat: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct LanLease {
    pub name: String,
    pub cidr: String,
    pub address: Ipv4Addr,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nat: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtu: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct NetworkInterfaceStats {
    pub index: usize,
    pub network: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan: Option<String>,
    #[serde(flatten)]
    pub traffic: NetworkTraffic,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct NetworkTraffic {
    pub rx_bytes: u64,
    pub rx_packets: u64,
    pub tx_bytes: u64,
    pub tx_packets: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct NetworkStats {
    #[serde(flatten)]
    pub total: NetworkTraffic,
    pub interfaces: Vec<NetworkInterfaceStats>,
}

impl NetworkStats {
    pub(crate) fn from_interfaces(interfaces: Vec<NetworkInterfaceStats>) -> Self {
        let mut total = NetworkTraffic::default();
        for interface in &interfaces {
            let traffic = interface.traffic;
            total.rx_bytes = total.rx_bytes.saturating_add(traffic.rx_bytes);
            total.tx_bytes = total.tx_bytes.saturating_add(traffic.tx_bytes);
            total.rx_packets = total.rx_packets.saturating_add(traffic.rx_packets);
            total.tx_packets = total.tx_packets.saturating_add(traffic.tx_packets);
        }
        Self { total, interfaces }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Guest {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpu_devices: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dxg_proxy: bool,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub dxg_vram_max_mib: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub dxg_vram_fixed_mib: u32,
    #[serde(default, skip_serializing_if = "VmType::is_vm")]
    pub vm_type: VmType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_version: Option<ImageVersion>,
    pub state: State,
    #[serde(default)]
    pub can_snapshot: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub file_transfer: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub serial_log: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub graphics: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vram_mib: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_width: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_height: Option<u16>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cdrom: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unreachable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mib: Option<u32>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub memory_stats_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_allocated_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_used_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_total_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_memory_resident_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cow_ram_private_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cow_ram_pss_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan: Option<LanLease>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lans: Vec<LanLease>,
    #[serde(default)]
    pub network_stats: NetworkStats,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub reported_pages: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub snapshot_base: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotKind {
    #[default]
    Full,
    Incremental,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotState {
    Saving,
    Complete,
    Failed,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Snapshot {
    pub id: String,
    pub state: SnapshotState,
    #[serde(rename = "type")]
    pub kind: SnapshotKind,
    pub parent: String,
    pub pause_ms: u64,
    pub error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta: Option<Delta>,
    #[serde(default)]
    pub vm_id: String,
    #[serde(default)]
    pub vm_name: String,
    #[serde(default)]
    pub node: String,
    #[serde(default)]
    pub created_at_unix_ms: u64,
    #[serde(default)]
    pub stored_bytes: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cuda_memory_clone_available: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub system_managed: bool,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Delta {
    pub memory_bytes: u64,
    pub disk_bytes: u64,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

pub fn random_id() -> anyhow::Result<String> {
    use std::fmt::Write;
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|error| anyhow::anyhow!("{error}"))?;
    let mut result = String::with_capacity(32);
    for byte in bytes {
        write!(result, "{byte:02x}")?;
    }
    Ok(result)
}

pub fn valid_snapshot_id(id: &str) -> bool {
    id.strip_prefix("snap-").is_some_and(|suffix| {
        suffix.len() == 32 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}
