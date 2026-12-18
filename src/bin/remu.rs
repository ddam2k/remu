use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser, Subcommand};
use remu::{
    api::{
        self, AutoscaleConfig, AutoscaleStatus, Boot, Guest, LanAttachment, Request, RestoreClock,
        RouterConfig, RouterServiceConfig, RouterServiceStatus, Snapshot, SnapshotKind,
        SnapshotState, State,
    },
    boot, cluster, disk, rbd,
};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    fs,
    io::{self, IsTerminal, Read, Write},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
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
    Cluster(ClusterCommand),
    #[command(subcommand)]
    Autoscale(AutoscaleCommand),
    #[command(subcommand)]
    Router(RouterCommand),
    #[command(subcommand)]
    Disk(DiskCommand),
    #[command(subcommand)]
    Group(GroupCommand),
    OvmfLicense,
}

#[derive(Subcommand)]
enum ClusterCommand {
    Status,
}

#[derive(Subcommand)]
enum GroupCommand {
    List,
    Quota { id: String },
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
    #[command(subcommand)]
    Service(RouterServiceCommand),
}

#[derive(Subcommand)]
enum RouterServiceCommand {
    /// Register a TCP service that restores a VM from a snapshot on request.
    Create {
        router: String,
        #[arg(long)]
        config: PathBuf,
    },
    List {
        router: String,
    },
    Status {
        router: String,
        service: String,
    },
    /// Close the endpoint and stop its managed VM.
    Delete {
        router: String,
        service: String,
    },
}
#[derive(Subcommand)]
enum AutoscaleCommand {
    /// Enable autoscaling on a TCP listener.
    Create(AutoscaleCreate),
    List,
    Status {
        name: String,
    },
    /// Close the listener and stop the group's VMs.
    Delete {
        name: String,
    },
}

#[derive(Args)]
struct AutoscaleCreate {
    #[arg(long)]
    name: String,
    #[arg(long, default_value_t = AutoscaleConfig::default().listen)]
    listen: SocketAddr,
    #[arg(long)]
    guest_port: u16,
    #[arg(long, default_value_t = AutoscaleConfig::default().min)]
    min: u16,
    #[arg(long, default_value_t = AutoscaleConfig::default().max)]
    max: u16,
    /// Per-VM budget for recent and still-open TCP connections combined.
    #[arg(long, default_value_t = AutoscaleConfig::default().connections_per_second)]
    connections_per_second: u32,
    /// Target vCPU utilization per VM (1–100%).
    #[arg(long)]
    cpu_target_percent: Option<u8>,
    /// Target guest memory utilization per VM (1–100%).
    #[arg(long)]
    memory_target_percent: Option<u8>,
    #[arg(long, default_value_t = AutoscaleConfig::default().idle_timeout_secs)]
    idle_timeout_secs: u64,
    /// How long demand must stay below serving capacity before draining one VM.
    #[arg(long, default_value_t = AutoscaleConfig::default().scale_in_delay_secs)]
    scale_in_delay_secs: u64,
    #[arg(long, default_value_t = AutoscaleConfig::default().request_timeout_secs)]
    request_timeout_secs: u64,
    #[arg(long, default_value_t = AutoscaleConfig::default().max_pending)]
    max_pending: usize,
    /// Existing RAW disk with a remu direct-boot profile.
    #[arg(
        long,
        required_unless_present = "snapshot",
        conflicts_with = "snapshot"
    )]
    disk: Option<String>,
    #[arg(long)]
    snapshot: Option<String>,
    #[arg(long, default_value_t = 512, requires = "disk")]
    mem: u32,
    #[arg(long, default_value_t = 1, requires = "disk")]
    cpus: u8,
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
    /// Register container-base from the Ubuntu UKI base on this node.
    ContainerBase { volumes: PathBuf },
}
#[derive(Subcommand)]
enum VmCommand {
    Start(Box<Start>),
    Restore(Box<Restore>),
    List {
        #[arg(long)]
        node: Option<String>,
    },
    Status {
        vm: String,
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
    /// Enable internet NAT on the primary LAN.
    #[arg(long)]
    lan_nat: bool,
    #[arg(long, default_value = "")]
    bridge_interface: String,
    #[arg(long, default_value = "")]
    bridge_link: String,
    #[arg(long, default_value = "")]
    bridge_key: String,
    #[arg(long, default_value = "")]
    bridge_helper: String,
    #[arg(long)]
    hostfwd: Vec<String>,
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
                    nat: self.lan_nat && self.lan.first() == Some(value),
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
        ensure!(
            !self.lan_nat || !self.lan.is_empty(),
            "--lan-nat requires --lan"
        );
        Ok(Request {
            name: self.name,
            network: self.network,
            lan,
            lan_cidr,
            lan_nat: self.lan_nat && lans.is_empty(),
            lans,
            bridge_interface: self.bridge_interface,
            bridge_link: self.bridge_link,
            bridge_key: self.bridge_key,
            bridge_helper: self.bridge_helper,
            hostfwd: self.hostfwd,
            exit_on_reboot: self.exit_on_reboot,
            ..Request::default()
        })
    }
}
#[derive(Args)]
struct Start {
    #[arg(long)]
    node: Option<String>,
    /// Registered node that owns the boot files; copy them to the selected node.
    #[arg(long)]
    source_node: Option<String>,
    /// Start a new VM from a snapshot's disk as a cold boot.
    #[arg(long, requires = "source_node", conflicts_with_all = ["disk", "boot_disk", "data_disk", "shared_folder", "cdrom", "seed", "kernel", "initrd", "bios", "create_disk"])]
    snapshot_template: Option<String>,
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
}
#[derive(Args)]
struct Restore {
    #[command(flatten)]
    network: Network,
    /// Select restore clock behavior. Defaults to rtc.
    #[arg(long, value_enum)]
    clock: Option<RestoreClock>,
    snapshot_id: String,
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
        Command::Disk(DiskCommand::ContainerBase { volumes }) => {
            ensure!(
                !options.user_api && options.group.is_none(),
                "container base registration is a host operation"
            );
            println!("{}", disk::container::register_base(&volumes)?.display());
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
        Command::Cluster(ClusterCommand::Status) => {
            let client = client()?;
            let status: cluster::ClusterStatus = client.get("/v1/cluster/status")?;
            println!("{}", serde_json::to_string_pretty(&status)?);
            Ok(())
        }
        Command::Autoscale(command) => client()?.execute_autoscale(command),
        Command::Router(command) => client()?.execute_router(command),
        Command::Group(command) => {
            let path = match command {
                GroupCommand::List => "/v1/groups".to_owned(),
                GroupCommand::Quota { id } => {
                    ensure!(cluster::valid_name(&id), "invalid group ID");
                    format!("/v1/groups/{id}/quota")
                }
            };
            let result: serde_json::Value = client()?.get(&path)?;
            println!("{}", serde_json::to_string_pretty(&result)?);
            Ok(())
        }
    }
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

    fn service_groups(&self, command: ServiceGroupCommand) -> Result<()> {
        const PATH: &str = "/v1/service-groups";
        match command {
            ServiceGroupCommand::Create {
                name,
                lan,
                source_node,
                guest_port,
                snapshot,
                boot_json,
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
                    lan,
                    source_node,
                    protocol: "tcp".into(),
                    guest_port,
                    snapshot_id: snapshot.unwrap_or_default(),
                    boot,
                    readiness: None,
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
                let group: cluster::ServiceGroupStatus = self.post(PATH, &config)?;
                println!("{}", serde_json::to_string_pretty(&group)?);
            }
            ServiceGroupCommand::List => {
                let groups: Vec<cluster::ServiceGroupStatus> = self.get(PATH)?;
                println!("{}", serde_json::to_string_pretty(&groups)?);
            }
            ServiceGroupCommand::Show { name } => {
                let group: cluster::ServiceGroupStatus = self.get(&named_resource(PATH, &name)?)?;
                println!("{}", serde_json::to_string_pretty(&group)?);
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
                let network: cluster::NetworkStatus = self.post(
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
                let networks: Vec<cluster::NetworkStatus> = self.get("/v1/networks")?;
                println!("{}", serde_json::to_string_pretty(&networks)?);
            }
            NetworkCommand::Show { name } => {
                let network: cluster::NetworkStatus =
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
                let forwards: Vec<cluster::NetworkForwardStatus> =
                    self.get("/v1/network-forwards")?;
                println!("{}", serde_json::to_string_pretty(&forwards)?);
            }
            NetworkForwardCommand::Show { name } => {
                let forward: cluster::NetworkForwardStatus =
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
                    "{:<18} {:<13} {:<4} {:>5} {:>10} {:>14} {:>5}",
                    "NODE", "STATE", "NET", "VCPU", "MEM(MiB)", "DISK FREE", "VMS"
                );
                for node in nodes {
                    println!(
                        "{:<18} {:<13} {:<4} {:>5} {:>10} {:>14} {:>5}",
                        node.name,
                        node.state,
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
                    disk,
                    data_disks: start.data_disk,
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
                }
                self.start(
                    request,
                    no_wait,
                    start.node.as_deref(),
                    start.request_id.as_deref(),
                )
            }
            VmCommand::Restore(restore) => {
                let no_wait = restore.network.no_wait;
                let mut request = restore.network.request()?;
                request.snapshot_id = restore.snapshot_id;
                request.restore_clock = restore.clock;
                self.start(request, no_wait, None, None)
            }
            VmCommand::List { node } => {
                let guests: Vec<Guest> = self.get("/v1/vms")?;
                println!(
                    "{:<36} {:<18} {:<13} {:>4} {:>8} {:>14}  NODE",
                    "ID", "NAME", "STATE", "VCPU", "MEM(MiB)", "DISK"
                );
                for guest in guests.into_iter().filter(|guest| {
                    node.as_ref()
                        .is_none_or(|name| guest.node.as_ref() == Some(name))
                }) {
                    let cpus = guest.cpus.map_or_else(|| "-".into(), |n| n.to_string());
                    let memory = guest
                        .memory_mib
                        .map_or_else(|| "-".into(), |n| n.to_string());
                    let disk = guest.disk_bytes.map_or_else(|| "-".into(), disk_capacity);
                    println!(
                        "{:<36} {:<18} {:<13} {:>4} {:>8} {:>14}  {}",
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
                    );
                }
                Ok(())
            }
            VmCommand::Status { vm } => {
                let guest = self.find(&vm)?;
                println!("{}", serde_json::to_string_pretty(&guest)?);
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
                let snapshot = self.snapshot_status(&self.find(&vm)?.id, &id)?;
                println!("{}", serde_json::to_string_pretty(&snapshot)?);
                ensure!(
                    snapshot.state != SnapshotState::Failed,
                    "{}",
                    snapshot.error
                );
                Ok(())
            }
        }
    }

    fn execute_autoscale(&self, command: AutoscaleCommand) -> Result<()> {
        let path = api::AUTOSCALE_PATH;
        match command {
            AutoscaleCommand::Create(options) => {
                let config = AutoscaleConfig {
                    name: options.name,
                    listen: options.listen,
                    guest_port: options.guest_port,
                    min: options.min,
                    max: options.max,
                    connections_per_second: options.connections_per_second,
                    cpu_target_percent: options.cpu_target_percent,
                    memory_target_percent: options.memory_target_percent,
                    idle_timeout_secs: options.idle_timeout_secs,
                    scale_in_delay_secs: options.scale_in_delay_secs,
                    request_timeout_secs: options.request_timeout_secs,
                    max_pending: options.max_pending,
                    snapshot_id: options.snapshot.unwrap_or_default(),
                    boot: options.disk.map(|disk| Boot {
                        disk,
                        fast_boot: true,
                        disk_controller: "virtio-blk".into(),
                        nic: "virtio-net".into(),
                        memory_mib: options.mem,
                        cpus: options.cpus,
                        ..Boot::default()
                    }),
                };
                let status: AutoscaleStatus = self.post(path, &config)?;
                println!("{}", serde_json::to_string_pretty(&status)?);
            }
            AutoscaleCommand::List => {
                let groups: Vec<AutoscaleStatus> = self.get(path)?;
                println!("{}", serde_json::to_string_pretty(&groups)?);
            }
            AutoscaleCommand::Status { name } => {
                let status: AutoscaleStatus = self.get(&format!("{path}/{name}"))?;
                println!("{}", serde_json::to_string_pretty(&status)?);
            }
            AutoscaleCommand::Delete { name } => {
                checked(
                    self.agent
                        .delete(format!("{}{path}/{name}", self.url))
                        .header("Authorization", format!("Bearer {}", self.token))
                        .call()?,
                )?;
            }
        }
        Ok(())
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
                let config: RouterConfig = checked(response)?.body_mut().read_json()?;
                println!("{}", serde_json::to_string_pretty(&config)?);
            }
            RouterCommand::List => {
                let routers: Vec<RouterConfig> = self.get(collection)?;
                println!("{}", serde_json::to_string_pretty(&routers)?);
            }
            RouterCommand::Status { name } => {
                let config: RouterConfig = self.get(&named_resource(collection, &name)?)?;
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
            RouterCommand::Service(command) => self.execute_router_service(command)?,
        }
        Ok(())
    }

    fn execute_router_service(&self, command: RouterServiceCommand) -> Result<()> {
        let router = match &command {
            RouterServiceCommand::Create { router, .. }
            | RouterServiceCommand::List { router }
            | RouterServiceCommand::Status { router, .. }
            | RouterServiceCommand::Delete { router, .. } => router,
        };
        let path = format!("{}/services", named_resource(api::ROUTERS_PATH, router)?);
        match command {
            RouterServiceCommand::Create { config, .. } => {
                let file = fs::File::open(&config)
                    .with_context(|| format!("open {}", config.display()))?;
                let config: RouterServiceConfig = serde_json::from_reader(file)?;
                let status: RouterServiceStatus = self.post(&path, &config)?;
                println!("{}", serde_json::to_string_pretty(&status)?);
            }
            RouterServiceCommand::List { .. } => {
                let services: Vec<RouterServiceStatus> = self.get(&path)?;
                println!("{}", serde_json::to_string_pretty(&services)?);
            }
            RouterServiceCommand::Status { service, .. } => {
                let status: RouterServiceStatus = self.get(&named_resource(&path, &service)?)?;
                println!("{}", serde_json::to_string_pretty(&status)?);
            }
            RouterServiceCommand::Delete { service, .. } => {
                checked(
                    self.agent
                        .delete(format!("{}{}", self.url, named_resource(&path, &service)?))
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
        let id = self.find(vm)?.id;
        let guest: Guest = self.post(&format!("/v1/vms/{id}/{action}"), &serde_json::json!({}))?;
        if !(target == State::Stopped && guest.state.finished()) {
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
