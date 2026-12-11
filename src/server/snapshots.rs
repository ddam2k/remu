use crate::{
    api::{Boot, Delta, LanLease, Snapshot, SnapshotKind, valid_snapshot_id},
    disk::{self, Disk},
    kvm::{Saved, Vm},
    machine::Devices,
    memory::PAGE,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{BufReader, BufWriter, Write},
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
};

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
    pub kvm: Saved,
    pub devices: Devices,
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
}

pub struct Images {
    pub ram: File,
    pub disk: File,
}

pub struct Store {
    pub root: PathBuf,
    cache: Mutex<HashMap<String, Weak<Images>>>,
}
impl Store {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            cache: Mutex::new(HashMap::new()),
        }
    }
    pub fn manifest(&self, id: &str) -> Result<Manifest> {
        ensure!(valid_snapshot_id(id), "invalid snapshot ID");
        let file = File::open(self.root.join(id).join("manifest.json"))
            .with_context(|| format!("open snapshot {id}"))?;
        ensure!(
            file.metadata()?.len() <= 32 << 20,
            "snapshot manifest is too large"
        );
        let manifest: Manifest = serde_json::from_reader(BufReader::new(file))?;
        ensure!(manifest.version == 1, "unsupported remu snapshot format");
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
        let image = if parents.is_empty() {
            Images {
                ram: base_ram,
                disk: base_disk,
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
            Images { ram, disk }
        };
        let image = Arc::new(image);
        cache.insert(id.to_owned(), Arc::downgrade(&image));
        Ok(image)
    }

    pub fn save(
        &self,
        job: &Snapshot,
        config: &Boot,
        network: &str,
        vm: &mut Vm,
    ) -> Result<Option<Delta>> {
        vm.prepare_snapshot(job.kind == SnapshotKind::Incremental)?;
        let saved = vm.capture()?;
        let machine = vm.board.get_mut().unwrap();
        let leases: Vec<_> = machine.lan_leases().cloned().collect();
        let disk = machine.disk.as_mut().context("snapshot requires a disk")?;
        disk.flush()?;
        let temp = tempfile::Builder::new()
            .prefix(".saving-")
            .tempdir_in(&self.root)?;
        let path = temp.path();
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
        let manifest = ManifestRef {
            version: 1,
            boot: config,
            network,
            lan,
            lans,
            parent: &job.parent,
            kvm: &saved,
            devices: &machine.devices,
        };
        let mut out = BufWriter::new(File::create(path.join("manifest.json"))?);
        serde_json::to_writer(&mut out, &manifest)?;
        out.flush()?;
        out.get_ref().sync_all()?;
        File::open(path)?.sync_all()?;
        fs::rename(path, self.root.join(&job.id))?;
        File::open(&self.root)?.sync_all()?;
        machine.memory.dirty.clear();
        disk.dirty.clear();
        Ok(delta)
    }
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

pub fn restored_disk(images: &Images) -> Result<Disk> {
    Disk::private(images.disk.try_clone()?)
}
