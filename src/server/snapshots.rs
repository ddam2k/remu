#[cfg(target_arch = "x86_64")]
use crate::{
    kvm::{Saved, Vm},
};
use crate::{
    api::{Boot, Delta, LanLease, Snapshot, SnapshotKind, SnapshotState, valid_snapshot_id},
    disk,
    machine::{Channel, Devices},
    memory::PAGE,
};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
#[cfg(target_arch = "x86_64")]
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{BufReader, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::UNIX_EPOCH,
};
use std::{io::BufWriter, os::unix::fs::FileExt};

#[derive(Deserialize)]
pub struct Manifest {
    version: u32,
    pub boot: Boot,
    pub network: String,
    #[serde(default)]
    pub lan: Option<LanLease>,
    #[serde(default)]
    lans: Vec<LanLease>,
    pub parent: String,
    #[cfg(target_arch = "x86_64")]
    pub kvm: Option<Saved>,
    pub devices: Option<Devices>,
    #[serde(default)]
    pub arm64: Option<serde_json::Value>,
    #[serde(default)]
    pub seed: Option<SavedSeed>,
}

#[derive(Deserialize)]
pub struct SavedSeed {
    pub image: Vec<u8>,
    pub optical: Channel,
}

#[cfg(target_arch = "x86_64")]
#[derive(Serialize)]
struct SavedSeedRef<'a> {
    image: &'a [u8],
    optical: &'a Channel,
}

impl Manifest {
    pub fn lan_leases(&self) -> &[LanLease] {
        if self.lans.is_empty() {
            self.lan.as_slice()
        } else {
            &self.lans
        }
    }
}
#[cfg(target_arch = "x86_64")]
#[derive(Serialize)]
struct ManifestRef<'a> {
    version: u32,
    boot: &'a Boot,
    network: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    lan: Option<&'a LanLease>,
    #[serde(skip_serializing_if = "<[LanLease]>::is_empty")]
    lans: &'a [LanLease],
    parent: &'a str,
    kvm: &'a Saved,
    devices: &'a Devices,
    #[serde(skip_serializing_if = "Option::is_none")]
    seed: Option<SavedSeedRef<'a>>,
}

pub struct Images {
    pub ram: File,
    pub disk: File,
    pub video: Option<File>,
}

pub struct Store {
    pub root: PathBuf,
    cache: Mutex<HashMap<String, Weak<Images>>>,
    pub management: Mutex<()>,
}
impl Store {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            cache: Mutex::new(HashMap::new()),
            management: Mutex::new(()),
        }
    }

    pub fn list_saved(&self) -> Result<Vec<Snapshot>> {
        let mut snapshots = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !valid_snapshot_id(&name) || !entry.file_type()?.is_dir() {
                continue;
            }
            snapshots.push(self.saved(&name)?);
        }
        snapshots.sort_by(|a, b| {
            b.created_at_unix_ms
                .cmp(&a.created_at_unix_ms)
                .then_with(|| b.id.cmp(&a.id))
        });
        Ok(snapshots)
    }

    pub fn saved(&self, id: &str) -> Result<Snapshot> {
        ensure!(valid_snapshot_id(id), "invalid snapshot ID");
        let dir = self.root.join(id);
        let catalog = dir.join("catalog.json");
        let mut snapshot = if catalog.exists() {
            let file = File::open(&catalog)?;
            ensure!(
                file.metadata()?.len() <= 64 << 10,
                "snapshot catalog too large"
            );
            serde_json::from_reader::<_, Snapshot>(BufReader::new(file))?
        } else {
            #[derive(Deserialize)]
            struct Legacy {
                parent: String,
            }
            let file = File::open(dir.join("manifest.json"))?;
            ensure!(
                file.metadata()?.len() <= 32 << 20,
                "snapshot manifest too large"
            );
            let manifest: Legacy = serde_json::from_reader(BufReader::new(file))?;
            Snapshot {
                id: id.into(),
                state: SnapshotState::Complete,
                kind: if dir.join("disk.delta").is_file() {
                    SnapshotKind::Incremental
                } else {
                    SnapshotKind::Full
                },
                parent: manifest.parent,
                pause_ms: 0,
                error: String::new(),
                delta: None,
                vm_id: String::new(),
                vm_name: String::new(),
                node: String::new(),
                created_at_unix_ms: fs::metadata(&dir)?
                    .modified()?
                    .duration_since(UNIX_EPOCH)?
                    .as_millis() as u64,
                stored_bytes: 0,
                cuda_memory_clone_available: false,
                system_managed: false,
            }
        };
        ensure!(snapshot.id == id, "snapshot catalog ID mismatch");
        ensure!(
            snapshot.parent.is_empty() || valid_snapshot_id(&snapshot.parent),
            "invalid snapshot parent"
        );
        snapshot.stored_bytes = allocated_bytes(&dir)?;
        snapshot.cuda_memory_clone_available = self.cuda_memory_clone_available(id, &snapshot).unwrap_or(false);
        Ok(snapshot)
    }

    fn cuda_memory_clone_available(&self, id: &str, snapshot: &Snapshot) -> Result<bool> {
        if snapshot.state != SnapshotState::Complete
            || snapshot.vm_id.is_empty()
            || snapshot.kind != SnapshotKind::Full
            || !snapshot.parent.is_empty()
            || !crate::dxg::snapshot_available()
            || !self.root.join(id).join("cuda.raw").is_file()
        {
            return Ok(false);
        }
        let manifest = self.manifest(id)?;
        Ok(manifest.boot.dxg_proxy && manifest.boot.no_network && manifest.lan_leases().is_empty()
            && crate::boot::can_snapshot(&manifest.boot))
    }

    pub fn delete_saved(&self, id: &str) -> Result<()> {
        ensure!(valid_snapshot_id(id), "invalid snapshot ID");
        let dir = self.root.join(id);
        ensure!(
            fs::symlink_metadata(&dir)?.file_type().is_dir(),
            "invalid snapshot directory"
        );
        fs::remove_dir_all(dir)?;
        File::open(&self.root)?.sync_all()?;
        self.cache.lock().unwrap().remove(id);
        Ok(())
    }

    /// A process interruption can leave the unpublished directory behind.
    /// Associate it with its reserved snapshot ID so retries/deletion reclaim it.
    pub fn delete_staged(&self, id: &str) -> Result<bool> {
        ensure!(valid_snapshot_id(id), "invalid snapshot ID");
        let prefix = format!(".saving-{id}-");
        let mut removed = false;
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() && entry.file_name().to_str().is_some_and(|name|name.starts_with(&prefix)) {
                fs::remove_dir_all(entry.path())?;
                removed = true;
            }
        }
        if removed { File::open(&self.root)?.sync_all()?; }
        Ok(removed)
    }

    pub fn image_in_use(&self, id: &str) -> bool {
        self.cache
            .lock()
            .unwrap()
            .get(id)
            .is_some_and(|image| image.strong_count() != 0)
    }

    pub fn update_catalog(&self, snapshot: &Snapshot) -> Result<()> {
        let dir = self.root.join(&snapshot.id);
        let mut temp = tempfile::NamedTempFile::new_in(&dir)?;
        serde_json::to_writer(&mut temp, snapshot)?;
        temp.flush()?;
        temp.as_file().sync_all()?;
        temp.persist(dir.join("catalog.json"))?;
        File::open(dir)?.sync_all()?;
        Ok(())
    }
    pub fn manifest(&self, id: &str) -> Result<Manifest> {
        ensure!(valid_snapshot_id(id), "invalid snapshot ID");
        let file = File::open(self.root.join(id).join("manifest.json"))
            .with_context(|| format!("open snapshot {id}"))?;
        ensure!(
            file.metadata()?.len() <= 32 << 20,
            "snapshot manifest is too large"
        );
        let mut value: serde_json::Value = serde_json::from_reader(BufReader::new(file))?;
        if let Some(boot) = value.get_mut("boot").and_then(|boot| boot.as_object_mut()) {
            // Old snapshots could use 1920x1200. Keep their original display limit.
            if !boot.contains_key("max_width") && !boot.contains_key("max_height") {
                boot.insert("max_height".into(), 1200.into());
            }
        }
        let manifest: Manifest = serde_json::from_value(value)?;
        if manifest.version == 3 {
            ensure!(manifest.boot.architecture == crate::api::Architecture::Aarch64
                && manifest.arm64.is_some() && manifest.devices.is_none()
                && manifest.seed.is_none() && manifest.network == "lan"
                && (!manifest.boot.no_network || manifest.lan_leases().is_empty()),
                "invalid ARM64 snapshot manifest");
            let nics = manifest.arm64.as_ref().unwrap().get("nics").and_then(serde_json::Value::as_array);
            let leases = manifest.lan_leases();
            ensure!(nics.map_or(0, Vec::len) == leases.len() && nics.into_iter().flatten().zip(leases).all(|(nic, lease)| {
                nic.get("mac").and_then(|mac| serde_json::from_value::<[u8;6]>(mac.clone()).ok()) == Some(crate::net::lan_mac(lease.address))
            }), "invalid ARM64 snapshot LAN state");
            return Ok(manifest);
        }
        match (manifest.version, &manifest.seed) {
            (1, None) => {}
            (2, Some(seed)) => {
                ensure!(
                    manifest.boot.cloud_init.is_none()
                        && manifest.boot.seed.is_empty()
                        && manifest.boot.cdrom.is_empty()
                        && (2048..=crate::boot::cloud_init::MAX_SEED_IMAGE)
                            .contains(&seed.image.len())
                        && seed.image.len() % 2048 == 0,
                    "invalid snapshot cloud-init seed"
                );
                seed.optical.validate_optical()?;
            }
            _ => anyhow::bail!("unsupported remu snapshot format"),
        }
        ensure!(manifest.boot.architecture == crate::api::Architecture::X86_64 && manifest.arm64.is_none(), "invalid x86 snapshot architecture");
        let devices = manifest.devices.as_ref().context("missing snapshot device state")?;
        devices.validate()?;
        let leases = manifest.lan_leases();
        let first_lan_nic = usize::from(manifest.network != "lan" && !manifest.boot.no_network);
        // The saved device state keeps a primary MAC slot even without a NIC.
        let nic_count = if manifest.boot.no_network {
            0
        } else {
            devices.network_macs().count()
        };
        let lan_enabled = !manifest.boot.no_network && manifest.network == "lan";
        ensure!(
            (lan_enabled || leases.is_empty())
                && !(manifest.lan.is_some() && !manifest.lans.is_empty())
                && nic_count == leases.len() + first_lan_nic
                && devices
                    .network_macs()
                    .skip(first_lan_nic)
                    .zip(leases)
                    .all(|(mac, lease)| mac == crate::net::lan_mac(lease.address)),
            "invalid snapshot LAN metadata"
        );
        Ok(manifest)
    }
    pub(super) fn restore_manifest(
        &self,
        id: &str,
        vm: &str,
        request: &crate::api::Request,
    ) -> Result<Manifest> {
        let saved = self.saved(id)?;
        let clone_memory = request.snapshot_memory_clone;
        let service_clone = request.service_snapshot_clone;
        ensure!(
            (if service_clone { !clone_memory && saved.kind == SnapshotKind::Full && saved.parent.is_empty() } else if clone_memory { saved.vm_id != vm && saved.cuda_memory_clone_available } else { saved.vm_id == vm })
                && saved.state == SnapshotState::Complete,
            "only a completed snapshot of the same VM can be restored"
        );
        let mut manifest = self.manifest(id)?;
        let current = request.boot.as_ref().context("missing VM boot settings")?;
        let boot = &manifest.boot;
        if service_clone {
            ensure!(request.template_disk && !boot.dxg_proxy && !current.dxg_proxy
                && !boot.no_network && !current.no_network && manifest.lan_leases().len() == 1
                && boot.gpu_devices.is_empty() && current.gpu_devices.is_empty(),
                "service snapshots require a single VirtIO LAN and no GPU devices");
        }
        if clone_memory {
            let disk = Path::new(&current.disk);
            let name = disk.file_name().and_then(|name| name.to_str()).unwrap_or_default();
            let raw_name = name.strip_suffix(".raw").unwrap_or_default();
            let managed = raw_name == vm || raw_name.strip_prefix(vm).and_then(|v| v.strip_prefix('-'))
                .is_some_and(|suffix| suffix.len() == 12 && suffix.bytes().all(|b| b.is_ascii_hexdigit()));
            ensure!(managed && disk.parent() == Some(self.root.join("volumes").as_path())
                && current.disk != boot.disk && current.no_network && current.dxg_proxy,
                "CUDA memory clone requires an independent managed root volume and a network-disabled snapshot");
        }
        ensure!(
            crate::boot::can_snapshot(boot)
                && boot.architecture == current.architecture
                && (service_clone || !request.template_disk)
                && (service_clone || clone_memory || boot.disk == current.disk)
                && boot.cpus == current.cpus
                && boot.memory_mib == current.memory_mib
                && boot.disk_controller == current.disk_controller
                && boot.dxg_proxy == current.dxg_proxy
                && boot.no_network == current.no_network
                && boot.nic == current.nic
                && boot.graphics == current.graphics
                && (!boot.graphics
                    || (boot.vram_mib == current.vram_mib
                        && boot.max_width == current.max_width
                        && boot.max_height == current.max_height))
                && boot.serial_log == current.serial_log
                && boot.cdrom == current.cdrom
                && current.data_disks.is_empty()
                && current.shared_folder.is_empty()
                && !current.file_transfer,
            "VM disk, CPU, memory or device settings differ from the snapshot"
        );
        ensure!(
            manifest.network == crate::net::mode(request),
            "VM network differs from snapshot"
        );
        let requested = if current.no_network {
            Vec::new()
        } else {
            crate::net::lan_requests(request)?
        };
        ensure!(
            requested.len() == manifest.lan_leases().len()
                && requested
                    .iter()
                    .zip(manifest.lan_leases())
                    .all(|(entry, lease)| entry.name == lease.name
                        && (entry.cidr.is_empty() || entry.cidr == lease.cidr)),
            "VM LAN attachments differ from snapshot"
        );
        if clone_memory || service_clone {
            // The source execution state is immutable. The clone owns its own
            // root disk and uses the boot artifacts prepared by the controller.
            manifest.boot.disk = current.disk.clone();
            manifest.boot.kernel = current.kernel.clone();
            manifest.boot.initrd = current.initrd.clone();
            manifest.boot.seed = current.seed.clone();
            manifest.boot.overlay_base.clear();
            manifest.boot.overlay_size_bytes = None;
            manifest.boot.create_disk_gib = 0;
        }
        Ok(manifest)
    }

    pub fn images(&self, id: &str, last: &Manifest) -> Result<Arc<Images>> {
        let mut cache = self.cache.lock().unwrap();
        cache.retain(|_, image| image.strong_count() != 0);
        if let Some(image) = cache.get(id).and_then(Weak::upgrade) {
            return Ok(image);
        }
        let mut parents = Vec::new();
        let mut visited = HashSet::new();
        let mut current = id.to_owned();
        let mut parent = last.parent.clone();
        while !parent.is_empty() {
            ensure!(
                visited.insert(current.clone()) && parents.len() < 1024,
                "invalid snapshot chain"
            );
            parents.push(current);
            let next = self.manifest(&parent)?;
            current = parent;
            parent = next.parent;
        }
        let base = self.root.join(current);
        let base_ram = File::open(base.join("ram.raw"))?;
        let base_disk = File::open(base.join("disk.raw"))?;
        let video = last
            .boot
            .graphics
            .then(|| File::open(self.root.join(id).join("video.raw")))
            .transpose()?;
        let image = if parents.is_empty() {
            Images {
                ram: base_ram,
                disk: base_disk,
                video,
            }
        } else {
            let ram = tempfile::tempfile_in(&self.root)?;
            let disk = tempfile::tempfile_in(&self.root)?;
            disk::sparse_copy(&base_ram, &ram)?;
            disk::sparse_copy(&base_disk, &disk)?;
            for delta in parents.iter().rev() {
                let path = self.root.join(delta);
                disk::apply_delta(File::open(path.join("ram.delta"))?, &ram)?;
                disk::apply_delta(File::open(path.join("disk.delta"))?, &disk)?;
            }
            Images { ram, disk, video }
        };
        let image = Arc::new(image);
        cache.insert(id.to_owned(), Arc::downgrade(&image));
        Ok(image)
    }

    pub fn template_disk_size(&self, id: &str, last: &Manifest) -> Result<u64> {
        let mut current = id.to_owned();
        let mut parent = last.parent.clone();
        let mut visited = HashSet::new();
        while !parent.is_empty() {
            ensure!(
                visited.insert(current) && visited.len() < 1024,
                "invalid snapshot chain"
            );
            current = parent;
            parent = self.manifest(&current)?.parent;
        }
        Ok(fs::metadata(self.root.join(current).join("disk.raw"))?.len())
    }

    #[cfg(target_arch = "aarch64")]
    pub(super) fn save_arm64(
        &self, job: &Snapshot, boot: &Boot, ram: &crate::memory::Memory,
        disk: &disk::Disk, cpu_and_devices: &serde_json::Value, leases: &[LanLease],
        paused: std::time::Instant,
    ) -> Result<Snapshot> {
        let temp = tempfile::Builder::new().prefix(&format!(".saving-{}-", job.id)).tempdir_in(&self.root)?;
        let path = temp.path();
        disk.flush()?;
        let delta = match job.kind {
            SnapshotKind::Full => { full_ram(path, ram)?; disk.full_image(&File::create(path.join("disk.raw"))?)?; None }
            SnapshotKind::Incremental => {
                ensure!(!job.parent.is_empty(), "incremental snapshot requires a parent");
                let memory_bytes = disk::write_delta(File::create(path.join("ram.delta"))?, ram.len as u64, &ram.dirty,
                    |offset, page| { ram.read_at(offset as usize, page); Ok(()) })?;
                let disk_bytes = disk.delta(File::create(path.join("disk.delta"))?)?;
                Some(Delta { memory_bytes, disk_bytes })
            }
        };
        let manifest = serde_json::json!({"version":3,"boot":boot,"network":"lan","parent":job.parent,"lans":leases,"arm64":cpu_and_devices});
        let mut out = BufWriter::new(File::create(path.join("manifest.json"))?);
        serde_json::to_writer(&mut out, &manifest)?;
        out.flush()?;
        out.get_ref().sync_all()?;
        let mut completed = job.clone();
        completed.state = SnapshotState::Complete;
        completed.delta = delta;
        completed.stored_bytes = allocated_bytes(path)?;
        completed.pause_ms = paused.elapsed().as_millis() as u64;
        let mut catalog = BufWriter::new(File::create(path.join("catalog.json"))?);
        serde_json::to_writer(&mut catalog, &completed)?;
        catalog.flush()?;
        catalog.get_ref().sync_all()?;
        File::open(path)?.sync_all()?;
        fs::rename(path, self.root.join(&job.id))?;
        File::open(&self.root)?.sync_all()?;
        Ok(completed)
    }

    #[cfg(target_arch = "x86_64")]
    pub fn save(
        &self,
        job: &Snapshot,
        config: &Boot,
        network: &str,
        vm: &mut Vm,
    ) -> Result<(Option<Delta>, u64)> {
        ensure!(!config.dxg_proxy || job.kind == SnapshotKind::Full, "CUDA requires a full VM snapshot");
        vm.prepare_snapshot(job.kind == SnapshotKind::Incremental)?;
        let saved = vm.capture()?;
        let machine = vm.board.get_mut().unwrap();
        let leases: Vec<_> = machine.lan_leases().cloned().collect();
        machine
            .disk
            .as_ref()
            .context("snapshot requires a disk")?
            .flush()?;
        let prefix = format!(".saving-{}-", job.id);
        let temp = tempfile::Builder::new()
            .prefix(&prefix)
            .tempdir_in(&self.root)?;
        let path = temp.path();
        machine.save_video(&path.join("video.raw"))?;
        machine.save_cuda(&path.join("cuda.raw"))?;
        let disk = machine.disk.as_mut().unwrap();
        let delta = match job.kind {
            SnapshotKind::Full => {
                full_ram(path, &machine.memory)?;
                disk.full_image(&File::create(path.join("disk.raw"))?)?;
                None
            }
            SnapshotKind::Incremental => {
                ensure!(
                    !job.parent.is_empty(),
                    "incremental snapshot requires a parent"
                );
                let len = machine.memory.len as u64;
                let memory_bytes = disk::write_delta(
                    File::create(path.join("ram.delta"))?,
                    len,
                    &machine.memory.dirty,
                    |offset, page| {
                        machine.memory.read_at(offset as usize, page);
                        Ok(())
                    },
                )?;
                let disk_bytes = disk.delta(File::create(path.join("disk.delta"))?)?;
                Some(Delta {
                    memory_bytes,
                    disk_bytes,
                })
            }
        };
        let (lan, lans) = match (network, leases.as_slice()) {
            ("lan", [lease]) => (Some(lease), &[][..]),
            (_, leases) => (None, leases),
        };
        let seed = machine
            .snapshot_seed()
            .map(|(image, optical)| SavedSeedRef { image, optical });
        let mut boot = config.clone();
        if seed.is_some() {
            // Preserve the medium and its instance ID for resumes. A cold
            // template uses the boot config without the original provisioning.
            boot.cloud_init = None;
        }
        let manifest = ManifestRef {
            version: if seed.is_some() { 2 } else { 1 },
            boot: &boot,
            network,
            lan,
            lans,
            parent: &job.parent,
            kvm: &saved,
            devices: &machine.devices,
            seed,
        };
        let mut out = BufWriter::new(File::create(path.join("manifest.json"))?);
        serde_json::to_writer(&mut out, &manifest)?;
        out.flush()?;
        out.get_ref().sync_all()?;
        let stored_bytes = allocated_bytes(path)?;
        let mut completed = job.clone();
        completed.state = SnapshotState::Complete;
        completed.delta = delta.clone();
        completed.stored_bytes = stored_bytes;
        completed.cuda_memory_clone_available = config.dxg_proxy && config.no_network
            && job.kind == SnapshotKind::Full && path.join("cuda.raw").is_file();
        let mut catalog = BufWriter::new(File::create(path.join("catalog.json"))?);
        serde_json::to_writer(&mut catalog, &completed)?;
        catalog.flush()?;
        catalog.get_ref().sync_all()?;
        File::open(path)?.sync_all()?;
        fs::rename(path, self.root.join(&job.id))?;
        File::open(&self.root)?.sync_all()?;
        machine.memory.dirty.clear();
        machine.disk.as_mut().unwrap().dirty.clear();
        Ok((delta, stored_bytes))
    }
}

fn allocated_bytes(dir: &Path) -> Result<u64> {
    use std::os::unix::fs::MetadataExt;
    let mut total = 0u64;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let metadata = entry.metadata()?;
        if metadata.is_file() {
            total = total.saturating_add(metadata.blocks().saturating_mul(512));
        }
    }
    Ok(total)
}

fn full_ram(path: &Path, memory: &crate::memory::Memory) -> Result<()> {
    let file = File::create(path.join("ram.raw"))?;
    file.set_len(memory.len as u64)?;
    let mut data = vec![0; 2 << 20];
    for offset in (0..memory.len).step_by(data.len()) {
        let len = data.len().min(memory.len - offset);
        let data = &mut data[..len];
        memory.read_at(offset, data);
        let mut start = None;
        for (index, page) in data.as_chunks::<PAGE>().0.iter().enumerate() {
            let nonempty = page.iter().any(|byte| *byte != 0);
            if nonempty {
                start.get_or_insert(index);
            } else if let Some(first) = start.take() {
                file.write_all_at(
                    &data[first * PAGE..index * PAGE],
                    (offset + first * PAGE) as u64,
                )?;
            }
        }
        if let Some(first) = start {
            file.write_all_at(&data[first * PAGE..], (offset + first * PAGE) as u64)?;
        }
    }
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod catalog_tests {
    use super::*;

    fn id(suffix: char) -> String {
        format!("snap-{}", suffix.to_string().repeat(32))
    }

    #[test]
    fn abandoned_capture_cleanup_is_limited_to_its_reserved_id() -> Result<()> {
        let root = tempfile::tempdir()?;
        let wanted = id('a');
        let other = id('b');
        let staged = root.path().join(format!(".saving-{wanted}-stage"));
        let unrelated = root.path().join(format!(".saving-{other}-stage"));
        fs::create_dir(&staged)?;
        fs::create_dir(&unrelated)?;
        fs::create_dir(root.path().join(&wanted))?;
        let store = Store::new(root.path().to_path_buf());
        assert!(store.delete_staged(&wanted)?);
        assert!(!staged.exists());
        assert!(unrelated.exists());
        assert!(root.path().join(&wanted).exists());
        assert!(!store.delete_staged(&wanted)?);
        Ok(())
    }

    #[test]
    fn persisted_and_legacy_snapshots_can_be_listed_after_restart() {
        let root = tempfile::tempdir().unwrap();
        let current = id('a');
        let legacy = id('b');
        for id in [&current, &legacy] {
            fs::create_dir(root.path().join(id)).unwrap();
            fs::write(root.path().join(id).join("disk.raw"), [0u8; 4096]).unwrap();
        }
        let snapshot = Snapshot {
            id: current.clone(),
            state: SnapshotState::Complete,
            kind: SnapshotKind::Full,
            parent: String::new(),
            pause_ms: 12,
            error: String::new(),
            delta: None,
            vm_id: format!("vm-{}", "c".repeat(32)),
            vm_name: "test-vm".into(),
            node: String::new(),
            created_at_unix_ms: 1234,
            stored_bytes: 0,
            cuda_memory_clone_available: false,
            system_managed: false,
        };
        fs::write(
            root.path().join(&current).join("catalog.json"),
            serde_json::to_vec(&snapshot).unwrap(),
        )
        .unwrap();
        fs::write(
            root.path().join(&legacy).join("manifest.json"),
            format!(r#"{{"parent":"{current}"}}"#),
        )
        .unwrap();
        fs::write(root.path().join(&legacy).join("disk.delta"), [0u8; 512]).unwrap();
        let store = Store::new(root.path().into());
        let listed = store.list_saved().unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(store.saved(&current).unwrap().vm_name, "test-vm");
        assert!(store.saved(&current).unwrap().stored_bytes > 0);
        let old = store.saved(&legacy).unwrap();
        assert_eq!(old.parent, current);
        assert_eq!(old.kind, SnapshotKind::Incremental);
        assert!(old.vm_id.is_empty());
        store.delete_saved(&legacy).unwrap();
        assert_eq!(store.list_saved().unwrap().len(), 1);
    }
}
