use super::{App, Http, bad, conflict, internal};
use crate::{
    api::Boot,
    boot,
    cluster::{DiskDemand, NodeSample, Resources},
    disk::MAX_DISK,
};
use anyhow::{Context, Result};
use axum::{Json, extract::State, http::HeaderMap};
use std::{
    ffi::CString,
    fs,
    mem::MaybeUninit,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
    thread,
};

pub(super) async fn resources(
    State(app): State<App>,
    headers: HeaderMap,
) -> Http<Json<NodeSample>> {
    app.auth(&headers)?;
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
    let guests = app
        .0
        .guests
        .lock()
        .unwrap()
        .values()
        .map(|entry| entry.state.lock().unwrap().guest())
        .collect();
    Ok(Json(NodeSample {
        instance: app.0.instance.clone(),
        total,
        memory_available_mib: memory_mib("MemAvailable:").map_err(internal)?,
        disk_free_bytes,
        guests,
    }))
}

pub(super) async fn inspect(
    State(app): State<App>,
    headers: HeaderMap,
    Json(boot): Json<Boot>,
) -> Http<Json<DiskDemand>> {
    app.auth(&headers)?;
    boot::validate(&boot).map_err(bad)?;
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
    let path = Path::new(&boot.disk);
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
