use super::*;
use crate::{api, rbd};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{io::Read, path::Path as FsPath, process::Command};

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Plan {
    pub id: String,
    pub vm: String,
    pub disks: Vec<String>,
    pub snapshots: Vec<String>,
    pub config: Value,
}

pub(super) async fn execute(
    State(app): State<App>,
    headers: HeaderMap,
    Path(operation): Path<String>,
    Json(plan): Json<Plan>,
) -> Http<Json<Value>> {
    app.auth(&headers)?;
    tokio::task::spawn_blocking(move || {
        run(&app, &operation, &plan)
            .map(Json)
            .map_err(|error| conflict(&format!("{error:#}")))
    })
    .await
    .map_err(internal)?
}

fn archive_root() -> Result<PathBuf> {
    let path = PathBuf::from(
        std::env::var("REMU_ARCHIVE_ROOT")
            .context("REMU_ARCHIVE_ROOT must point to a private CephFS mount")?,
    );
    ensure!(
        crate::server::iso::ceph_mounted(&path).context("archive storage unavailable")?,
        "archive storage must be a kernel CephFS mount"
    );
    ensure!(path.is_absolute() && path.is_dir(), "invalid archive root");
    Ok(path)
}

fn run(app: &App, operation: &str, plan: &Plan) -> Result<Value> {
    run_at(app, operation, plan, &archive_root()?)
}

fn run_at(app: &App, operation: &str, plan: &Plan, base: &FsPath) -> Result<Value> {
    ensure!(
        crate::cluster::valid_vm_id(&plan.vm) && crate::cluster::valid_name(&plan.id),
        "invalid archive ID"
    );
    ensure!(
        plan.snapshots.iter().all(|id| api::valid_snapshot_id(id)),
        "invalid snapshot ID"
    );
    let archive = base.join(&plan.id);
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(base.join(format!(".{}.lock", plan.id)))?;
    ensure!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
        "archive operation in progress"
    );
    let _management = app.0.store.management.lock().unwrap();
    let transfer = if let Some(entry) = app.0.guests.lock().unwrap().get(&plan.vm) {
        ensure!(
            entry.state.lock().unwrap().info.state.finished(),
            "VM is still active"
        );
        entry.transfer.clone()
    } else {
        None
    };
    let _transfer_guard = transfer.as_ref().map(|t| t.archive_lock()).transpose()?;
    let volumes = root(app).map_err(|e| anyhow::anyhow!("{}", e.1))?;
    for disk in &plan.disks {
        validate_disk(&volumes, disk)?;
    }
    let boot: api::Boot = serde_json::from_value(plan.config["vm"]["request"]["boot"].clone())?;
    ensure!(
        boot.disk.is_empty() || plan.disks.contains(&boot.disk),
        "archive root disk missing"
    );
    match operation {
        "backup" => {
            if !archive.exists() {
                for disk in &plan.disks {
                    if rbd::is_uri(disk) {
                        rbd::check_managed_removable(rbd::parse(disk)?.1)?;
                    } else {
                        vm_root_action(app, VmRoot { path: disk.into() }, false)
                            .map_err(|e| anyhow::anyhow!("{}", e.1))?;
                    }
                }
                let stage = tempfile::Builder::new()
                    .prefix(".archive-")
                    .tempdir_in(base)?;
                for (index, disk) in plan.disks.iter().enumerate() {
                    backup_disk(
                        &volumes,
                        disk,
                        &stage.path().join(format!("disk-{index}.qcow2")),
                    )?;
                }
                if boot.architecture == api::Architecture::X86_64 && !boot.disk.is_empty() {
                    let vars = crate::boot::read_vars(&boot)?;
                    fs::write(stage.path().join("uefi-vars.fd"), vars)?;
                }
                for id in &plan.snapshots {
                    let snapshot = app.0.store.saved(id)?;
                    ensure!(
                        snapshot.vm_id == plan.vm && snapshot.state == api::SnapshotState::Complete,
                        "snapshot is unavailable: {id}"
                    );
                    let source = app.0.store.root.join(id);
                    let dest = stage.path().join(id);
                    copy_tree(&source, &dest, true)?;
                }
                let transfer = app.0.store.root.join("file-transfers").join(&plan.vm);
                if transfer.exists() {
                    copy_tree(&transfer, &stage.path().join("transfer"), false)?;
                }
                fs::write(
                    stage.path().join("plan.json"),
                    serde_json::to_vec_pretty(plan)?,
                )?;
                let manifest = checksums(stage.path())?;
                fs::write(
                    stage.path().join("checksums.json"),
                    serde_json::to_vec_pretty(&manifest)?,
                )?;
                File::open(stage.path().join("checksums.json"))?.sync_all()?;
                File::open(stage.path())?.sync_all()?;
                verify(stage.path(), plan)?;
                fs::rename(stage.path(), &archive)?;
                File::open(base)?.sync_all()?;
            }
            verify(&archive, plan)
        }
        "verify" => verify(&archive, plan),
        "cleanup-vars" => {
            // An overlay's variable file was removed with its directory.
            if !boot.disk.is_empty() && !rbd::is_uri(&boot.disk) {
                let path = PathBuf::from(format!("{}.uefi-vars.fd", boot.disk));
                match fs::remove_file(path) {
                    Ok(()) => (),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e.into()),
                }
                File::open(&volumes)?.sync_all()?;
            }
            Ok(serde_json::json!({}))
        }
        "restore" => {
            let result = verify(&archive, plan)?;
            let receipt = base.join(format!(".{}.restored", plan.id));
            if !receipt.exists() {
                let journal = base.join(format!(".{}.restoring", plan.id));
                if journal.exists() {
                    // The journal is published only after all original target names
                    // were checked to be free. The controller reserves those names
                    // until the restore finishes, including across process restarts.
                    cleanup_partial_restore(app, &boot, plan)?;
                }
                restore_preflight(app, &boot, plan)?;
                if !journal.exists() {
                    File::create(&journal)?.sync_all()?;
                    File::open(base)?.sync_all()?;
                }
                restore(app, &volumes, &archive, plan)?;
                File::create(&receipt)?.sync_all()?;
                File::open(base)?.sync_all()?;
                fs::remove_file(journal)?;
                File::open(base)?.sync_all()?;
            }
            Ok(result)
        }
        _ => anyhow::bail!("invalid archive operation"),
    }
}

fn validate_disk(volumes: &FsPath, disk: &str) -> Result<()> {
    if rbd::is_uri(disk) {
        ensure!(
            rbd::parse(disk)?.0 == "remu-vm",
            "only managed RBD volumes are supported"
        );
    } else {
        let path = FsPath::new(disk);
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".raw"))
            .context("managed RAW volume required")?;
        ensure!(
            valid_name(name) && path == volumes.join(format!("{name}.raw")),
            "only managed RAW volumes are supported"
        );
    }
    Ok(())
}

fn convert(source: &FsPath, dest: &FsPath, compress: bool) -> Result<()> {
    let mut cmd = Command::new("qemu-img");
    cmd.args([
        "convert",
        "-f",
        if compress { "raw" } else { "qcow2" },
        "-O",
        if compress { "qcow2" } else { "raw" },
    ]);
    if compress {
        cmd.arg("-c");
    }
    let output = cmd.arg(source).arg(dest).output().context("run qemu-img")?;
    ensure!(
        output.status.success(),
        "qemu-img conversion failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    if compress {
        let output = Command::new("qemu-img")
            .args(["compare", "-f", "raw", "-F", "qcow2"])
            .arg(source)
            .arg(dest)
            .output()?;
        ensure!(output.status.success(), "QCOW2 verification failed");
    }
    File::open(dest)?.sync_all()?;
    Ok(())
}

fn backup_disk(volumes: &FsPath, disk: &str, dest: &FsPath) -> Result<()> {
    if rbd::is_uri(disk) {
        let image = rbd::Image::open(disk)?;
        let raw = tempfile::NamedTempFile::new_in(volumes)?;
        raw.as_file().set_len(image.len)?;
        let mut buf = vec![0; 1 << 20];
        for offset in (0..image.len).step_by(buf.len()) {
            let count = (image.len - offset).min(buf.len() as u64) as usize;
            image.read(offset, &mut buf[..count])?;
            disk::write_sparse(raw.as_file(), &buf[..count], offset)?;
        }
        convert(raw.path(), dest, true)
    } else {
        let path = FsPath::new(disk);
        if disk::overlay::is_overlay(volumes, path) {
            let overlay = disk::overlay::open(volumes, path, "", None, "")?;
            let raw = tempfile::NamedTempFile::new_in(volumes)?;
            overlay.full_image(raw.as_file())?;
            convert(raw.path(), dest, true)
        } else {
            let _lock = locked(path).map_err(|e| anyhow::anyhow!("{}", e.1))?;
            convert(path, dest, true)
        }
    }
}

fn copy_tree(source: &FsPath, dest: &FsPath, snapshot: bool) -> Result<()> {
    fs::create_dir(dest)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let name = entry.file_name();
        let target = dest.join(&name);
        if kind.is_dir() {
            copy_tree(&entry.path(), &target, false)?;
        } else if kind.is_file() {
            if snapshot && name == "disk.raw" {
                convert(&entry.path(), &dest.join("disk.qcow2"), true)?;
            } else {
                let output = File::create(&target)?;
                disk::sparse_copy(&File::open(entry.path())?, &output)?;
                output.sync_all()?;
                fs::set_permissions(&target, entry.metadata()?.permissions())?;
            }
        } else {
            anyhow::bail!(
                "unsupported special file in archive: {}",
                entry.path().display()
            );
        }
    }
    File::open(dest)?.sync_all()?;
    fs::set_permissions(dest, fs::metadata(source)?.permissions())?;
    Ok(())
}

fn checksums(root: &FsPath) -> Result<std::collections::BTreeMap<String, (u64, String)>> {
    fn visit(
        root: &FsPath,
        path: &FsPath,
        result: &mut std::collections::BTreeMap<String, (u64, String)>,
    ) -> Result<()> {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let path = entry.path();
            if path == root.join("checksums.json") {
                continue;
            }
            if entry.file_type()?.is_dir() {
                visit(root, &path, result)?;
                continue;
            }
            ensure!(entry.file_type()?.is_file(), "unexpected archive file");
            let mut file = File::open(&path)?;
            file.sync_all()?;
            let mut digest = Sha256::new();
            let mut buffer = vec![0; 1 << 20];
            loop {
                let n = file.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                digest.update(&buffer[..n]);
            }
            let hash = digest
                .finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            result.insert(
                path.strip_prefix(root)?
                    .to_str()
                    .context("invalid file name")?
                    .into(),
                (file.metadata()?.len(), hash),
            );
        }
        Ok(())
    }
    let mut entries = std::collections::BTreeMap::new();
    visit(root, root, &mut entries)?;
    Ok(entries)
}

fn verify(path: &FsPath, plan: &Plan) -> Result<Value> {
    let expected: std::collections::BTreeMap<String, (u64, String)> =
        serde_json::from_reader(File::open(path.join("checksums.json"))?)?;
    ensure!(checksums(path)? == expected, "archive checksum mismatch");
    let saved: Plan = serde_json::from_reader(File::open(path.join("plan.json"))?)?;
    ensure!(
        serde_json::to_value(saved)? == serde_json::to_value(plan)?,
        "archive plan mismatch"
    );
    Ok(serde_json::json!({"size_bytes": expected.values().map(|(size, _)| size).sum::<u64>()}))
}

fn ensure_absent(path: &FsPath) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(_) => anyhow::bail!("restore target already exists: {}", path.display()),
        Err(error) => Err(error.into()),
    }
}

fn restore_preflight(app: &App, boot: &api::Boot, plan: &Plan) -> Result<()> {
    for disk in &plan.disks {
        if rbd::is_uri(disk) {
            match rbd::inspect(disk) {
                Err(e)
                    if e.root_cause()
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
                {
                    ()
                }
                Ok(_) => anyhow::bail!("RBD volume already exists: {disk}"),
                Err(e) => return Err(e),
            }
        } else {
            ensure_absent(FsPath::new(disk))?;
        }
    }
    for id in &plan.snapshots {
        ensure_absent(&app.0.store.root.join(id))?;
    }
    ensure_absent(&app.0.store.root.join("file-transfers").join(&plan.vm))?;
    if let Some(path) = crate::boot::vars_path(boot) {
        ensure_absent(&path)?;
    }
    Ok(())
}

fn cleanup_partial_restore(app: &App, boot: &api::Boot, plan: &Plan) -> Result<()> {
    for disk in &plan.disks {
        if rbd::is_uri(disk) {
            match rbd::remove_managed(rbd::parse(disk)?.1) {
                Ok(()) => (),
                Err(error)
                    if error
                        .root_cause()
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
                {
                    ()
                }
                Err(error) => return Err(error),
            }
        } else {
            vm_root_action(app, VmRoot { path: disk.into() }, true)
                .map_err(|e| anyhow::anyhow!("{}", e.1))?;
        }
    }
    if let Some(path) = crate::boot::vars_path(boot) {
        match fs::remove_file(path) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
    }
    for id in &plan.snapshots {
        if app.0.store.root.join(id).exists() {
            ensure!(
                !app.0.store.image_in_use(id) && app.0.store.saved(id)?.vm_id == plan.vm,
                "restore snapshot target is in use"
            );
            app.0.store.delete_saved(id)?;
        }
    }
    crate::file_transfer::Transfer::remove_directory(&app.0.store.root, &plan.vm)?;
    Ok(())
}

fn restore(app: &App, volumes: &FsPath, archive: &FsPath, plan: &Plan) -> Result<()> {
    let stage = tempfile::tempdir_in(&app.0.store.root)?;
    let disk_stage = tempfile::tempdir_in(volumes)?;
    for (index, _disk) in plan.disks.iter().enumerate() {
        convert(
            &archive.join(format!("disk-{index}.qcow2")),
            &disk_stage.path().join(format!("disk-{index}.raw")),
            false,
        )?;
    }
    for id in &plan.snapshots {
        let target = stage.path().join(id);
        copy_tree(&archive.join(id), &target, false)?;
        if target.join("disk.qcow2").exists() {
            convert(&target.join("disk.qcow2"), &target.join("disk.raw"), false)?;
            fs::remove_file(target.join("disk.qcow2"))?;
        }
    }
    let transfer = app.0.store.root.join("file-transfers").join(&plan.vm);
    if archive.join("transfer").exists() {
        copy_tree(
            &archive.join("transfer"),
            &stage.path().join("transfer"),
            false,
        )?;
    }
    let mut created = Vec::new();
    let mut created_dirs = Vec::new();
    let boot: api::Boot = serde_json::from_value(plan.config["vm"]["request"]["boot"].clone())?;
    let mut vars_created = None;
    let result = (|| -> Result<()> {
        for (index, disk) in plan.disks.iter().enumerate() {
            let source = disk_stage.path().join(format!("disk-{index}.raw"));
            if rbd::is_uri(disk) {
                let mut raw = File::open(source)?;
                let size = raw.metadata()?.len();
                rbd::create(disk, size)?;
                created.push(disk.clone());
                let image = rbd::Image::open(disk)?;
                let mut buf = vec![0; 1 << 20];
                for offset in (0..size).step_by(buf.len()) {
                    let count = (size - offset).min(buf.len() as u64) as usize;
                    raw.read_exact(&mut buf[..count])?;
                    if buf[..count].iter().any(|b| *b != 0) {
                        image.write(offset, &buf[..count])?;
                    }
                }
                image.flush()?;
            } else {
                fs::hard_link(source, disk)?;
                created.push(disk.clone());
            }
        }
        if archive.join("uefi-vars.fd").exists() {
            let vars = fs::read(archive.join("uefi-vars.fd"))?;
            if rbd::is_uri(&boot.disk) {
                crate::boot::write_rbd_vars(&boot, &vars)?;
            } else if let Some(path) = crate::boot::vars_path(&boot) {
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&path)?;
                vars_created = Some(path);
                std::io::Write::write_all(&mut file, &vars)?;
                file.sync_all()?;
            }
        }
        for id in &plan.snapshots {
            let dest = app.0.store.root.join(id);
            fs::rename(stage.path().join(id), &dest)?;
            created_dirs.push(dest);
        }
        if stage.path().join("transfer").exists() {
            fs::create_dir_all(transfer.parent().unwrap())?;
            fs::rename(stage.path().join("transfer"), &transfer)?;
            created_dirs.push(transfer.clone());
        }
        File::open(volumes)?.sync_all()?;
        File::open(&app.0.store.root)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        if let Some(path) = vars_created {
            let _ = fs::remove_file(path);
        }
        for disk in created {
            if rbd::is_uri(&disk) {
                let _ = rbd::remove_managed(rbd::parse(&disk)?.1);
            } else {
                let _ = fs::remove_file(disk);
            }
        }
        for dir in created_dirs {
            let _ = fs::remove_dir_all(dir);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_checksums_detect_changed_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let plan = Plan {
            id: "archive-test".into(),
            vm: "vm-00000000000000000000000000000000".into(),
            disks: vec![],
            snapshots: vec![],
            config: serde_json::json!({}),
        };
        fs::write(dir.path().join("plan.json"), serde_json::to_vec(&plan)?)?;
        fs::write(dir.path().join("payload"), b"original")?;
        fs::write(
            dir.path().join("checksums.json"),
            serde_json::to_vec(&checksums(dir.path())?)?,
        )?;
        verify(dir.path(), &plan)?;
        fs::write(dir.path().join("payload"), b"modified")?;
        assert!(verify(dir.path(), &plan).is_err());
        Ok(())
    }

    #[test]
    fn vm_archive_round_trip_and_interrupted_restore() -> Result<()> {
        if Command::new("qemu-img").arg("--version").output().is_err() {
            return Ok(());
        }
        use crate::server::{Inner, snapshots::Store};
        use std::sync::{Arc, Mutex, atomic::AtomicBool};
        let state = tempfile::tempdir()?;
        let ceph = tempfile::tempdir()?;
        let app = App(Arc::new(Inner {
            instance: "test".into(),
            token: "test".into(),
            mode: crate::server::NodeMode::Hosting,
            raw_boot_targets: Default::default(),
            store: Store::new(state.path().to_owned()),
            iso_root: None,
            guests: Mutex::default(),
            lans: crate::net::Lans::default(),
            overlays: Mutex::default(),
            overlay_removals: Mutex::default(),
            forward_generations: Mutex::default(),
            shutdown: AtomicBool::new(false),
            #[cfg(target_arch = "x86_64")]
            boot_slots: Arc::new(tokio::sync::Semaphore::new(1)),
            #[cfg(target_arch = "x86_64")]
            boot_vcpu_limit: 1,
        }));
        let volumes = state.path().join("volumes");
        fs::create_dir(&volumes)?;
        let data = vec![0x44; 2 << 20];
        let root = volumes.join("vm-root.raw");
        let extra = volumes.join("vm-data.raw");
        fs::write(&root, &data)?;
        fs::write(&extra, vec![0x55; 2 << 20])?;
        let vm = format!("vm-{}", "a".repeat(32));
        let full = format!("snap-{}", "b".repeat(32));
        let delta = format!("snap-{}", "c".repeat(32));
        for (id, parent, kind) in [
            (&full, "", api::SnapshotKind::Full),
            (&delta, full.as_str(), api::SnapshotKind::Incremental),
        ] {
            let dir = state.path().join(id);
            fs::create_dir(&dir)?;
            let catalog = api::Snapshot {
                id: id.clone(),
                state: api::SnapshotState::Complete,
                kind,
                parent: parent.into(),
                pause_ms: 0,
                error: String::new(),
                delta: None,
                vm_id: vm.clone(),
                vm_name: "fixture".into(),
                node: String::new(),
                created_at_unix_ms: 0,
                stored_bytes: 0,
                cuda_memory_clone_available: false,
                system_managed: false,
            };
            fs::write(dir.join("catalog.json"), serde_json::to_vec(&catalog)?)?;
            if parent.is_empty() {
                fs::write(dir.join("disk.raw"), &data)?;
                fs::write(dir.join("ram.raw"), b"memory")?;
            } else {
                fs::write(dir.join("disk.delta"), b"delta")?;
                fs::write(dir.join("ram.delta"), b"memory delta")?;
            }
        }
        let transfer = state.path().join("file-transfers").join(&vm);
        fs::create_dir_all(transfer.join("files"))?;
        fs::write(transfer.join("files/note"), b"user file")?;
        let boot = api::Boot {
            disk: root.to_string_lossy().into_owned(),
            data_disks: vec![extra.to_string_lossy().into_owned()],
            ..Default::default()
        };
        let plan = Plan {
            id: "archive-roundtrip".into(),
            vm,
            disks: vec![boot.disk.clone(), boot.data_disks[0].clone()],
            snapshots: vec![delta.clone(), full.clone()],
            config: serde_json::json!({"vm":{"request":{"boot":boot}},"memo":"fixture"}),
        };
        run_at(&app, "backup", &plan, ceph.path())?;
        assert!(
            ceph.path()
                .join(&plan.id)
                .join(&full)
                .join("disk.qcow2")
                .is_file()
        );
        assert!(root.exists() && extra.exists());
        fs::remove_file(&root)?;
        fs::remove_file(&extra)?;
        for id in &plan.snapshots {
            app.0.store.delete_saved(id)?;
        }
        crate::file_transfer::Transfer::remove_directory(state.path(), &plan.vm)?;
        // Simulate a crash after preflight and publication of one partial disk.
        fs::write(ceph.path().join(format!(".{}.restoring", plan.id)), [])?;
        fs::write(&root, vec![0; 2 << 20])?;
        run_at(&app, "restore", &plan, ceph.path())?;
        assert_eq!(fs::read(&root)?, data);
        assert_eq!(fs::read(&extra)?, vec![0x55; 2 << 20]);
        assert_eq!(fs::read(state.path().join(&full).join("disk.raw"))?, data);
        assert_eq!(
            fs::read(state.path().join(&delta).join("disk.delta"))?,
            b"delta"
        );
        assert_eq!(fs::read(transfer.join("files/note"))?, b"user file");
        run_at(&app, "restore", &plan, ceph.path())?;
        Ok(())
    }

    #[test]
    fn compressed_disk_round_trip() -> Result<()> {
        if Command::new("qemu-img").arg("--version").output().is_err() {
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let raw = dir.path().join("source.raw");
        let qcow = dir.path().join("archive.qcow2");
        let restored = dir.path().join("restored.raw");
        let data = vec![0x5a; 2 << 20];
        fs::write(&raw, &data)?;
        convert(&raw, &qcow, true)?;
        assert!(fs::metadata(&qcow)?.len() < data.len() as u64);
        convert(&qcow, &restored, false)?;
        assert_eq!(fs::read(restored)?, data);
        Ok(())
    }
}
