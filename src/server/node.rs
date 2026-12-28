use super::{App, Http, bad, conflict, internal};
use crate::{
    api::{Boot, State as VmState},
    boot,
    cluster::{DiskDemand, NodeSample, Resources},
    disk::MAX_DISK,
    net::{Delivery, ProxyStream, RoutedTcp},
};
use anyhow::{Context, Result};
use axum::{
    Json,
    extract::{Path as UrlPath, State},
    http::HeaderMap,
};
use serde::{Deserialize, Serialize};
use std::{
    ffi::CString,
    fs,
    mem::MaybeUninit,
    os::unix::net::UnixStream,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
    thread,
    time::{Duration, Instant},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TcpProbe {
    port: u16,
    #[serde(default)]
    path: String,
}

#[derive(Serialize)]
pub(super) struct ProbeStatus {
    ready: bool,
}

pub(super) async fn tcp_probe(
    State(app): State<App>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
    Json(probe): Json<TcpProbe>,
) -> Http<Json<ProbeStatus>> {
    if probe.port == 0 || (!probe.path.is_empty() && !crate::api::valid_health_path(&probe.path)) {
        return Err(bad("invalid readiness port"));
    }
    let entry = app.guest(&headers, &id)?;
    let (server, client) = UnixStream::pair().map_err(internal)?;
    // The virtual TCP pump runs with the machine lock held. It must never
    // block waiting for a probe client to write or close while the guest
    // still needs to execute to produce the HTTP response.
    server.set_nonblocking(true).map_err(internal)?;
    client.set_nonblocking(true).map_err(internal)?;
    let (route, receipt) = RoutedTcp::new(ProxyStream::Local(server), probe.port);
    {
        let mut state = entry.state.lock().unwrap();
        if state.info.state != VmState::Running || state.info.lan.is_none() {
            return Err(conflict("VM is not running with a LAN interface"));
        }
        state.routed.push_back(route);
    }
    entry.notify();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match receipt.state() {
            Delivery::Connected | Delivery::Closed => {
                if !probe.path.is_empty() {
                    let stream = tokio::net::UnixStream::from_std(client).map_err(internal)?;
                    if !matches!(
                        tokio::time::timeout(
                            Duration::from_secs(2),
                            http_ready(stream, &probe.path)
                        )
                        .await,
                        Ok(Ok(true))
                    ) {
                        return Err(conflict("guest HTTP readiness check failed"));
                    }
                }
                return Ok(Json(ProbeStatus { ready: true }));
            }
            Delivery::Retry | Delivery::Cancelled => {
                return Err(conflict("guest TCP service is unavailable"));
            }
            Delivery::Connecting => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
    receipt.cancel_pending();
    Err(conflict("guest TCP readiness timed out"))
}

async fn http_ready(mut stream: tokio::net::UnixStream, path: &str) -> std::io::Result<bool> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    let mut line = Vec::new();
    while line.len() < 1024 {
        let byte = stream.read_u8().await?;
        if byte == b'\n' {
            let mut fields = std::str::from_utf8(&line)
                .unwrap_or_default()
                .split_ascii_whitespace();
            return Ok(fields
                .next()
                .is_some_and(|version| version.starts_with("HTTP/1."))
                && fields
                    .next()
                    .and_then(|code| code.parse::<u16>().ok())
                    .is_some_and(|code| (200..300).contains(&code)));
        }
        line.push(byte);
    }
    Ok(false)
}

#[cfg(test)]
mod readiness_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn readiness_requires_successful_http_response() -> Result<()> {
        for (response, expected) in [
            ("HTTP/1.1 200 OK\r\n", true),
            ("HTTP/1.1 503 Starting\r\n", false),
        ] {
            let (client, mut guest) = tokio::net::UnixStream::pair()?;
            let guest = tokio::spawn(async move {
                let prefix = b"GET /health HTTP/1.1\r\n";
                let mut request = vec![0; prefix.len()];
                guest.read_exact(&mut request).await.unwrap();
                assert_eq!(request, prefix);
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(guest.read_u8().await.unwrap());
                }
                guest.write_all(response.as_bytes()).await.unwrap();
            });
            assert_eq!(http_ready(client, "/health").await?, expected);
            guest.await?;
        }
        Ok(())
    }
}

pub(super) async fn resources(
    State(app): State<App>,
    headers: HeaderMap,
) -> Http<Json<NodeSample>> {
    app.auth(&headers)?;
    if app.0.mode != super::NodeMode::Hosting {
        let network_only = app.0.mode == super::NodeMode::NetworkOnly;
        let (disk_bytes, disk_free_bytes) = if network_only {
            (0, 0)
        } else {
            disk_space(&app.0.store.root).map_err(internal)?
        };
        return Ok(Json(NodeSample {
            instance: app.0.instance.clone(),
            architecture: crate::api::Architecture::native(),
            network_only,
            vm_disabled: true,
            raw_boot_targets: app.0.raw_boot_targets.clone(),
            container_vms: false,
            total: Resources { disk_bytes, ..Resources::default() },
            memory_available_mib: 0,
            disk_free_bytes,
            guests: Vec::new(),
            dxg_proxy_available: false,
            gpu_proxy: None,
            gpu_devices: crate::gpu::inventory()
                .into_iter()
                .map(|mut device| {
                    device.available = false;
                    device.reason = "VM hosting is disabled on this node".into();
                    device
                })
                .collect(),
            forwards: app.0.lans.forward_loads(),
        }));
    }
    let memory = fs::read_to_string("/proc/meminfo").map_err(internal)?;
    let memory_mib = |label: &str| -> Result<u64> {
        Ok(memory
            .lines()
            .find_map(|line| line.strip_prefix(label))
            .and_then(|value| value.split_whitespace().next())
            .context("missing host memory metric")?
            .parse::<u64>()?
            / 1024)
    };
    let (disk_bytes, disk_free_bytes) = disk_space(&app.0.store.root).map_err(internal)?;
    let total = Resources {
        cpus: thread::available_parallelism().map_or(1, |n| n.get() as u64),
        memory_mib: memory_mib("MemTotal:").map_err(internal)?,
        disk_bytes,
    };
    let guests: Vec<crate::api::Guest> = app
        .0
        .guests
        .lock()
        .unwrap()
        .values()
        .map(|entry| entry.state.lock().unwrap().guest())
        .collect();
    let mut gpu_devices = crate::gpu::inventory();
    let occupied: std::collections::BTreeSet<_> = gpu_devices
        .iter()
        .filter(|device| {
            guests
                .iter()
                .any(|guest| !guest.state.finished() && guest.gpu_devices.contains(&device.address))
        })
        .filter_map(|device| device.iommu_group.clone())
        .collect();
    for device in &mut gpu_devices {
        if device
            .iommu_group
            .as_ref()
            .is_some_and(|group| occupied.contains(group))
        {
            device.available = false;
            device.reason = "IOMMU group is assigned to an active VM".into();
        }
    }
    let (dxg_proxy_available, gpu_proxy) = tokio::task::spawn_blocking(|| {
        (crate::dxg::available().is_ok(), crate::dxg::proxy_info())
    })
    .await
    .map_err(internal)?;
    Ok(Json(NodeSample {
        instance: app.0.instance.clone(),
        architecture: crate::api::Architecture::native(),
        network_only: false,
        vm_disabled: false,
        raw_boot_targets: Default::default(),
        container_vms: true,
        total,
        memory_available_mib: memory_mib("MemAvailable:").map_err(internal)?,
        disk_free_bytes,
        guests,
        gpu_devices,
        dxg_proxy_available,
        gpu_proxy,
        forwards: app.0.lans.forward_loads(),
    }))
}

pub(super) async fn boot_profile(
    State(app): State<App>,
    headers: HeaderMap,
    Json(request): Json<crate::api::BootProfileRequest>,
) -> Http<Json<crate::api::BootProfileResult>> {
    app.auth(&headers)?;
    if request.disk.is_empty() || crate::rbd::is_uri(&request.disk) {
        return Err(bad("boot profiles require a stopped RAW disk"));
    }
    let volumes = app.0.store.root.join("volumes");
    let result = tokio::task::spawn_blocking(move || {
        if request.extract {
            boot::offline::extract(Path::new(&request.disk), &volumes)
        } else {
            boot::offline::ready(&request.disk)
        }
    })
    .await
    .map_err(internal)?;
    Ok(Json(crate::api::BootProfileResult {
        available: result.is_ok(),
        error: result.err().map(|error| format!("{error:#}")),
    }))
}

pub(super) async fn inspect(
    State(app): State<App>,
    headers: HeaderMap,
    Json(boot): Json<Boot>,
) -> Http<Json<DiskDemand>> {
    app.auth(&headers)?;
    boot::validate(&boot).map_err(bad)?;
    super::validate_host_boot(&boot).map_err(|error| conflict(&error.to_string()))?;
    if boot.guest_agent_install {
        boot::guest_agent::preflight().map_err(|error| conflict(&format!("{error:#}")))?;
        let volumes = app.0.store.root.join("volumes");
        let config = boot.clone();
        tokio::task::spawn_blocking(move || boot::offline::check_agent_disk(&config, &volumes))
            .await.map_err(internal)?
            .map_err(|error| conflict(&format!("{error:#}")))?;
    }
    crate::gpu::available(&boot.gpu_devices).map_err(|error| conflict(&format!("{error:#}")))?;
    if boot.dxg_proxy {
        crate::dxg::available().map_err(|error| conflict(&format!("{error:#}")))?;
    }
    if !boot.shared_folder.is_empty() {
        crate::virtiofs::available().map_err(|error| {
            conflict(&format!(
                "shared folder unavailable on this node: {error:#}"
            ))
        })?;
        if boot.shared_folder != "remu-share" {
            let export = boot.shared_folder.clone();
            tokio::task::spawn_blocking(move || crate::cephfs::CephFs::connect_share(&export))
                .await
                .map_err(internal)?
                .map_err(|error| conflict(&format!("shared folder unavailable: {error:#}")))?;
        }
    }
    for path in [
        &boot.kernel,
        &boot.initrd,
        &boot.cdrom,
        &boot.seed,
        &boot.bios,
    ] {
        if !path.is_empty() && !Path::new(path).is_file() {
            return Err(conflict("a boot file is unavailable on this node"));
        }
    }
    if boot.disk.is_empty() {
        return Ok(Json(DiskDemand::default()));
    }
    if crate::rbd::is_uri(&boot.disk) {
        let mut bytes = 0u64;
        for uri in std::iter::once(&boot.disk).chain(&boot.data_disks) {
            let size = crate::rbd::inspect(uri).map_err(|error| {
                conflict(&format!("RBD image unavailable on this node: {error:#}"))
            })?;
            if size > MAX_DISK {
                return Err(bad("RBD image exceeds maximum disk size"));
            }
            bytes = bytes
                .checked_add(size)
                .ok_or_else(|| bad("total disk size overflow"))?;
        }
        return Ok(Json(DiskDemand {
            bytes,
            reserve_bytes: 0,
        }));
    }
    let path = Path::new(&boot.disk);
    let volumes = app.0.store.root.join("volumes");
    if boot.architecture == crate::api::Architecture::Aarch64
        && crate::disk::overlay::is_overlay(&volumes, path)
    {
        return Err(conflict("ARM64 requires a plain RAW disk"));
    }
    if !boot.overlay_base.is_empty() || crate::disk::overlay::is_overlay(&volumes, path) {
        if boot.create_disk_gib != 0 {
            return Err(bad("overlays use the overlay size field"));
        }
        let (bytes, allocated) = crate::disk::overlay::inspect(
            &volumes,
            path,
            &boot.overlay_base,
            boot.overlay_size_bytes,
        )
        .map_err(|error| conflict(&format!("{error:#}")))?;
        return Ok(Json(DiskDemand {
            bytes,
            reserve_bytes: bytes.saturating_sub(allocated),
        }));
    }
    let disk = if boot.create_disk_gib == 0 {
        let metadata =
            fs::metadata(path).map_err(|_| conflict("disk is unavailable on this node"))?;
        let bytes = metadata.len();
        if !metadata.is_file() || !(512..=MAX_DISK).contains(&bytes) || bytes % 512 != 0 {
            return Err(bad("invalid RAW disk size"));
        }
        DiskDemand {
            bytes,
            reserve_bytes: bytes.saturating_sub(metadata.blocks().saturating_mul(512)),
        }
    } else {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        if !parent.is_dir() || path.exists() {
            return Err(conflict("new disk path is unavailable on this node"));
        }
        let bytes = u64::from(boot.create_disk_gib) << 30;
        DiskDemand {
            bytes,
            reserve_bytes: bytes,
        }
    };
    let directory = if boot.create_disk_gib == 0 {
        path
    } else {
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
    };
    if fs::metadata(directory).map_err(internal)?.dev()
        != fs::metadata(&app.0.store.root).map_err(internal)?.dev()
    {
        return Err(conflict(
            "cluster disks must use the node storage filesystem",
        ));
    }
    Ok(Json(disk))
}

fn disk_space(path: &Path) -> Result<(u64, u64)> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut stat = MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let stat = unsafe { stat.assume_init() };
    Ok((
        stat.f_blocks.saturating_mul(stat.f_frsize),
        stat.f_bavail.saturating_mul(stat.f_frsize),
    ))
}
