use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser, Subcommand};
use remu::{
    api::{
        self, Boot, Guest, LanAttachment, Request, RouterConfig, Snapshot, SnapshotKind,
        SnapshotState, State,
    },
    boot, cluster, disk, rbd,
};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    fs,
    io::{self, IsTerminal, Read, Write},
    net::{Ipv4Addr, SocketAddrV4},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

#[derive(Parser)]
#[command(version, about = "Manage remud virtual machines")]
struct Options {
    #[arg(
        long,
        global = true,
        env = "REMU_API_URL",
        default_value = "http://127.0.0.1:8080"
    )]
    api_url: String,
    #[arg(long,global=true,env="REMU_TOKEN_FILE",default_value=api::TOKEN)]
    token_file: PathBuf,
    /// Use a personal API token issued by the management UI.
    #[arg(long, global = true, env = "REMU_USER_API")]
    user_api: bool,
    /// Group ID for resource creation and scoped listing.
    #[arg(long, global = true, env = "REMU_GROUP")]
    group: Option<String>,
    #[arg(long,global=true,value_parser=["private","group","public"],default_value="private")]
    visibility: String,
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    #[command(subcommand)]
    Vm(VmCommand),
    #[command(subcommand)]
    Node(NodeCommand),
    #[command(subcommand)]
    Network(NetworkCommand),
    #[command(subcommand)]
    Ingress(IngressCommand),
    #[command(subcommand)]
    ServiceGroup(ServiceGroupCommand),
    #[command(subcommand)]
    Image(ImageCommand),
    #[command(subcommand)]
    Cluster(ClusterCommand),
    #[command(subcommand)]
    Router(RouterCommand),
    #[command(subcommand)]
    Disk(DiskCommand),
    #[command(subcommand)]
    Group(GroupCommand),
    OvmfLicense,
}

#[derive(Subcommand)]
enum ImageCommand {
    Prepare {
        name: String,
        image: String,
        #[arg(long)]
        node: String,
        #[arg(long, default_value_t = 8)]
        size_gib: u64,
        #[arg(long, value_enum, default_value = "amd64")]
        architecture: api::DockerArchitecture,
        #[arg(long)]
        request_id: Option<String>,
    },
    List,
    Show { id: String },
    Job { id: String },
}

#[derive(Subcommand)]
enum ClusterCommand {
    Status,
}

#[derive(Subcommand)]
enum GroupCommand {
    List,
    Quota { id: String },
    Show { id: String },
    Members { id: String },
    Nodes { id: String },
    Resources { id: String },
}

#[derive(Subcommand)]
enum IngressCommand {
    Create(IngressArgs),
    Update(IngressArgs),
    List,
    Show {
        name: String,
    },
    Delete {
        name: String,
    },
    #[command(subcommand)]
    Certificate(IngressCertificateCommand),
}

#[derive(Args)]
struct IngressArgs {
    name: String,
    #[arg(long)]
    domain: String,
    #[arg(long)]
    external_port: u16,
    #[arg(long, default_value = "/")]
    path: String,
    #[arg(long)]
    certificate: Option<String>,
    #[arg(long, default_value = "http", value_parser = ["http", "https", "websocket", "websocket_tls", "grpc", "grpcs"])]
    backend_protocol: String,
    #[arg(long)]
    backend_tls_name: Option<String>,
    #[arg(long)]
    backend_ca: Option<PathBuf>,
    #[arg(long, requires = "guest_port", conflicts_with = "service_group")]
    vm: Option<String>,
    #[arg(long, requires = "vm")]
    guest_port: Option<u16>,
    #[arg(long, required_unless_present = "vm")]
    service_group: Option<String>,
}

#[derive(Subcommand)]
enum IngressCertificateCommand {
    Register(IngressCertificateArgs),
    Replace(IngressCertificateArgs),
    List,
    Delete { name: String },
}

#[derive(Args)]
struct IngressCertificateArgs {
    name: String,
    #[arg(long)]
    certificate: PathBuf,
    #[arg(long)]
    private_key: PathBuf,
}

#[derive(Subcommand)]
enum NetworkCommand {
    Create {
        name: String,
        #[arg(long)]
        cidr: String,
        #[arg(long, default_value_t = 1450)]
        mtu: u32,
        #[arg(long)]
        nat_gateway_node: Option<String>,
    },
    List,
    Show {
        name: String,
    },
    #[command(subcommand)]
    Forward(NetworkForwardCommand),
}

#[derive(Subcommand)]
enum NetworkForwardCommand {
    Create {
        name: String,
        #[arg(long, default_value = "tcp")]
        protocol: String,
        #[arg(long)]
        external_port: u16,
        #[arg(long)]
        lan: Option<String>,
        #[arg(long)]
        target: Option<SocketAddrV4>,
        #[arg(long)]
        service_group: Option<String>,
    },
    Update {
        name: String,
        #[arg(long)]
        lan: Option<String>,
        #[arg(long)]
        target: Option<SocketAddrV4>,
        #[arg(long)]
        service_group: Option<String>,
    },
    List,
    Show {
        name: String,
    },
    Delete {
        name: String,
    },
}

#[derive(Subcommand)]
enum ServiceGroupCommand {
    CreateImage {
        name: String,
        #[arg(long)]
        image_version_id: String,
        #[arg(long)]
        lan: String,
        #[arg(long)]
        guest_port: u16,
        #[arg(long, default_value = "/health")]
        health_path: String,
        #[arg(long, default_value_t = 1)]
        cpus: u8,
        #[arg(long, default_value_t = 512)]
        memory_mib: u32,
        #[arg(long, default_value_t = 1)]
        replicas: u16,
    },
    Revisions { name: String },
    Deploy {
        name: String,
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        request_id: String,
    },
    DeploymentStatus { name: String, id: String },
    DeploymentLog {
        name: String,
        id: String,
        vm: String,
        #[arg(long, default_value_t = 0)]
        offset: u64,
    },
    Rollout { name: String, image_version_id: String, #[arg(long)] request_id: Option<String> },
    RolloutStatus { name: String, id: String },
    Retry { name: String, id: String, #[arg(long)] request_id: Option<String> },
    Rollback { name: String, revision: i64, #[arg(long)] request_id: Option<String> },
    Create {
        name: String,
        #[arg(long)]
        lan: String,
        #[arg(long)]
        source_node: String,
        #[arg(long)]
        guest_port: u16,
        #[arg(long)]
        snapshot: Option<String>,
        #[arg(long)]
        boot_json: Option<PathBuf>,
        #[arg(long)]
        live_snapshot: bool,
        #[arg(long)]
        readiness_port: Option<u16>,
        #[arg(long)]
        health_path: Option<String>,
        #[arg(long, default_value_t = 0)]
        min: u16,
        #[arg(long)]
        max: u16,
        #[arg(long, default_value_t = 0)]
        connections_per_second: u32,
        #[arg(long, default_value_t = 0)]
        cpu_target_percent: u8,
        #[arg(long, default_value_t = 0)]
        memory_target_percent: u8,
        #[arg(long, default_value_t = 120)]
        request_timeout_secs: u32,
        #[arg(long, default_value_t = 120)]
        scale_in_delay_secs: u32,
    },
    List,
    Show {
        name: String,
    },
    Scale {
        name: String,
        replicas: u16,
    },
    ResumeAuto {
        name: String,
    },
    Delete {
        name: String,
    },
}

#[derive(Subcommand)]
enum NodeCommand {
    #[command(visible_alias = "join")]
    Add {
        name: String,
        #[arg(long)]
        url: String,
        #[arg(long)]
        node_token_file: PathBuf,
        #[arg(long)]
        underlay_ip: Option<Ipv4Addr>,
    },
    List,
    Show {
        name: String,
    },
    Update {
        name: String,
        #[arg(long)]
        ingress_bind_ip: Ipv4Addr,
    },
    Delete {
        name: String,
    },
}
#[derive(Subcommand)]
enum RouterCommand {
    /// Create a virtual router from a JSON configuration.
    Create {
        #[arg(long)]
        config: PathBuf,
    },
    /// Replace a router's LAN attachments, route advertisements and firewall rules.
    Update {
        #[arg(long)]
        config: PathBuf,
    },
    List,
    Status {
        name: String,
    },
    /// Show application state on each cluster node.
    Nodes {
        name: String,
    },
    Delete {
        name: String,
    },
}

#[derive(Subcommand)]
enum DiskCommand {
    /// Create a sparse RAW disk or Ceph RBD image.
    Create {
        #[arg(long)]
        size: u16,
        #[arg(long)]
        node: Option<String>,
        path: PathBuf,
    },
    /// Create a linked clone of a stopped managed RBD image.
    Clone {
        #[arg(long)]
        source: String,
        #[arg(long)]
        size: u16,
        path: String,
    },
    /// Register the container base from the Ubuntu UKI base on this node.
    ContainerBase {
        #[arg(long, value_enum, default_value = "amd64")]
        architecture: api::DockerArchitecture,
        volumes: PathBuf,
    },
}
#[derive(Subcommand)]
enum VmCommand {
    Start(Box<Start>),
    List {
        #[arg(long)]
        node: Option<String>,
    },
    Status {
        vm: String,
    },
    /// View or update the program that runs when a VM boots.
    Autostart {
        vm: String,
        /// JSON autostart settings, applied on the next boot of a stopped VM.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    Pause {
        vm: String,
    },
    Resume {
        vm: String,
    },
    Stop {
        vm: String,
    },
    Console {
        #[arg(long)]
        log: bool,
        /// Serial port, 0 for the console or 1 for read-only logs.
        #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u8).range(0..=1))]
        port: u8,
        vm: String,
    },
    Send {
        vm: String,
        line: String,
    },
    Snapshot {
        #[arg(long)]
        incremental: bool,
        #[arg(long)]
        no_wait: bool,
        vm: String,
    },
    SnapshotStatus {
        vm: String,
        id: String,
    },
    /// Restore a stopped VM to one of its completed snapshots.
    SnapshotRestore {
        #[arg(long)]
        no_wait: bool,
        vm: String,
        id: String,
    },
}
#[derive(Args)]
struct Network {
    #[arg(long, default_value = "")]
    name: String,
    #[arg(long, default_value = "")]
    network: String,
    /// Shared virtual LAN, as NAME or NAME=CIDR. Repeat to attach multiple LANs.
    #[arg(long, value_name = "NAME[=CIDR]")]
    lan: Vec<String>,
    /// IPv4 network for a single LAN (default 10.42.0.0/24 for a new LAN).
    #[arg(long, default_value = "")]
    lan_cidr: String,
    #[arg(long)]
    exit_on_reboot: bool,
    #[arg(long)]
    no_wait: bool,
}
impl Network {
    fn request(self) -> Result<Request> {
        let mut lans: Vec<_> = self
            .lan
            .iter()
            .map(|value| {
                let (name, cidr) = value.split_once('=').unwrap_or((value, ""));
                ensure!(
                    !name.is_empty() && (!value.contains('=') || !cidr.is_empty()),
                    "expected --lan NAME or --lan NAME=CIDR"
                );
                Ok(LanAttachment {
                    name: name.into(),
                    cidr: cidr.into(),
                    nat: false,
                })
            })
            .collect::<Result<_>>()?;
        let mut lan = String::new();
        let mut lan_cidr = self.lan_cidr;
        if lans.len() == 1 {
            let entry = lans.pop().unwrap();
            ensure!(
                lan_cidr.is_empty() || entry.cidr.is_empty(),
                "choose either --lan NAME=CIDR or --lan-cidr"
            );
            lan = entry.name;
            if lan_cidr.is_empty() {
                lan_cidr = entry.cidr;
            }
        } else if !lans.is_empty() {
            ensure!(lan_cidr.is_empty(), "use --lan NAME=CIDR for multiple LANs");
        }
        Ok(Request {
            name: self.name,
            network: self.network,
            lan,
            lan_cidr,
            lans,
            exit_on_reboot: self.exit_on_reboot,
            ..Request::default()
        })
    }
}
#[derive(Args)]
struct Start {
    /// Guest CPU architecture (ARM64 currently supports direct Linux boot).
    #[arg(long, value_enum, default_value = "x86_64")]
    architecture: api::Architecture,
    #[arg(long)]
    node: Option<String>,
    /// Registered node that owns the boot files; copy them to the selected node.
    #[arg(long)]
    source_node: Option<String>,
    /// Start a new VM from a snapshot's disk as a cold boot.
    #[arg(long, requires = "source_node", conflicts_with_all = ["disk", "boot_disk", "data_disk", "shared_folder", "cdrom", "seed", "kernel", "initrd", "bios", "create_disk"])]
    snapshot_template: Option<String>,
    /// Restore the full CUDA execution state on the snapshot's source node.
    #[arg(long, requires = "snapshot_template")]
    snapshot_memory_clone: bool,
    /// Reuse this ID when retrying the same cluster start request.
    #[arg(long)]
    request_id: Option<String>,
    #[command(flatten)]
    network: Network,
    disk: Option<String>,
    /// RBD boot image (alternative to the positional RAW disk).
    #[arg(long, conflicts_with = "disk")]
    boot_disk: Option<String>,
    /// Attach an RBD data image; repeat up to seven times.
    #[arg(long = "data-disk")]
    data_disk: Vec<String>,
    /// Pass through an available PCI GPU on --node (repeat for multiple GPUs).
    #[arg(long = "gpu", requires = "node", conflicts_with = "snapshot_template")]
    gpu_devices: Vec<String>,
    /// Enable the experimental VirtIO GPU proxy (DXG or configured CUDA backend).
    #[arg(long, requires = "node", conflicts_with = "snapshot_template")]
    dxg_proxy: bool,
    /// Enable the guest agent VirtIO-vsock transport.
    #[arg(long, conflicts_with = "snapshot_template")]
    guest_agent: bool,
    /// Maximum GPU memory in MiB (0 = unrestricted).
    #[arg(long, requires = "dxg_proxy", default_value_t = 0)]
    dxg_vram_max_mib: u32,
    /// WDDM local GPU memory reservation in MiB (0 = none).
    #[arg(long, requires = "dxg_proxy", default_value_t = 0)]
    dxg_vram_fixed_mib: u32,
    /// Attach the CephFS-backed VirtIO-fs shared folder (remu-share).
    #[arg(long, default_value = "")]
    shared_folder: String,
    /// Mount the shared folder automatically at this absolute guest path.
    #[arg(
        long,
        requires = "shared_folder",
        conflicts_with = "snapshot_template",
        default_value = ""
    )]
    shared_mount_path: String,
    #[arg(long, default_value = "")]
    cdrom: String,
    #[arg(long, default_value = "")]
    seed: String,
    #[arg(long = "boot")]
    order: Option<String>,
    #[arg(long, default_value = "uefi")]
    firmware: String,
    #[arg(long, default_value = "")]
    bios: String,
    #[arg(long, default_value = "")]
    kernel: String,
    #[arg(long, default_value = "")]
    initrd: String,
    #[arg(long, default_value = "", allow_hyphen_values = true)]
    append: String,
    #[arg(long, default_value_t = 1)]
    cpus: u8,
    #[arg(long = "mem", default_value_t = 2048)]
    memory_mib: u32,
    #[arg(long, default_value_t = 0)]
    create_disk: u16,
    #[arg(long, default_value = "virtio-blk")]
    disk_controller: String,
    #[arg(long, default_value = "virtio-net")]
    nic: String,
    #[arg(long, conflicts_with = "no_fast_boot")]
    fast_boot: bool,
    #[arg(long)]
    no_fast_boot: bool,
    /// Attach a second serial port for logs.
    #[arg(long, conflicts_with = "snapshot_template")]
    serial_log: bool,
    #[arg(long)]
    no_network: bool,
    #[arg(long)]
    free_page_reporting: bool,
    /// Offer guest memory usage statistics via the VirtIO balloon device.
    #[arg(long)]
    memory_stats: bool,
    #[arg(long)]
    debug_firmware: bool,
    /// JSON autostart settings for the new VM.
    #[arg(long, conflicts_with = "snapshot_template")]
    autostart: Option<PathBuf>,
}
fn main() -> Result<()> {
    let options = Options::parse();
    let client = || {
        Client::new(
            options.api_url.clone(),
            &options.token_file,
            options.user_api,
            options.group.clone(),
            options.visibility.clone(),
        )
    };
    match options.command {
        Command::Disk(DiskCommand::Create { size, path, node }) => {
            if options.user_api || options.group.is_some() {
                ensure!(
                    options.group.is_some(),
                    "--group is required for managed disk creation"
                );
                let client = client()?;
                let value = path.to_string_lossy();
                let (collection, name) = if let Some(name) = value.strip_prefix("rbd:remu-vm/") {
                    ("/v1/storage/rbd".to_owned(), name.to_owned())
                } else {
                    let node = node.context("--node is required for managed RAW creation")?;
                    ensure!(cluster::valid_name(&node), "invalid node name");
                    let name = path
                        .file_stem()
                        .and_then(|name| name.to_str())
                        .context("invalid RAW name")?;
                    (format!("/v1/storage/raw/{node}"), name.to_owned())
                };
                let result: serde_json::Value = client.post(
                    &collection,
                    &serde_json::json!({"name":name,"size_gib":size}),
                )?;
                println!("{}", serde_json::to_string_pretty(&result)?);
                return Ok(());
            }
            if rbd::is_uri(&path.to_string_lossy()) {
                ensure!(
                    (1..=128).contains(&size),
                    "RBD disk capacity must be 1–128 GiB"
                );
                rbd::create(&path.to_string_lossy(), u64::from(size) << 30)?;
            } else {
                disk::create(&path, size)?;
            }
            println!("{}", path.display());
            Ok(())
        }
        Command::Disk(DiskCommand::ContainerBase { volumes, architecture }) => {
            ensure!(
                !options.user_api && options.group.is_none(),
                "container base registration is a host operation"
            );
            let base = disk::container::register_base_for_architecture(&volumes, architecture)?;
            println!("{}", base.display());
            Ok(())
        }
        Command::Disk(DiskCommand::Clone { source, size, path }) => {
            let (source_pool, source_name) = rbd::parse(&source)?;
            let (pool, name) = rbd::parse(&path)?;
            ensure!(
                source_pool == "remu-vm" && pool == "remu-vm",
                "RBD clones require the remu-vm pool"
            );
            ensure!(
                (1..=128).contains(&size),
                "RBD disk capacity must be 1–128 GiB"
            );
            if options.user_api || options.group.is_some() {
                ensure!(
                    options.group.is_some(),
                    "--group is required for managed disk cloning"
                );
                let result: serde_json::Value = client()?.post(
                    "/v1/storage/rbd",
                    &serde_json::json!({"name":name,"size_gib":size,"clone_from":source_name}),
                )?;
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                let image = rbd::clone_managed(source_name, name, u64::from(size) << 30)?;
                println!("{}", serde_json::to_string_pretty(&image)?);
            }
            Ok(())
        }
        Command::OvmfLicense => {
            print!("{}", boot::OVMF_LICENSES);
            Ok(())
        }
        Command::Vm(command) => client()?.execute(command),
        Command::Node(command) => client()?.nodes(command),
        Command::Network(command) => client()?.networks(command),
        Command::Ingress(command) => client()?.ingress(command),
        Command::ServiceGroup(command) => client()?.service_groups(command),
        Command::Image(command) => client()?.images(command),
        Command::Cluster(ClusterCommand::Status) => {
            let client = client()?;
            let status: cluster::ClusterStatus = client.get("/v1/cluster/status")?;
            println!("{}", serde_json::to_string_pretty(&status)?);
            Ok(())
        }
        Command::Router(command) => client()?.execute_router(command),
        Command::Group(command) => {
            let path = match command {
                GroupCommand::List => "/v1/groups".to_owned(),
                GroupCommand::Quota { id } => group_path(&id, "/quota")?,
                GroupCommand::Show { id } => group_path(&id, "")?,
                GroupCommand::Members { id } => group_path(&id, "/members")?,
                GroupCommand::Nodes { id } => group_path(&id, "/nodes")?,
                GroupCommand::Resources { id } => group_path(&id, "/resources")?,
            };
            let result: serde_json::Value = client()?.get(&path)?;
            println!("{}", serde_json::to_string_pretty(&result)?);
            Ok(())
        }
    }
}

fn group_path(id: &str, suffix: &str) -> Result<String> {
    ensure!(cluster::valid_name(id), "invalid group ID");
    Ok(format!("/v1/groups/{id}{suffix}"))
}

struct Client {
    agent: ureq::Agent,
    url: String,
    token: String,
    user_api: bool,
    group: Option<String>,
    visibility: String,
}

fn api_agent(
    timeout: Duration,
    user_api: bool,
    group: Option<String>,
    visibility: String,
) -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(Some(timeout))
        .proxy(None)
        .middleware(
            move |mut request: ureq::http::Request<ureq::SendBody>,
                  next: ureq::middleware::MiddlewareNext| {
                if user_api {
                    let mut uri = request.uri().clone().into_parts();
                    let path = uri
                        .path_and_query
                        .as_ref()
                        .map(|p| p.as_str())
                        .unwrap_or("/");
                    let suffix = path
                        .strip_prefix("/v1")
                        .ok_or_else(|| ureq::Error::BadUri(path.to_owned()))?;
                    let prefix = if suffix == "/groups"
                        || suffix.starts_with("/groups/")
                        || suffix.starts_with("/resources/")
                        || suffix.starts_with("/catalog/")
                    {
                        "/api"
                    } else {
                        "/api/remu"
                    };
                    uri.path_and_query = Some(
                        format!("{prefix}{suffix}")
                            .parse()
                            .map_err(|_| ureq::Error::BadUri(path.to_owned()))?,
                    );
                    *request.uri_mut() = ureq::http::Uri::from_parts(uri)
                        .map_err(|error| ureq::Error::BadUri(error.to_string()))?;
                    request.headers_mut().insert(
                        "x-remu-group-mode",
                        ureq::http::HeaderValue::from_static("true"),
                    );
                }
                if let Some(group) = &group {
                    let value = ureq::http::HeaderValue::from_str(group)
                        .map_err(|_| ureq::Error::BadUri("invalid group".into()))?;
                    request.headers_mut().insert("x-remu-group", value.clone());
                    request.headers_mut().insert("x-remu-view-group", value);
                    request.headers_mut().insert(
                        "x-remu-visibility",
                        ureq::http::HeaderValue::from_str(&visibility)
                            .map_err(|_| ureq::Error::BadUri("invalid visibility".into()))?,
                    );
                }
                next.handle(request)
            },
        )
        .build()
        .new_agent()
}

impl Client {
    fn ingress(&self, command: IngressCommand) -> Result<()> {
        const RULES: &str = "/v1/ingresses";
        const CERTS: &str = "/v1/ingress-certificates";
        let update = matches!(&command, IngressCommand::Update(_));
        let result: serde_json::Value = match command {
            IngressCommand::Create(rule) | IngressCommand::Update(rule) => {
                let target = match (rule.vm, rule.guest_port, rule.service_group) {
                    (Some(id), Some(port), None) => {
                        serde_json::json!({"type":"vm","id":id,"port":port})
                    }
                    (None, None, Some(name)) => {
                        serde_json::json!({"type":"service_group","name":name})
                    }
                    _ => bail!("choose --vm and --guest-port, or --service-group"),
                };
                let body = serde_json::json!({
                    "name": rule.name, "domain": rule.domain, "external_port": rule.external_port,
                    "path": rule.path, "certificate": rule.certificate, "target": target,
                    "backend_protocol": rule.backend_protocol, "backend_tls_name": rule.backend_tls_name,
                    "backend_ca_pem": rule.backend_ca.map(fs::read_to_string).transpose()?,
                });
                self.save_ingress(RULES, &rule.name, &body, update)?
            }
            IngressCommand::List => self.get(RULES)?,
            IngressCommand::Show { name } => self.get(&named_resource(RULES, &name)?)?,
            IngressCommand::Delete { name } => return self.delete_ingress(RULES, &name),
            IngressCommand::Certificate(command) => {
                let replace = matches!(&command, IngressCertificateCommand::Replace(_));
                match command {
                    IngressCertificateCommand::Register(cert)
                    | IngressCertificateCommand::Replace(cert) => {
                        let body = serde_json::json!({
                            "name": cert.name,
                            "certificate_pem": fs::read_to_string(&cert.certificate)?,
                            "private_key_pem": fs::read_to_string(&cert.private_key)?,
                        });
                        self.save_ingress(CERTS, &cert.name, &body, replace)?
                    }
                    IngressCertificateCommand::List => self.get(CERTS)?,
                    IngressCertificateCommand::Delete { name } => {
                        return self.delete_ingress(CERTS, &name);
                    }
                }
            }
        };
        println!("{}", serde_json::to_string_pretty(&result)?);
        Ok(())
    }

    fn save_ingress(
        &self,
        collection: &str,
        name: &str,
        body: &serde_json::Value,
        update: bool,
    ) -> Result<serde_json::Value> {
        if update {
            let path = named_resource(collection, name)?;
            Ok(checked(
                self.agent
                    .put(format!("{}{path}", self.url))
                    .header("Authorization", format!("Bearer {}", self.token))
                    .send_json(body)?,
            )?
            .body_mut()
            .read_json()?)
        } else {
            self.post(collection, body)
        }
    }

    fn delete_ingress(&self, collection: &str, name: &str) -> Result<()> {
        let path = named_resource(collection, name)?;
        checked(
            self.agent
                .delete(format!("{}{path}", self.url))
                .header("Authorization", format!("Bearer {}", self.token))
                .call()?,
        )?;
        Ok(())
    }

    fn images(&self, command: ImageCommand) -> Result<()> {
        let result: serde_json::Value = match command {
            ImageCommand::Prepare { name, image, node, size_gib, architecture, request_id } => {
                ensure!((1..=128).contains(&size_gib), "size must be between 1 and 128 GiB");
                let id = request_id.unwrap_or(api::random_id()?);
                let response = self.agent.post(format!("{}/v1/container-jobs", self.url))
                    .header("Authorization", format!("Bearer {}", self.token))
                    .header("Idempotency-Key", &id)
                    .send_json(serde_json::json!({
                        "kind":"raw","node":node,"name":name,
                        "image":{"image":image,"architecture":architecture,"size_bytes":size_gib << 30}
                    }))?;
                checked(response)?.body_mut().read_json()?
            }
            ImageCommand::List => self.get("/v1/container-images")?,
            ImageCommand::Show { id } => self.get(&named_resource("/v1/container-images", &id)?)?,
            ImageCommand::Job { id } => self.get(&named_resource("/v1/container-jobs", &id)?)?,
        };
        println!("{}", serde_json::to_string_pretty(&result)?);
        Ok(())
    }

    fn service_groups(&self, command: ServiceGroupCommand) -> Result<()> {
        const PATH: &str = "/v1/service-groups";
        match command {
            ServiceGroupCommand::CreateImage { name, image_version_id, lan, guest_port, health_path, cpus, memory_mib, replicas } => {
                let group: serde_json::Value = self.post(PATH, &serde_json::json!({
                    "name":name,"image_version_id":image_version_id,"lan":lan,"guest_port":guest_port,
                    "cpus":cpus,"memory_mib":memory_mib,"autoscale":{"min":replicas,"max":replicas},
                    "readiness":{"type":"http_get","port":guest_port,"path":health_path}
                }))?;
                println!("{}",serde_json::to_string_pretty(&group)?);
            }
            ServiceGroupCommand::Revisions { name } => {
                let revisions: serde_json::Value = self.get(&format!("{}/revisions", named_resource(PATH,&name)?))?;
                println!("{}",serde_json::to_string_pretty(&revisions)?);
            }
            ServiceGroupCommand::Deploy { name, file, request_id } => {
                let path = named_resource(PATH, &name)?;
                let body: serde_json::Value = serde_json::from_slice(&fs::read(file)?)?;
                let response = self.agent.post(format!("{}{path}/deployments", self.url))
                    .header("Authorization", format!("Bearer {}", self.token))
                    .header("Idempotency-Key", &request_id)
                    .send_json(body)?;
                let result: serde_json::Value = checked(response)?.body_mut().read_json()?;
                println!("{}", serde_json::to_string_pretty(&result)?);
            }
            ServiceGroupCommand::DeploymentStatus { name, id } => {
                let path = format!("{}/deployments", named_resource(PATH, &name)?);
                let result: serde_json::Value = self.get(&named_resource(&path, &id)?)?;
                println!("{}", serde_json::to_string_pretty(&result)?);
            }
            ServiceGroupCommand::DeploymentLog { name, id, vm, offset } => {
                let path = format!("{}/deployments", named_resource(PATH, &name)?);
                let deployment = named_resource(&path, &id)?;
                let log = named_resource(&format!("{deployment}/logs"), &vm)?;
                let response = self.agent.get(format!("{}{log}?offset={offset}", self.url))
                    .header("Authorization", format!("Bearer {}", self.token))
                    .call()?;
                io::copy(&mut checked(response)?.body_mut().as_reader(), &mut io::stdout())?;
            }
            ServiceGroupCommand::RolloutStatus { name, id } => {
                let path = format!("{}/rollouts", named_resource(PATH,&name)?);
                let result: serde_json::Value = self.get(&named_resource(&path,&id)?)?;
                println!("{}",serde_json::to_string_pretty(&result)?);
            }
            ServiceGroupCommand::Rollout { ref name, .. }
            | ServiceGroupCommand::Retry { ref name, .. }
            | ServiceGroupCommand::Rollback { ref name, .. } => {
                let path = named_resource(PATH,name)?;
                let group: serde_json::Value = self.get(&path)?;
                let (endpoint,mut body,key) = match command {
                    ServiceGroupCommand::Rollout {image_version_id,request_id,..} =>
                        (format!("{path}/rollouts"),serde_json::json!({"image_version_id":image_version_id}),request_id),
                    ServiceGroupCommand::Retry {id,request_id,..} =>
                        (format!("{}/retry", named_resource(&format!("{path}/rollouts"),&id)?),serde_json::json!({}),request_id),
                    ServiceGroupCommand::Rollback {revision,request_id,..} =>
                        (format!("{path}/rollback"),serde_json::json!({"revision":revision,"rollout_id":group["rollout_id"]}),request_id),
                    _ => unreachable!(),
                };
                body["expected_generation"] = group["policy_generation"].clone();
                let key = key.unwrap_or(api::random_id()?);
                let response = self.agent.post(format!("{}{}",self.url,endpoint))
                    .header("Authorization",format!("Bearer {}",self.token))
                    .header("Idempotency-Key",&key).send_json(body)?;
                let result: serde_json::Value = checked(response)?.body_mut().read_json()?;
                println!("{}",serde_json::to_string_pretty(&result)?);
            }
            ServiceGroupCommand::Create {
                name,
                lan,
                source_node,
                guest_port,
                snapshot,
                boot_json,
                live_snapshot,
                readiness_port,
                health_path,
                min,
                max,
                connections_per_second,
                cpu_target_percent,
                memory_target_percent,
                request_timeout_secs,
                scale_in_delay_secs,
            } => {
                ensure!(
                    snapshot.is_some() != boot_json.is_some(),
                    "provide exactly one --snapshot or --boot-json"
                );
                let boot = boot_json
                    .map(|path| -> Result<Boot> {
                        Ok(serde_json::from_reader(fs::File::open(path)?)?)
                    })
                    .transpose()?;
                let config = cluster::ServiceGroupConfig {
                    name,
                    image_version_id: None,
                    expected_generation: None,
                    lan,
                    source_node,
                    vm_ids: None,
                    source_vm_id: None,
                    protocol: "tcp".into(),
                    guest_port,
                    snapshot_id: snapshot.unwrap_or_default(),
                    boot,
                    readiness: (readiness_port.is_some() || health_path.is_some()).then(|| cluster::GroupReadiness {
                        kind: if health_path.is_some() { "http_get".into() } else { "tcp_connect".into() },
                        port: readiness_port.unwrap_or(guest_port),
                        path: health_path.unwrap_or_default(),
                    }),
                    live_snapshot,
                    autoscale: cluster::GroupAutoscale {
                        min,
                        max,
                        connections_per_second,
                        cpu_target_percent,
                        memory_target_percent,
                        request_timeout_secs,
                        scale_in_delay_secs,
                    },
                };
                let group: serde_json::Value = self.post(PATH, &config)?;
                println!("{}", serde_json::to_string_pretty(&group)?);
            }
            ServiceGroupCommand::List => {
                let groups: serde_json::Value = self.get(PATH)?;
                println!("{}", serde_json::to_string_pretty(&groups)?);
            }
            ServiceGroupCommand::Show { name } => {
                let group: serde_json::Value = self.get(&named_resource(PATH, &name)?)?;
                println!("{}", serde_json::to_string_pretty(&group)?);
            }
            ServiceGroupCommand::Scale { ref name, .. } | ServiceGroupCommand::ResumeAuto { ref name } => {
                let path = named_resource(PATH, name)?;
                let group: serde_json::Value = self.get(&path)?;
                let generation = group["policy_generation"].as_i64().context("policy generation missing")?;
                let change = match command {
                    ServiceGroupCommand::Scale { replicas, .. } => serde_json::json!({"replicas":replicas,"expected_generation":generation}),
                    _ => serde_json::json!({"mode":"auto","expected_generation":generation}),
                };
                checked(self.agent.put(format!("{}{}/scale", self.url, path))
                    .header("Authorization", format!("Bearer {}", self.token))
                    .send_json(change)?)?;
                println!("{name} scale requested");
            }
            ServiceGroupCommand::Delete { name } => {
                let response = checked(
                    self.agent
                        .delete(format!("{}{}", self.url, named_resource(PATH, &name)?))
                        .header("Authorization", format!("Bearer {}", self.token))
                        .call()?,
                )?;
                if response.status() == ureq::http::StatusCode::ACCEPTED {
                    println!("{name} deletion requested");
                } else {
                    println!("{name} deleted");
                }
            }
        }
        Ok(())
    }

    fn networks(&self, command: NetworkCommand) -> Result<()> {
        match command {
            NetworkCommand::Create {
                name,
                cidr,
                mtu,
                nat_gateway_node,
            } => {
                let nat = nat_gateway_node.map(|owner_node| cluster::NatConfig {
                    enabled: true,
                    gateway_ip: None,
                    owner_node: Some(owner_node),
                });
                let network: serde_json::Value = self.post(
                    "/v1/networks",
                    &cluster::CreateNetwork {
                        name,
                        kind: "overlay".into(),
                        cidr,
                        mtu,
                        nat,
                    },
                )?;
                println!("{}", serde_json::to_string_pretty(&network)?);
            }
            NetworkCommand::List => {
                let networks: serde_json::Value = self.get("/v1/networks")?;
                println!("{}", serde_json::to_string_pretty(&networks)?);
            }
            NetworkCommand::Show { name } => {
                let network: serde_json::Value =
                    self.get(&named_resource("/v1/networks", &name)?)?;
                println!("{}", serde_json::to_string_pretty(&network)?);
            }
            NetworkCommand::Forward(command) => self.network_forwards(command)?,
        }
        Ok(())
    }

    fn network_forwards(&self, command: NetworkForwardCommand) -> Result<()> {
        match command {
            NetworkForwardCommand::Create {
                name,
                protocol,
                external_port,
                lan,
                target,
                service_group,
            } => {
                let target = match (lan, target, service_group) {
                    (Some(lan), Some(target), None) => cluster::ForwardTarget::LanIp {
                        lan,
                        ip: *target.ip(),
                        port: target.port(),
                    },
                    (None, None, Some(name)) => cluster::ForwardTarget::ServiceGroup { name },
                    _ => bail!("choose --lan and --target, or --service-group"),
                };
                let forward: cluster::NetworkForwardStatus = self.post(
                    "/v1/network-forwards",
                    &cluster::NetworkForwardConfig {
                        name,
                        protocol,
                        external_port,
                        target,
                    },
                )?;
                println!("{}", serde_json::to_string_pretty(&forward)?);
            }
            NetworkForwardCommand::Update {
                name,
                lan,
                target,
                service_group,
            } => {
                let target = match (lan, target, service_group) {
                    (Some(lan), Some(target), None) => cluster::ForwardTarget::LanIp {
                        lan,
                        ip: *target.ip(),
                        port: target.port(),
                    },
                    (None, None, Some(name)) => cluster::ForwardTarget::ServiceGroup { name },
                    _ => bail!("choose --lan and --target, or --service-group"),
                };
                let path = named_resource("/v1/network-forwards", &name)?;
                let current: cluster::NetworkForwardStatus = self.get(&path)?;
                let config = cluster::NetworkForwardConfig {
                    target,
                    ..current.config
                };
                let forward: cluster::NetworkForwardStatus = checked(
                    self.agent
                        .put(format!("{}{}", self.url, path))
                        .header("Authorization", format!("Bearer {}", self.token))
                        .send_json(&config)?,
                )?
                .body_mut()
                .read_json()?;
                println!("{}", serde_json::to_string_pretty(&forward)?);
            }
            NetworkForwardCommand::List => {
                let forwards: serde_json::Value = self.get("/v1/network-forwards")?;
                println!("{}", serde_json::to_string_pretty(&forwards)?);
            }
            NetworkForwardCommand::Show { name } => {
                let forward: serde_json::Value =
                    self.get(&named_resource("/v1/network-forwards", &name)?)?;
                println!("{}", serde_json::to_string_pretty(&forward)?);
            }
            NetworkForwardCommand::Delete { name } => {
                let path = named_resource("/v1/network-forwards", &name)?;
                checked(
                    self.agent
                        .delete(format!("{}{}", self.url, path))
                        .header("Authorization", format!("Bearer {}", self.token))
                        .call()?,
                )?;
                println!("{name} deletion requested");
            }
        }
        Ok(())
    }
    fn nodes(&self, command: NodeCommand) -> Result<()> {
        match command {
            NodeCommand::Add {
                name,
                url,
                node_token_file,
                underlay_ip,
            } => {
                let token = fs::read_to_string(node_token_file)?.trim().to_owned();
                let node: cluster::NodeStatus = self.post(
                    "/v1/nodes",
                    &cluster::RegisterNode {
                        name,
                        url,
                        token,
                        underlay_ip,
                    },
                )?;
                println!("{}", serde_json::to_string_pretty(&node)?);
            }
            NodeCommand::List => {
                let nodes: Vec<cluster::NodeStatus> = self.get("/v1/nodes")?;
                println!(
                    "{:<18} {:<13} {:<9} {:<4} {:>5} {:>10} {:>14} {:>5}",
                    "NODE", "STATE", "ARCH", "NET", "VCPU", "MEM(MiB)", "DISK FREE", "VMS"
                );
                for node in nodes {
                    println!(
                        "{:<18} {:<13} {:<9} {:<4} {:>5} {:>10} {:>14} {:>5}",
                        node.name,
                        node.state,
                        match node.architecture {
                            api::Architecture::X86_64 => "x86_64",
                            api::Architecture::Aarch64 => "aarch64",
                        },
                        if node.network_ready { "yes" } else { "no" },
                        node.available.cpus,
                        node.available.memory_mib,
                        disk_capacity(node.available.disk_bytes),
                        node.active_vms
                    );
                }
            }
            NodeCommand::Show { name } => {
                let node: cluster::NodeStatus = self.get(&named_resource("/v1/nodes", &name)?)?;
                println!("{}", serde_json::to_string_pretty(&node)?);
            }
            NodeCommand::Update {
                name,
                ingress_bind_ip,
            } => {
                let path = named_resource("/v1/nodes", &name)?;
                let node: cluster::NodeStatus = checked(
                    self.agent
                        .put(format!("{}{}", self.url, path))
                        .header("Authorization", format!("Bearer {}", self.token))
                        .send_json(&cluster::UpdateNode { ingress_bind_ip })?,
                )?
                .body_mut()
                .read_json()?;
                println!("{}", serde_json::to_string_pretty(&node)?);
            }
            NodeCommand::Delete { name } => {
                checked(
                    self.agent
                        .delete(format!(
                            "{}{}",
                            self.url,
                            named_resource("/v1/nodes", &name)?
                        ))
                        .header("Authorization", format!("Bearer {}", self.token))
                        .call()?,
                )?;
                println!("{name} deleted");
            }
        }
        Ok(())
    }

    fn new(
        url: String,
        token: &Path,
        user_api: bool,
        group: Option<String>,
        visibility: String,
    ) -> Result<Self> {
        let url = url.trim_end_matches('/').to_owned();
        ensure!(
            url.starts_with("http://") || url.starts_with("https://"),
            "expected an HTTP(S) Remu endpoint"
        );
        if let Some(group) = &group {
            ensure!(cluster::valid_name(group), "invalid group ID");
        }
        let token = fs::read_to_string(token)
            .with_context(|| format!("read token {}", token.display()))?
            .trim()
            .to_owned();
        let agent = api_agent(
            Duration::from_secs(15),
            user_api,
            group.clone(),
            visibility.clone(),
        );
        Ok(Self {
            agent,
            url,
            token,
            user_api,
            group,
            visibility,
        })
    }
    fn execute(&self, command: VmCommand) -> Result<()> {
        match command {
            VmCommand::Start(start) => {
                let no_wait = start.network.no_wait;
                let order = start.order.unwrap_or_else(|| {
                    if start.cdrom.is_empty() || !start.kernel.is_empty() {
                        "disk".into()
                    } else {
                        "cdrom".into()
                    }
                });
                let disk = start.boot_disk.or(start.disk).unwrap_or_default();
                let fast = start.fast_boot
                    || !start.no_fast_boot
                        && start.architecture == api::Architecture::X86_64
                        && order == "disk"
                        && !disk.is_empty()
                        && !rbd::is_uri(&disk)
                        && start.create_disk == 0
                        && start.kernel.is_empty();
                let mut request = start.network.request()?;
                if request.name.is_empty() {
                    request.name = Path::new(if disk.is_empty() {
                        if start.cdrom.is_empty() {
                            &start.kernel
                        } else {
                            &start.cdrom
                        }
                    } else {
                        &disk
                    })
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .unwrap_or("")
                    .into();
                }
                request.boot = Some(Boot {
                    architecture: start.architecture,
                    disk,
                    autostart: start
                        .autostart
                        .map(|path| -> Result<api::Autostart> {
                            Ok(serde_json::from_reader(fs::File::open(path)?)?)
                        })
                        .transpose()?,
                    data_disks: start.data_disk,
                    gpu_devices: start.gpu_devices,
                    dxg_proxy: start.dxg_proxy,
                    guest_agent: start.guest_agent,
                    dxg_vram_max_mib: start.dxg_vram_max_mib,
                    dxg_vram_fixed_mib: start.dxg_vram_fixed_mib,
                    shared_folder: start.shared_folder,
                    shared_mount_path: start.shared_mount_path,
                    shared_group_users: Vec::new(),
                    order,
                    fast_boot: fast,
                    disk_controller: start.disk_controller,
                    create_disk_gib: start.create_disk,
                    cdrom: start.cdrom,
                    seed: start.seed,
                    firmware: start.firmware,
                    bios: start.bios,
                    kernel: start.kernel,
                    initrd: start.initrd,
                    append: start.append,
                    memory_mib: start.memory_mib,
                    cpus: start.cpus,
                    nic: start.nic,
                    no_network: start.no_network,
                    free_page_reporting: start.free_page_reporting,
                    memory_stats: start.memory_stats,
                    debug_firmware: start.debug_firmware,
                    serial_log: start.serial_log,
                    graphics: false,
                    ..Boot::default()
                });
                request.source_node = start.source_node.unwrap_or_default();
                if let Some(snapshot) = start.snapshot_template {
                    ensure!(
                        !request.name.is_empty(),
                        "--snapshot-template requires --name"
                    );
                    request.boot = None;
                    request.snapshot_template_id = snapshot;
                    request.snapshot_memory_clone = start.snapshot_memory_clone;
                }
                self.start(
                    request,
                    no_wait,
                    start.node.as_deref(),
                    start.request_id.as_deref(),
                )
            }
            VmCommand::List { node } => {
                let guests: Vec<serde_json::Value> = self.get("/v1/vms")?;
                println!(
                    "{:<36} {:<18} {:<13} {:>4} {:>8} {:>14}  {:<16} {:<25} VISIBILITY",
                    "ID", "NAME", "STATE", "VCPU", "MEM(MiB)", "DISK", "NODE", "GROUP"
                );
                for value in guests {
                    let guest: Guest = serde_json::from_value(value.clone())?;
                    if node
                        .as_ref()
                        .is_some_and(|name| guest.node.as_ref() != Some(name))
                    {
                        continue;
                    }
                    let cpus = guest.cpus.map_or_else(|| "-".into(), |n| n.to_string());
                    let memory = guest
                        .memory_mib
                        .map_or_else(|| "-".into(), |n| n.to_string());
                    let disk = guest.disk_bytes.map_or_else(|| "-".into(), disk_capacity);
                    println!(
                        "{:<36} {:<18} {:<13} {:>4} {:>8} {:>14}  {:<16} {:<25} {}",
                        guest.id,
                        guest.name,
                        if guest.unreachable {
                            "unreachable"
                        } else {
                            state_name(guest.state)
                        },
                        cpus,
                        memory,
                        disk,
                        guest.node.as_deref().unwrap_or("-"),
                        value["group_id"].as_str().unwrap_or("-"),
                        value["visibility"].as_str().unwrap_or("-"),
                    );
                }
                Ok(())
            }
            VmCommand::Status { vm } => {
                let guest = self.find(&vm)?;
                let value: serde_json::Value = self.get(&format!("/v1/vms/{}", guest.id))?;
                println!("{}", serde_json::to_string_pretty(&value)?);
                Ok(())
            }
            VmCommand::Autostart { vm, config } => {
                let path = format!("/v1/vms/{}/autostart", self.find(&vm)?.id);
                let value: Option<api::Autostart> = if let Some(config) = config {
                    let startup: api::Autostart = serde_json::from_reader(fs::File::open(config)?)?;
                    let response = self
                        .agent
                        .put(format!("{}{path}", self.url))
                        .header("Authorization", format!("Bearer {}", self.token))
                        .send_json(&startup)?;
                    Some(checked(response)?.body_mut().read_json()?)
                } else {
                    self.get(&path)?
                };
                println!("{}", serde_json::to_string_pretty(&value)?);
                Ok(())
            }
            VmCommand::Pause { vm } => self.change(&vm, "pause", State::Paused),
            VmCommand::Resume { vm } => self.change(&vm, "resume", State::Running),
            VmCommand::Stop { vm } => self.change(&vm, "stop", State::Stopped),
            VmCommand::Send { vm, line } => {
                self.send(&self.find(&vm)?.id, format!("{line}\r").as_bytes())
            }
            VmCommand::Console { log, port, vm } => self.console(&self.find(&vm)?.id, log, port),
            VmCommand::Snapshot {
                incremental,
                no_wait,
                vm,
            } => {
                let vm = self.find(&vm)?.id;
                let kind = if incremental {
                    SnapshotKind::Incremental
                } else {
                    SnapshotKind::Full
                };
                let snap: Snapshot = self.post(
                    &format!("/v1/vms/{vm}/snapshots"),
                    &serde_json::json!({"type":kind}),
                )?;
                if !no_wait {
                    let start = Instant::now();
                    loop {
                        let current = self.snapshot_status(&vm, &snap.id)?;
                        match current.state {
                            SnapshotState::Complete => break,
                            SnapshotState::Failed => bail!("{}", current.error),
                            SnapshotState::Saving => wait(start, Duration::from_secs(900))?,
                        }
                    }
                }
                println!("{}", snap.id);
                Ok(())
            }
            VmCommand::SnapshotStatus { vm, id } => {
                ensure!(api::valid_snapshot_id(&id), "invalid snapshot ID");
                let vm = self.find(&vm)?.id;
                let snapshot: serde_json::Value =
                    self.get(&format!("/v1/vms/{vm}/snapshots/{id}"))?;
                println!("{}", serde_json::to_string_pretty(&snapshot)?);
                ensure!(
                    snapshot["state"] != "failed",
                    "{}",
                    snapshot["error"].as_str().unwrap_or("snapshot failed")
                );
                Ok(())
            }
            VmCommand::SnapshotRestore { no_wait, vm, id } => {
                ensure!(api::valid_snapshot_id(&id), "invalid snapshot ID");
                let vm = self.find(&vm)?.id;
                let _: Guest = self.post(
                    &format!("/v1/vms/{vm}/snapshots/{id}/restore"),
                    &serde_json::json!({}),
                )?;
                if !no_wait {
                    let start = Instant::now();
                    loop {
                        let guest: Guest = self.get(&format!("/v1/vms/{vm}"))?;
                        if guest.state == State::Running && guest.snapshot_base == id {
                            break;
                        }
                        ensure!(
                            !guest.state.finished(),
                            "snapshot restore failed: {}",
                            guest.error
                        );
                        wait(start, Duration::from_secs(900))?;
                    }
                }
                println!("{vm}");
                Ok(())
            }
        }
    }

    fn execute_router(&self, command: RouterCommand) -> Result<()> {
        let collection = api::ROUTERS_PATH;
        let update = matches!(&command, RouterCommand::Update { .. });
        match command {
            RouterCommand::Create { config } | RouterCommand::Update { config } => {
                let file = fs::File::open(&config)
                    .with_context(|| format!("open {}", config.display()))?;
                let config: RouterConfig = serde_json::from_reader(file)?;
                let request = if update {
                    self.agent.put(format!(
                        "{}{}",
                        self.url,
                        named_resource(collection, &config.name)?
                    ))
                } else {
                    self.agent.post(format!("{}{collection}", self.url))
                };
                let response = request
                    .header("Authorization", format!("Bearer {}", self.token))
                    .send_json(&config)?;
                let config: serde_json::Value = checked(response)?.body_mut().read_json()?;
                println!("{}", serde_json::to_string_pretty(&config)?);
            }
            RouterCommand::List => {
                let routers: serde_json::Value = self.get(collection)?;
                println!("{}", serde_json::to_string_pretty(&routers)?);
            }
            RouterCommand::Status { name } => {
                let config: serde_json::Value = self.get(&named_resource(collection, &name)?)?;
                println!("{}", serde_json::to_string_pretty(&config)?);
            }
            RouterCommand::Nodes { name } => {
                let path = format!("{}/nodes", named_resource(collection, &name)?);
                let nodes: Vec<cluster::RouterNodeStatus> = self.get(&path)?;
                println!("{}", serde_json::to_string_pretty(&nodes)?);
            }
            RouterCommand::Delete { name } => {
                checked(
                    self.agent
                        .delete(format!(
                            "{}{}",
                            self.url,
                            named_resource(collection, &name)?
                        ))
                        .header("Authorization", format!("Bearer {}", self.token))
                        .call()?,
                )?;
            }
        }
        Ok(())
    }

    fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let response = self
            .agent
            .get(format!("{}{path}", self.url))
            .header("Authorization", format!("Bearer {}", self.token))
            .call()?;
        Ok(checked(response)?.body_mut().read_json()?)
    }
    fn post<T: DeserializeOwned>(&self, path: &str, value: &impl Serialize) -> Result<T> {
        let response = self
            .agent
            .post(format!("{}{path}", self.url))
            .header("Authorization", format!("Bearer {}", self.token))
            .send_json(value)?;
        Ok(checked(response)?.body_mut().read_json()?)
    }
    fn find(&self, name: &str) -> Result<Guest> {
        let guests: Vec<Guest> = self.get("/v1/vms")?;
        if let Some(guest) = guests.iter().find(|guest| guest.id == name) {
            return Ok(guest.clone());
        }
        let mut matching: Vec<_> = guests
            .into_iter()
            .filter(|guest| guest.name == name)
            .collect();
        ensure!(!matching.is_empty(), "unknown VM {name}");
        matching.sort_by_key(|guest| guest.state.finished());
        ensure!(
            matching.len() == 1 || !matching[0].state.finished() && matching[1].state.finished(),
            "ambiguous VM name; use its ID"
        );
        Ok(matching.remove(0))
    }
    fn snapshot_status(&self, vm: &str, id: &str) -> Result<Snapshot> {
        ensure!(api::valid_snapshot_id(id), "invalid snapshot ID");
        self.get(&format!("/v1/vms/{vm}/snapshots/{id}"))
    }
    fn send(&self, vm: &str, data: &[u8]) -> Result<()> {
        checked(
            self.agent
                .post(format!("{}/v1/vms/{vm}/console", self.url))
                .header("Authorization", format!("Bearer {}", self.token))
                .send(data)?,
        )?;
        Ok(())
    }
    fn start(
        &self,
        request: Request,
        no_wait: bool,
        node: Option<&str>,
        request_id: Option<&str>,
    ) -> Result<()> {
        let staging_agent = api_agent(
            Duration::from_secs(600),
            self.user_api,
            self.group.clone(),
            self.visibility.clone(),
        );
        let agent = if request.source_node.is_empty() {
            &self.agent
        } else {
            &staging_agent
        };
        let mut call = agent
            .post(format!("{}/v1/vms", self.url))
            .header("Authorization", format!("Bearer {}", self.token));
        if let Some(node) = node {
            ensure!(cluster::valid_name(node), "invalid node name");
            call = call.header("x-remu-target-node", node);
        }
        if let Some(request_id) = request_id {
            ensure!(cluster::valid_name(request_id), "invalid request ID");
            call = call.header("Idempotency-Key", request_id);
        }
        let guest: Guest = checked(call.send_json(&request)?)?.body_mut().read_json()?;
        if !no_wait {
            self.wait_vm(&guest.id, State::Running)?;
        }
        println!("{}", guest.id);
        Ok(())
    }
    fn change(&self, vm: &str, action: &str, target: State) -> Result<()> {
        // A group administrator may stop a private VM by ID without
        // receiving its name or being allowed to poll its private details.
        let id = if action == "stop"
            && vm
                .strip_prefix("vm-")
                .is_some_and(|id| id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit()))
        {
            vm.to_owned()
        } else {
            self.find(vm)?.id
        };
        let response: serde_json::Value =
            self.post(&format!("/v1/vms/{id}/{action}"), &serde_json::json!({}))?;
        let state: State = serde_json::from_value(response["state"].clone())?;
        if response.get("name").is_none() {
            println!("{id} {}", state_name(state));
            return Ok(());
        }
        if !(target == State::Stopped && state.finished()) {
            self.wait_vm(&id, target)?;
        }
        println!("{id} {}", state_name(target));
        Ok(())
    }
    fn wait_vm(&self, id: &str, target: State) -> Result<()> {
        let start = Instant::now();
        loop {
            let guest: Guest = self.get(&format!("/v1/vms/{id}"))?;
            if guest.state == target {
                return Ok(());
            }
            ensure!(
                !guest.state.finished(),
                "VM {} {}: {}",
                guest.id,
                state_name(guest.state),
                guest.error
            );
            wait(start, Duration::from_secs(120))?;
        }
    }

    fn console(&self, id: &str, log: bool, port: u8) -> Result<()> {
        let tty = io::stdin().is_terminal();
        let mut input_open = port == 0 && !log;
        let _raw = if tty && input_open {
            Some(RawTerminal::enter()?)
        } else {
            None
        };
        let mut offset = 0;
        let port_query = if port == 1 { "&port=1" } else { "" };
        let mut last_check = Instant::now();
        loop {
            let response = self
                .agent
                .get(format!(
                    "{}/v1/vms/{id}/console?offset={offset}{port_query}",
                    self.url
                ))
                .header("Authorization", format!("Bearer {}", self.token))
                .call()?;
            let mut response = checked(response)?;
            offset = response
                .headers()
                .get(api::CONSOLE_OFFSET)
                .context("console offset header missing")?
                .to_str()?
                .parse()?;
            let bytes = response.body_mut().read_to_vec()?;
            io::stdout().write_all(&bytes)?;
            io::stdout().flush()?;
            if log {
                return Ok(());
            }
            if last_check.elapsed() >= Duration::from_millis(350) {
                let guest: Guest = self.get(&format!("/v1/vms/{id}"))?;
                if guest.state.finished() && bytes.is_empty() {
                    return Ok(());
                }
                last_check = Instant::now();
            }
            if input_open {
                let mut poll = libc::pollfd {
                    fd: libc::STDIN_FILENO,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let count = unsafe { libc::poll(&mut poll, 1, 20) };
                if count < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() != io::ErrorKind::Interrupted {
                        return Err(err.into());
                    }
                }
                if count > 0 {
                    let mut buffer = [0; 1024];
                    let n = io::stdin().read(&mut buffer)?;
                    if n == 0 {
                        input_open = false;
                        continue;
                    }
                    let input = &buffer[..n];
                    let detach = tty
                        .then(|| input.iter().position(|&byte| byte == 29))
                        .flatten();
                    let payload = &input[..detach.unwrap_or(n)];
                    if !payload.is_empty() {
                        self.send(id, payload)?;
                    }
                    if detach.is_some() {
                        return Ok(());
                    }
                }
            } else {
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

fn named_resource(collection: &str, name: &str) -> Result<String> {
    ensure!(
        (1..=48).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "invalid resource name"
    );
    Ok(format!("{collection}/{name}"))
}

fn checked(
    mut response: ureq::http::Response<ureq::Body>,
) -> Result<ureq::http::Response<ureq::Body>> {
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status();
    let message = response.body_mut().read_to_string().unwrap_or_default();
    let json = serde_json::from_str::<serde_json::Value>(&message).ok();
    bail!(
        "{status}: {}",
        json.as_ref()
            .and_then(|value| value.get("error"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or(&message)
    );
}
fn wait(start: Instant, timeout: Duration) -> Result<()> {
    ensure!(
        start.elapsed() < timeout,
        "timed out waiting for server operation"
    );
    thread::sleep(Duration::from_millis(50));
    Ok(())
}
fn disk_capacity(bytes: u64) -> String {
    for (size, unit) in [(1 << 30, "GiB"), (1 << 20, "MiB"), (1 << 10, "KiB")] {
        if bytes != 0 && bytes % size == 0 {
            return format!("{} {unit}", bytes / size);
        }
    }
    format!("{bytes} B")
}

fn state_name(state: State) -> &'static str {
    match state {
        State::Starting => "starting",
        State::Running => "running",
        State::Pausing => "pausing",
        State::Paused => "paused",
        State::Resuming => "resuming",
        State::Stopping => "stopping",
        State::Stopped => "stopped",
        State::Failed => "failed",
    }
}

struct RawTerminal(libc::termios);
impl RawTerminal {
    fn enter() -> Result<Self> {
        let mut original = unsafe { std::mem::zeroed::<libc::termios>() };
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut original) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        let mut raw = original;
        unsafe {
            libc::cfmakeraw(&mut raw);
        }
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(Self(original))
    }
}
impl Drop for RawTerminal {
    fn drop(&mut self) {
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.0);
        }
    }
}
