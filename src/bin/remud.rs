use anyhow::{Context, Result, ensure};
use clap::{Parser, ValueEnum};
use remu::{api, cluster, server};
use std::{
    collections::BTreeMap,
    fs,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
};

#[derive(Clone, Copy, ValueEnum)]
enum Role {
    Combined,
    /// Run a controller and a network-only node without local VM hosting.
    CombinedNetworkonly,
    Controller,
    Node,
    Networkonly,
}

#[derive(Parser)]
#[command(
    version,
    about = "Manage remu virtual machines and cluster networking over REST"
)]
struct Options {
    #[arg(
        long,
        help = "API listener (node/networkonly: 0.0.0.0:8080; otherwise: 127.0.0.1:8080)"
    )]
    listen: Option<SocketAddr>,
    #[arg(long,default_value=api::ROOT)]
    snapshots: PathBuf,
    /// Shared CephFS ISO directory. Enables ISO storage on combined-networkonly.
    #[arg(long, env = "REMU_ISO_ROOT")]
    iso_root: Option<PathBuf>,
    #[arg(long)]
    token_file: Option<PathBuf>,
    #[arg(long, value_enum, default_value = "combined")]
    role: Role,
    /// Retain controller, storage and networking services without hosting local VMs.
    #[arg(long, conflicts_with = "networkonly")]
    disable_vm: bool,
    /// Default VM host for RAW copies from this storage node. Repeat per architecture.
    #[arg(long, requires = "disable_vm", value_name = "amd64=NODE|arm64=NODE")]
    raw_boot_target: Vec<String>,
    #[arg(
        long,
        conflicts_with = "role",
        help = "Shorthand for --role networkonly"
    )]
    networkonly: bool,
    #[arg(long, env = "REMU_DATABASE_URL", hide_env_values = true)]
    database_url: Option<String>,
    #[arg(long, default_value = "default")]
    cluster: String,
    #[arg(
        long,
        default_value = "0.0.0.0:8081",
        help = "Node API listener in combined and combined-networkonly modes"
    )]
    node_listen: SocketAddr,
    #[arg(long)]
    node_name: Option<String>,
    #[arg(long)]
    node_url: Option<String>,
    #[arg(long)]
    underlay_ip: Option<Ipv4Addr>,
    #[arg(long, default_value_t = 1450)]
    default_network_mtu: u32,
    #[arg(
        long,
        env = "REMU_INGRESS_BIND",
        default_value = "0.0.0.0",
        help = "IP address for cluster ingress listeners"
    )]
    ingress_bind: IpAddr,
}
#[tokio::main]
async fn main() -> Result<()> {
    let options = Options::parse();
    let role = if options.networkonly {
        Role::Networkonly
    } else {
        options.role
    };
    ensure!(
        !options.disable_vm || matches!(role, Role::Combined),
        "--disable-vm requires --role combined"
    );
    let listen = options.listen.unwrap_or_else(|| {
        match role {
            Role::Node | Role::Networkonly => "0.0.0.0:8080",
            _ => api::LISTEN,
        }
        .parse()
        .expect("valid default listener")
    });
    if matches!(role, Role::Networkonly) {
        return server::serve_network_only(listen, options.snapshots, options.token_file).await;
    }
    if matches!(role, Role::Node) {
        return server::serve(
            listen,
            options.snapshots,
            options.token_file,
            options.iso_root,
        )
        .await;
    }
    let database = options
        .database_url
        .context("REMU_DATABASE_URL is required for roles that run a controller")?;
    let network_only = matches!(role, Role::CombinedNetworkonly);
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&options.snapshots)?;
    let token = options
        .token_file
        .unwrap_or_else(|| options.snapshots.join("api.token"));
    if matches!(role, Role::Controller) {
        return cluster::serve(
            listen,
            token,
            database,
            options.cluster,
            None,
            options.default_network_mtu,
            options.ingress_bind,
        )
        .await;
    }
    let node_listen = options.node_listen;
    let overlapping_listeners = node_listen.port() == listen.port()
        && (node_listen.ip() == listen.ip() || node_listen.ip().is_unspecified());
    ensure!(
        node_listen.port() != 0 && !overlapping_listeners,
        "combined roles require a separate, fixed node listener"
    );
    let node_name = match options.node_name {
        Some(name) => name,
        None => fs::read_to_string("/proc/sys/kernel/hostname")?
            .trim()
            .to_owned(),
    };
    ensure!(
        cluster::valid_name(&node_name),
        "provide a valid --node-name"
    );
    let node_token = options.snapshots.join("node-api.token");
    ensure!(
        node_token != token,
        "cluster and local node require separate token files"
    );
    let local = cluster::RegisterNode {
        name: node_name,
        url: options
            .node_url
            .unwrap_or_else(|| format!("http://{}", cluster::local_node_address(node_listen))),
        token: server::token_at(&node_token)?,
        underlay_ip: options.underlay_ip,
    };
    let local = cluster::LocalNode {
        registration: local,
        listen: node_listen,
        shared_iso: options.iso_root.is_some(),
    };
    let mut raw_boot_targets = BTreeMap::new();
    for item in &options.raw_boot_target {
        let (arch, host) = item.split_once('=').context("expected --raw-boot-target ARCH=NODE")?;
        let arch = match arch {
            "amd64" => api::Architecture::X86_64,
            "arm64" => api::Architecture::Aarch64,
            _ => anyhow::bail!("--raw-boot-target requires amd64 or arm64"),
        };
        ensure!(cluster::valid_name(host) && host != local.registration.name, "invalid RAW boot target");
        ensure!(raw_boot_targets.insert(arch, host.to_owned()).is_none(), "duplicate RAW boot target");
    }
    let node = async {
        if network_only {
            server::serve_network_only_with_iso(
                node_listen,
                options.snapshots,
                Some(node_token),
                options.iso_root,
            )
            .await
        } else if options.disable_vm {
            server::serve_without_vms(
                node_listen,
                options.snapshots,
                Some(node_token),
                options.iso_root,
                raw_boot_targets,
            )
            .await
        } else {
            server::serve(
                node_listen,
                options.snapshots,
                Some(node_token),
                options.iso_root,
            )
            .await
        }
    };
    tokio::try_join!(
        node,
        cluster::serve(
            listen,
            token,
            database,
            options.cluster,
            Some(local),
            options.default_network_mtu,
            options.ingress_bind,
        ),
    )?;
    Ok(())
}
