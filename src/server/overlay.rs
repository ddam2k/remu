use super::{App, Http, bad, conflict, internal};
use crate::cluster::{NetworkApplied, NetworkApply, NetworkRemove, valid_name};
use anyhow::{Context, Result, bail, ensure};
use axum::{Json, extract::State, http::HeaderMap};
use serde_json::Value;
use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    net::Ipv4Addr,
    os::fd::AsRawFd,
    os::unix::fs::OpenOptionsExt,
    process::Command,
};

pub(super) async fn apply(
    State(app): State<App>,
    headers: HeaderMap,
    Json(wanted): Json<NetworkApply>,
) -> Http<Json<NetworkApplied>> {
    app.auth(&headers)?;
    validate(&wanted).map_err(bad)?;
    let app_for_worker = app.clone();
    let applied = tokio::task::spawn_blocking(move || {
        // Keep the lock through device changes so concurrent controllers cannot apply
        // different generations to the same local VXLAN in reverse order.
        let mut state = app_for_worker.0.overlays.lock().unwrap();
        let key = (wanted.cluster.clone(), wanted.name.clone());
        ensure!(
            app_for_worker
                .0
                .overlay_removals
                .lock()
                .unwrap()
                .get(&key)
                .is_none_or(|generation| *generation < wanted.generation),
            "stale deleted network generation"
        );
        if state
            .keys()
            .any(|(cluster, name)| name == &wanted.name && cluster != &wanted.cluster)
        {
            bail!("LAN name is already managed by another cluster");
        }
        if state
            .get(&key)
            .is_some_and(|old| old.generation > wanted.generation)
        {
            bail!("stale network generation");
        }
        if let Some(old) = state.get(&key) {
            ensure!(
                old.cidr == wanted.cidr && old.nat_enabled == wanted.nat_enabled,
                "LAN CIDR or NAT policy cannot change while its TAP is attached"
            );
        }
        let result = configure(&wanted)?;
        if !state.contains_key(&key) {
            let tap = open_tap(&result.tap)?;
            app_for_worker.0.lans.connect_uplink(
                &wanted.name,
                &wanted.cidr,
                wanted.nat_enabled,
                wanted.gateway_owner,
                wanted.local,
                tap,
            )?;
        } else {
            app_for_worker
                .0
                .lans
                .set_gateway_owner(&wanted.name, wanted.gateway_owner)?;
        }
        state.insert(key, wanted);
        Ok::<_, anyhow::Error>(result)
    })
    .await
    .map_err(internal)?
    .map_err(|error| conflict(&format!("{error:#}")))?;
    Ok(Json(applied))
}

pub(super) async fn remove(
    State(app): State<App>,
    headers: HeaderMap,
    Json(wanted): Json<NetworkRemove>,
) -> Http<axum::http::StatusCode> {
    app.auth(&headers)?;
    if !valid_name(&wanted.cluster)
        || !valid_name(&wanted.name)
        || !(1..=16777215).contains(&wanted.vni)
        || wanted.generation <= 0
    {
        return Err(bad("invalid network removal"));
    }
    tokio::task::spawn_blocking(move || {
        let mut overlays = app.0.overlays.lock().unwrap();
        let key = (wanted.cluster.clone(), wanted.name.clone());
        if let Some(old) = overlays.get(&key) {
            ensure!(
                old.vni == wanted.vni && old.generation <= wanted.generation,
                "stale network removal"
            );
        }
        {
            let mut removals = app.0.overlay_removals.lock().unwrap();
            let generation = removals.entry(key.clone()).or_default();
            ensure!(*generation <= wanted.generation, "stale network removal");
            *generation = wanted.generation;
        }
        for (tag, kind) in [('t', "tap"), ('v', "vxlan"), ('b', "bridge")] {
            let device = name(&wanted.cluster, wanted.vni, tag);
            if let Some(current) = link_kind(&device)? {
                ensure!(current == kind, "network device kind mismatch");
                let links: Vec<Value> =
                    serde_json::from_str(&command("ip", &["-j", "link", "show", "dev", &device])?)?;
                let expected = format!("remu:{}:{}:{kind}", wanted.cluster, wanted.vni);
                ensure!(
                    links.first().and_then(|link| link["ifalias"].as_str())
                        == Some(expected.as_str()),
                    "network device belongs to another network"
                );
            }
        }
        app.0.lans.disconnect_uplink(&wanted.name)?;
        overlays.remove(&key);
        for tag in ['t', 'v', 'b'] {
            let device = name(&wanted.cluster, wanted.vni, tag);
            if link_kind(&device)?.is_some() {
                if tag == 't' {
                    command("ip", &["tuntap", "del", "dev", &device, "mode", "tap"])?;
                } else {
                    command("ip", &["link", "delete", "dev", &device])?;
                }
            }
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .map_err(internal)?
    .map_err(|error| conflict(&format!("{error:#}")))?;
    Ok(axum::http::StatusCode::NO_CONTENT)
}

fn validate(wanted: &NetworkApply) -> Result<()> {
    ensure!(
        valid_name(&wanted.cluster) && valid_name(&wanted.name),
        "invalid network identity"
    );
    ensure!((1..=16_777_215).contains(&wanted.vni), "invalid VXLAN VNI");
    ensure!((576..=9000).contains(&wanted.mtu), "invalid network MTU");
    ensure!(wanted.generation > 0, "invalid network generation");
    ensure!(
        !wanted.gateway_owner || wanted.nat_enabled,
        "gateway owner requires NAT on the LAN"
    );
    crate::net::network_range(&wanted.cidr)?;
    ensure!(
        wanted.local.is_private(),
        "underlay must be a private IPv4 address"
    );
    ensure!(wanted.peers.len() <= 1024, "too many VXLAN peers");
    let mut unique = HashSet::new();
    for peer in &wanted.peers {
        ensure!(
            peer.is_private() && *peer != wanted.local && unique.insert(*peer),
            "invalid VXLAN peer"
        );
    }
    Ok(())
}

fn command(binary: &str, args: &[&str]) -> Result<String> {
    let output = Command::new(binary)
        .args(args)
        .output()
        .with_context(|| format!("run {binary}"))?;
    if !output.status.success() {
        bail!(
            "{} {}: {}",
            binary,
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8(output.stdout)?)
}

fn name(cluster: &str, vni: u32, kind: char) -> String {
    let hash = cluster.bytes().fold(2166136261u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(16777619)
    });
    format!("rm{:04x}{kind}{vni:06x}", hash & 0xffff)
}

fn link_kind(device: &str) -> Result<Option<String>> {
    let output = Command::new("ip")
        .args(["-j", "-d", "link", "show", "dev", device])
        .output()?;
    if !output.status.success() {
        return Ok(None);
    }
    let links: Vec<Value> = serde_json::from_slice(&output.stdout)?;
    let link = links.first().context("missing network link details")?;
    Ok(Some(classify_link(link).to_owned()))
}

fn classify_link(link: &Value) -> &str {
    let kind = link["linkinfo"]["info_kind"].as_str().unwrap_or("unknown");
    // Linux 4.9 reports the TUN driver without IFLA_TUN_TYPE. A TAP
    // is an Ethernet link, while a layer-3 TUN has a different link type.
    if kind == "tun" && link["link_type"] == "ether" {
        "tap"
    } else {
        kind
    }
}

fn open_tap(name: &str) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open("/dev/net/tun")?;
    let mut request = unsafe { std::mem::zeroed::<libc::ifreq>() };
    for (dest, src) in request.ifr_name.iter_mut().zip(name.bytes()) {
        *dest = src as libc::c_char;
    }
    request.ifr_ifru.ifru_flags = (libc::IFF_TAP | libc::IFF_NO_PI) as libc::c_short;
    if unsafe { libc::ioctl(file.as_raw_fd(), 0x400454ca, &request) } != 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("attach TAP {name}"));
    }
    Ok(file)
}

fn ensure_link(device: &str, kind: &str, alias: &str, add: &[&str]) -> Result<()> {
    if let Some(actual) = link_kind(device)? {
        ensure!(actual == kind, "{device} is not a {kind} device");
        let links: Vec<Value> =
            serde_json::from_str(&command("ip", &["-j", "link", "show", "dev", device])?)?;
        ensure!(
            links.first().and_then(|link| link["ifalias"].as_str()) == Some(alias),
            "{device} belongs to another network"
        );
    } else {
        command("ip", add)?;
        if let Err(error) = command("ip", &["link", "set", "dev", device, "alias", alias]) {
            let _ = command("ip", &["link", "delete", "dev", device]);
            return Err(error);
        }
    }
    Ok(())
}

fn underlay_mtu(local: Ipv4Addr) -> Result<u32> {
    let addresses: Vec<Value> =
        serde_json::from_str(&command("ip", &["-j", "-4", "addr", "show"])?)?;
    for interface in addresses {
        let found = interface["addr_info"].as_array().is_some_and(|addresses| {
            addresses
                .iter()
                .any(|addr| addr["local"] == local.to_string())
        });
        if found {
            return interface["mtu"]
                .as_u64()
                .and_then(|mtu| u32::try_from(mtu).ok())
                .context("underlay MTU unavailable");
        }
    }
    bail!("underlay IP {local} is not assigned to this host")
}

fn configure(wanted: &NetworkApply) -> Result<NetworkApplied> {
    let physical_mtu = underlay_mtu(wanted.local)?;
    ensure!(
        wanted.mtu.saturating_add(50) <= physical_mtu,
        "network MTU exceeds underlay MTU minus VXLAN overhead"
    );
    let bridge = name(&wanted.cluster, wanted.vni, 'b');
    let vxlan = name(&wanted.cluster, wanted.vni, 'v');
    let tap = name(&wanted.cluster, wanted.vni, 't');
    let bridge_alias = format!("remu:{}:{}:bridge", wanted.cluster, wanted.vni);
    let vxlan_alias = format!("remu:{}:{}:vxlan", wanted.cluster, wanted.vni);
    let tap_alias = format!("remu:{}:{}:tap", wanted.cluster, wanted.vni);
    let vni = wanted.vni.to_string();
    let local = wanted.local.to_string();
    let mtu = wanted.mtu.to_string();
    ensure_link(
        &bridge,
        "bridge",
        &bridge_alias,
        &["link", "add", "name", &bridge, "type", "bridge"],
    )?;
    ensure_link(
        &vxlan,
        "vxlan",
        &vxlan_alias,
        &[
            "link",
            "add",
            "name",
            &vxlan,
            "type",
            "vxlan",
            "id",
            &vni,
            "local",
            &local,
            "dstport",
            "4789",
            "nolearning",
        ],
    )?;
    ensure_link(
        &tap,
        "tap",
        &tap_alias,
        &["tuntap", "add", "dev", &tap, "mode", "tap"],
    )?;
    // An existing owned device may have survived a daemon restart. Verify the
    // parameters that cannot safely be changed in place.
    let details = command("ip", &["-d", "link", "show", "dev", &vxlan])?;
    ensure!(
        details.contains(&format!("vxlan id {vni} ")),
        "VXLAN VNI mismatch"
    );
    ensure!(
        details.contains(&format!("local {local} ")),
        "VXLAN local address mismatch"
    );
    command("ip", &["link", "set", "dev", &bridge, "mtu", &mtu])?;
    command("ip", &["link", "set", "dev", &vxlan, "mtu", &mtu])?;
    command("ip", &["link", "set", "dev", &tap, "mtu", &mtu])?;
    command("ip", &["link", "set", "dev", &vxlan, "master", &bridge])?;
    command("ip", &["link", "set", "dev", &tap, "master", &bridge])?;
    command("ip", &["link", "set", "dev", &bridge, "up"])?;
    command("ip", &["link", "set", "dev", &vxlan, "up"])?;
    command("ip", &["link", "set", "dev", &tap, "up"])?;

    let entries: Vec<Value> =
        serde_json::from_str(&command("bridge", &["-j", "fdb", "show", "dev", &vxlan])?)?;
    let desired: HashSet<String> = wanted.peers.iter().map(ToString::to_string).collect();
    let mut actual = HashSet::new();
    for entry in entries {
        if entry["mac"] != "00:00:00:00:00:00" {
            continue;
        }
        let Some(peer) = entry["dst"].as_str() else {
            continue;
        };
        if !desired.contains(peer) {
            command(
                "bridge",
                &[
                    "fdb",
                    "del",
                    "00:00:00:00:00:00",
                    "dev",
                    &vxlan,
                    "dst",
                    peer,
                    "self",
                ],
            )?;
        } else {
            actual.insert(peer.to_owned());
        }
    }
    for peer in &wanted.peers {
        let peer = peer.to_string();
        if !actual.contains(&peer) {
            command(
                "bridge",
                &[
                    "fdb",
                    "append",
                    "00:00:00:00:00:00",
                    "dev",
                    &vxlan,
                    "dst",
                    &peer,
                    "self",
                    "permanent",
                ],
            )?;
        }
    }
    Ok(NetworkApplied {
        generation: wanted.generation,
        peer_count: desired.len(),
        bridge,
        vxlan,
        tap,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_fit_linux_interface_limit() {
        assert!(name("cluster-xyz", 16_777_215, 'v').len() <= 15);
        assert_ne!(name("a", 1, 'v'), name("a", 2, 'v'));
    }

    #[test]
    fn recognizes_tap_on_older_kernels() {
        let tap = serde_json::json!({"link_type": "ether", "linkinfo": {"info_kind": "tun", "info_data": {}}});
        assert_eq!(classify_link(&tap), "tap");
        let tun = serde_json::json!({"link_type": "none", "linkinfo": {"info_kind": "tun"}});
        assert_eq!(classify_link(&tun), "tun");
        let veth = serde_json::json!({"link_type": "ether", "linkinfo": {"info_kind": "veth"}});
        assert_eq!(classify_link(&veth), "veth");
    }

    #[test]
    fn rejects_untrusted_endpoints() {
        let config = NetworkApply {
            cluster: "lab".into(),
            name: "default".into(),
            vni: 1,
            mtu: 1450,
            generation: 1,
            local: "10.1.0.1".parse().unwrap(),
            peers: vec!["127.0.0.1".parse().unwrap()],
            cidr: "10.42.0.0/24".into(),
            nat_enabled: false,
            gateway_owner: false,
        };
        assert!(validate(&config).is_err());
    }

    #[test]
    fn kernel_vxlan_join_and_peer_update() {
        if std::env::var_os("REMU_OVERLAY_TEST_CHILD").is_none() {
            // Root already has the capabilities needed for the separate
            // network namespace. Some kernels restrict VXLAN FDB deletion
            // from a nested unprivileged user namespace.
            let namespace = if unsafe { libc::geteuid() } == 0 {
                "-n"
            } else {
                "-Urn"
            };
            let result = Command::new("unshare")
                .arg(namespace)
                .env("REMU_OVERLAY_TEST_CHILD", "1")
                .arg(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "server::overlay::tests::kernel_vxlan_join_and_peer_update",
                    "--nocapture",
                ])
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            return;
        }
        command("ip", &["link", "add", "underlay0", "type", "dummy"]).unwrap();
        command("ip", &["addr", "add", "10.230.0.1/24", "dev", "underlay0"]).unwrap();
        command("ip", &["link", "set", "underlay0", "up"]).unwrap();
        let mut config = NetworkApply {
            cluster: "lab".into(),
            name: "default".into(),
            vni: 123,
            mtu: 1450,
            generation: 1,
            local: "10.230.0.1".parse().unwrap(),
            peers: vec!["10.230.0.2".parse().unwrap()],
            cidr: "10.42.0.0/24".into(),
            nat_enabled: false,
            gateway_owner: false,
        };
        let mut invalid = config.clone();
        invalid.local = "10.230.0.3".parse().unwrap();
        assert!(configure(&invalid).is_err());
        let applied = configure(&config).unwrap();
        assert_eq!(applied.peer_count, 1);
        configure(&config).unwrap();
        let entries = command("bridge", &["-j", "fdb", "show", "dev", &applied.vxlan]).unwrap();
        assert!(entries.contains("10.230.0.2"));
        config.generation = 2;
        config.peers.clear();
        configure(&config).unwrap();
        let entries = command("bridge", &["-j", "fdb", "show", "dev", &applied.vxlan]).unwrap();
        assert!(!entries.contains("10.230.0.2"));
    }
}
