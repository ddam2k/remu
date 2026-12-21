#[cfg(target_arch = "x86_64")]
use crate::{
    api::Delta,
    kvm::{Saved, Vm},
    memory::PAGE,
};
use crate::{
    api::{Boot, LanLease, Snapshot, SnapshotKind, SnapshotState, valid_snapshot_id},
    disk,
    machine::{Channel, Devices},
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
#[cfg(target_arch = "x86_64")]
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
    pub kvm: Saved,
    pub devices: Devices,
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
            }
        };
        ensure!(snapshot.id == id, "snapshot catalog ID mismatch");
        ensure!(
            snapshot.parent.is_empty() || valid_snapshot_id(&snapshot.parent),
            "invalid snapshot parent"
        );
        snapshot.stored_bytes = allocated_bytes(&dir)?;
        Ok(snapshot)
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
        manifest.devices.validate()?;
        let leases = manifest.lan_leases();
        let first_lan_nic = usize::from(manifest.network != "lan" && !manifest.boot.no_network);
        // The saved device state keeps a primary MAC slot even without a NIC.
        let nic_count = if manifest.boot.no_network {
            0
        } else {
            manifest.devices.network_macs().count()
        };
        let lan_enabled = !manifest.boot.no_network && manifest.network == "lan";
        ensure!(
            (lan_enabled || leases.is_empty())
                && !(manifest.lan.is_some() && !manifest.lans.is_empty())
                && nic_count == leases.len() + first_lan_nic
                && manifest
                    .devices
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
        ensure!(
            saved.vm_id == vm && saved.state == SnapshotState::Complete,
            "only a completed snapshot of the same VM can be restored"
        );
        let manifest = self.manifest(id)?;
        let current = request.boot.as_ref().context("missing VM boot settings")?;
        let boot = &manifest.boot;
        ensure!(
            crate::boot::can_snapshot(boot)
                && !request.template_disk
                && boot.disk == current.disk
                && boot.cpus == current.cpus
                && boot.memory_mib == current.memory_mib
                && boot.disk_controller == current.disk_controller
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

    #[cfg(target_arch = "x86_64")]
    pub fn save(
        &self,
        job: &Snapshot,
        config: &Boot,
        network: &str,
        vm: &mut Vm,
    ) -> Result<(Option<Delta>, u64)> {
        vm.prepare_snapshot(job.kind == SnapshotKind::Incremental)?;
        let saved = vm.capture()?;
        let machine = vm.board.get_mut().unwrap();
        let leases: Vec<_> = machine.lan_leases().cloned().collect();
        machine
            .disk
            .as_ref()
            .context("snapshot requires a disk")?
            .flush()?;
        let temp = tempfile::Builder::new()
            .prefix(".saving-")
            .tempdir_in(&self.root)?;
        let path = temp.path();
        machine.save_video(&path.join("video.raw"))?;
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

#[cfg(target_arch = "x86_64")]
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
