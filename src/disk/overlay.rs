use super::{BLOCK, Disk, MAX_DISK};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::{self, File, Metadata, OpenOptions},
    io,
    os::{
        fd::AsRawFd,
        unix::fs::{FileExt, MetadataExt, OpenOptionsExt},
    },
    path::Path,
    sync::Mutex,
};

const BASE: &str = "base.raw";
const DATA: &str = "delta.raw";
const MAP: &str = "allocation";
const MANIFEST: &str = "overlay.json";
const PARENT_DELTA: &str = "parent.delta";
const MAX_LAYERS: usize = 16;

fn map_bytes(size: u64) -> u64 {
    size.div_ceil(BLOCK as u64).div_ceil(8)
}

#[derive(Deserialize, Serialize)]
struct Manifest {
    version: u32,
    base: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    snapshot_base: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
    size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent: Option<ParentState>,
    modified: (i64, i64),
}

#[derive(Deserialize, Serialize)]
struct ParentState {
    delta_modified: (i64, i64),
    map_modified: (i64, i64),
}

impl Manifest {
    fn base_size(&self) -> u64 {
        self.base_size.unwrap_or(self.size)
    }

    fn source_size(&self) -> u64 {
        self.source_size.unwrap_or_else(|| self.base_size())
    }
}

pub(crate) struct Info {
    pub base: String,
    pub snapshot_base: bool,
    pub size: u64,
    pub allocated: u64,
}

pub(crate) struct AllocationMap {
    file: File,
    bits: Vec<u8>,
    pending: Mutex<BTreeSet<usize>>,
}

impl AllocationMap {
    fn open(file: File, size: u64) -> Result<Self> {
        let pages = size.div_ceil(BLOCK as u64);
        let mut bits = vec![0; map_bytes(size) as usize];
        file.read_exact_at(&mut bits, 0)?;
        if pages % 8 != 0 {
            ensure!(
                bits.last().unwrap() >> (pages % 8) == 0,
                "invalid overlay allocation map"
            );
        }
        Ok(Self {
            file,
            bits,
            pending: Mutex::new(BTreeSet::new()),
        })
    }

    pub(super) fn contains(&self, page: u64) -> bool {
        self.bits[page as usize / 8] & (1 << (page % 8)) != 0
    }

    pub(super) fn allocate(&mut self, page: u64) {
        let byte = page as usize / 8;
        self.bits[byte] |= 1 << (page % 8);
        self.pending.get_mut().unwrap().insert(byte / BLOCK * BLOCK);
    }

    pub(super) fn flush(&self) -> io::Result<()> {
        // Disk::flush syncs the data first. A bitmap bit can only expose data
        // that has already reached durable storage.
        let mut pending = self.pending.lock().unwrap();
        if !pending.is_empty() {
            for &offset in &*pending {
                self.file.write_all_at(
                    &self.bits[offset..(offset + BLOCK).min(self.bits.len())],
                    offset as u64,
                )?;
            }
            self.file.sync_data()?;
            pending.clear();
        }
        Ok(())
    }

    pub(super) fn blocks(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.blocks())
    }

    pub(super) fn pages(&self) -> impl Iterator<Item = u64> + '_ {
        self.bits
            .iter()
            .enumerate()
            .filter(|(_, byte)| **byte != 0)
            .flat_map(|(index, byte)| {
                (0..8).filter_map(move |bit| {
                    (byte & (1 << bit) != 0).then_some(index as u64 * 8 + bit)
                })
            })
    }
}

fn managed_name<'a>(volumes: &Path, path: &'a Path) -> Option<&'a str> {
    if path.parent() != Some(volumes) {
        return None;
    }
    let name = path.file_name()?.to_str()?.strip_suffix(".raw")?;
    crate::cluster::valid_name(name).then_some(name)
}

pub(crate) fn is_overlay(volumes: &Path, path: &Path) -> bool {
    managed_name(volumes, path).is_some()
        && fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
        && fs::symlink_metadata(path.join(MANIFEST)).is_ok_and(|meta| meta.is_file())
}

fn manifest(path: &Path) -> Result<Manifest> {
    let file = file(path.join(MANIFEST).as_path(), false)?;
    ensure!(file.metadata()?.len() <= 4096, "invalid overlay manifest");
    let info: Manifest = serde_json::from_reader(file)?;
    ensure!(
        ((info.version == 1 && info.parent.is_none())
            || (info.version == 2 && info.parent.is_some() && info.source_size.is_some()))
            && crate::cluster::valid_name(&info.base)
            && (!info.snapshot_base || crate::api::valid_snapshot_id(&info.base))
            && info
                .owner
                .as_deref()
                .is_none_or(crate::cluster::valid_vm_id)
            && (512..=MAX_DISK).contains(&info.size)
            && info.size % 512 == 0
            && (512..=info.size).contains(&info.base_size())
            && info.base_size() % 512 == 0
            && (info.base_size()..=info.size).contains(&info.source_size())
            && info.source_size() % 512 == 0
            && (!info.snapshot_base || info.source_size.is_none()),
        "invalid overlay manifest"
    );
    Ok(info)
}

pub(crate) fn info(path: &Path) -> Result<Info> {
    let entry = manifest(path)?;
    let data = fs::symlink_metadata(path.join(DATA))?;
    let map = fs::symlink_metadata(path.join(MAP))?;
    validate_extents(entry.size, &data, &map)?;
    Ok(Info {
        base: entry.base,
        snapshot_base: entry.snapshot_base,
        size: entry.size,
        allocated: data
            .blocks()
            .saturating_add(map.blocks())
            .saturating_mul(512),
    })
}

fn validate_extents(size: u64, data: &Metadata, map: &Metadata) -> Result<()> {
    // A resize can leave a larger sparse tail if interrupted before the
    // manifest is committed. Readers use only the committed size.
    ensure!(
        data.is_file()
            && (size..=MAX_DISK).contains(&data.len())
            && data.len() % 512 == 0
            && map.is_file()
            && (map_bytes(size)..=map_bytes(MAX_DISK)).contains(&map.len()),
        "invalid overlay files"
    );
    Ok(())
}

fn file(path: &Path, writable: bool) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(writable)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    ensure!(
        file.metadata()?.is_file(),
        "{} must be a regular file",
        path.display()
    );
    Ok(file)
}

fn create_file(path: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?)
}

fn lock(file: &File, mode: libc::c_int, what: &str) -> Result<()> {
    if unsafe { libc::flock(file.as_raw_fd(), mode | libc::LOCK_NB) } != 0 {
        return Err(io::Error::last_os_error()).with_context(|| format!("{what} is in use"));
    }
    Ok(())
}

fn base_path(volumes: &Path, name: &str) -> Result<std::path::PathBuf> {
    ensure!(
        crate::cluster::valid_name(name),
        "invalid overlay base name"
    );
    Ok(volumes.join(format!("{name}.raw")))
}

fn base_size(base: &File) -> Result<u64> {
    let size = base.metadata()?.len();
    ensure!(
        (512..=MAX_DISK).contains(&size) && size % 512 == 0,
        "invalid overlay base size"
    );
    Ok(size)
}

fn virtual_size(base: u64, requested: Option<u64>) -> Result<u64> {
    let size = requested.unwrap_or(base);
    ensure!(
        (base..=MAX_DISK).contains(&size) && size % 512 == 0,
        "overlay size must be a multiple of 512 bytes, at least the base size ({base} bytes) and at most 128 GiB"
    );
    Ok(size)
}

pub(crate) fn inspect(
    volumes: &Path,
    path: &Path,
    base: &str,
    size: Option<u64>,
) -> Result<(u64, u64)> {
    let name = managed_name(volumes, path).context("overlay must be a managed RAW disk")?;
    if is_overlay(volumes, path) {
        let overlay = info(path)?;
        ensure_no_children(volumes, &fs::symlink_metadata(path.join(DATA))?)?;
        ensure!(
            base.is_empty() || base == overlay.base,
            "overlay already exists with another base"
        );
        ensure!(
            size.is_none_or(|size| size == overlay.size),
            "overlay already exists with a different size"
        );
        return Ok((overlay.size, overlay.allocated));
    }
    ensure!(!base.is_empty(), "overlay disk is unavailable on this node");
    ensure!(
        name != base,
        "overlay and its base must have different names"
    );
    match fs::symlink_metadata(path) {
        Ok(_) => anyhow::bail!("overlay disk name already exists"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let source = base_path(volumes, base)?;
    if is_overlay(volumes, &source) {
        let (disk, _) =
            open_chain(volumes, &source, false, MAX_LAYERS - 1).context("open source overlay")?;
        return Ok((virtual_size(disk.len, size)?, 0));
    }
    let base = file(&source, false)?;
    lock(&base, libc::LOCK_SH, "overlay base")?;
    Ok((virtual_size(base_size(&base)?, size)?, 0))
}

fn create(
    volumes: &Path,
    path: &Path,
    base_path: &Path,
    name: &str,
    size: Option<u64>,
    owner: Option<&str>,
    snapshot_base: bool,
) -> Result<()> {
    ensure!(
        base_path != path,
        "overlay and its base must have different names"
    );
    let base = file(base_path, false)?;
    lock(&base, libc::LOCK_SH, "overlay base")?;
    let base_size = base_size(&base)?;
    let size = virtual_size(base_size, size)?;
    let metadata = base.metadata()?;
    publish(
        volumes,
        path,
        (base_path, &metadata),
        Manifest {
            version: 1,
            base: name.to_owned(),
            snapshot_base,
            owner: owner.map(str::to_owned),
            size,
            base_size: (size != base_size).then_some(base_size),
            source_size: None,
            parent: None,
            modified: (metadata.mtime(), metadata.mtime_nsec()),
        },
        None,
    )
}

fn create_child(
    volumes: &Path,
    path: &Path,
    source: &Path,
    name: &str,
    size: Option<u64>,
    owner: &str,
) -> Result<()> {
    let (disk, _) =
        open_chain(volumes, source, false, MAX_LAYERS - 1).context("open source overlay")?;
    let size = virtual_size(disk.len, size)?;
    let metadata = disk.base.as_ref().unwrap().metadata()?;
    let delta = disk.overlay.as_ref().unwrap().metadata()?;
    let map = disk.persistent_map.as_ref().unwrap().file.metadata()?;
    // Linking the parent delta pins its identity and prevents writes and
    // removal through the managed disk API while any child still references it.
    publish(
        volumes,
        path,
        (&source.join(BASE), &metadata),
        Manifest {
            version: 2,
            base: name.to_owned(),
            snapshot_base: false,
            owner: Some(owner.to_owned()),
            size,
            base_size: (size != disk.base_len).then_some(disk.base_len),
            source_size: Some(disk.len),
            parent: Some(ParentState {
                delta_modified: (delta.mtime(), delta.mtime_nsec()),
                map_modified: (map.mtime(), map.mtime_nsec()),
            }),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
        },
        Some((&source.join(DATA), &delta)),
    )
}

fn link_checked(source: &Path, destination: &Path, metadata: &Metadata) -> Result<()> {
    fs::hard_link(source, destination)?;
    let linked = fs::symlink_metadata(destination)?;
    ensure!(
        linked.is_file() && (linked.dev(), linked.ino()) == (metadata.dev(), metadata.ino()),
        "overlay backing file changed during creation"
    );
    Ok(())
}

fn publish(
    volumes: &Path,
    path: &Path,
    (base_path, metadata): (&Path, &Metadata),
    info: Manifest,
    parent: Option<(&Path, &Metadata)>,
) -> Result<()> {
    let temporary = tempfile::Builder::new()
        .prefix(".creating-overlay-")
        .tempdir_in(volumes)?;
    let dir = temporary.path();
    link_checked(base_path, &dir.join(BASE), metadata)?;
    if let Some((path, metadata)) = parent {
        link_checked(path, &dir.join(PARENT_DELTA), metadata)?;
    }
    let data = create_file(&dir.join(DATA))?;
    let map = create_file(&dir.join(MAP))?;
    data.set_len(info.size)?;
    data.sync_all()?;
    map.set_len(map_bytes(info.size))?;
    map.sync_all()?;
    let file = create_file(&dir.join(MANIFEST))?;
    serde_json::to_writer(&file, &info)?;
    file.sync_all()?;
    File::open(dir)?.sync_all()?;
    match rename_noreplace(dir, path) {
        Ok(()) => File::open(volumes)?.sync_all()?,
        Err(error)
            if is_overlay(volumes, path)
                && matches!(error.raw_os_error(), Some(libc::ENOTEMPTY | libc::EEXIST)) => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

pub(crate) fn create_from_snapshot(
    volumes: &Path,
    path: &Path,
    source: &Path,
    snapshot_id: &str,
    size: Option<u64>,
    owner: Option<&str>,
) -> Result<()> {
    ensure!(
        crate::api::valid_snapshot_id(snapshot_id),
        "invalid snapshot ID"
    );
    create_volume(volumes, path, source, snapshot_id, size, owner, true)
}

pub(crate) fn create_from_raw(
    volumes: &Path,
    path: &Path,
    name: &str,
    size: Option<u64>,
) -> Result<()> {
    create_volume(
        volumes,
        path,
        &base_path(volumes, name)?,
        name,
        size,
        None,
        false,
    )
}

pub(crate) enum PopulatedFormat {
    Overlay,
    Raw,
}

pub(crate) fn create_populated<T>(
    volumes: &Path,
    path: &Path,
    name: &str,
    size: u64,
    format: PopulatedFormat,
    populate: impl FnOnce(&File, &Path) -> Result<T>,
    before_publish: impl FnOnce(&Path, T) -> Result<()>,
) -> Result<()> {
    inspect(volumes, path, name, Some(size))?;
    ensure!(!path.exists(), "RAW image name already exists");
    let original = base_path(volumes, name)?;
    let base = file(&original, false)?;
    lock(&base, libc::LOCK_SH, "overlay base")?;
    let stage = tempfile::Builder::new()
        .prefix(".importing-raw-")
        .tempdir_in(volumes)?;
    let image_path = stage.path().join("image");
    let image = create_file(&image_path)?;
    let metadata = populate(&base, &image_path)?;
    ensure!(
        image.metadata()?.len() == size,
        "invalid populated disk size"
    );
    let output = match format {
        PopulatedFormat::Raw => image_path,
        PopulatedFormat::Overlay => {
            let overlay = stage.path().join("image.raw");
            create(stage.path(), &overlay, &original, name, Some(size), None, false)?;
            let mut disk = open_existing(stage.path(), &overlay, true, |_| Ok(()))?;
            seed(&mut disk, &base, &image)?;
            disk.flush()?;
            drop(disk);
            overlay
        }
    };
    before_publish(&output, metadata)?;
    File::open(&output)?.sync_all()?;
    // A concurrent creator may have claimed the destination while we built it.
    rename_noreplace(&output, path)?;
    File::open(volumes)?.sync_all()?;
    Ok(())
}

fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    if unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn seed(disk: &mut Disk, base: &File, image: &File) -> Result<()> {
    let mut next = vec![0; 1 << 20];
    let mut previous = vec![0; next.len()];
    // Also visit base extents, since a hole in the new image can mask base data.
    for file in [image, base] {
        let len = file.metadata()?.len();
        let mut offset = 0;
        while offset < len {
            let data = unsafe { libc::lseek(file.as_raw_fd(), offset as i64, libc::SEEK_DATA) };
            let (start, end) = if data < 0 {
                let error = io::Error::last_os_error();
                match error.raw_os_error() {
                    Some(libc::ENXIO) => break,
                    Some(libc::EINVAL) => (offset, len),
                    _ => return Err(error.into()),
                }
            } else {
                let hole = unsafe { libc::lseek(file.as_raw_fd(), data, libc::SEEK_HOLE) };
                if hole < 0 {
                    return Err(io::Error::last_os_error().into());
                }
                (
                    (data as u64 / BLOCK as u64) * BLOCK as u64,
                    (hole as u64).div_ceil(BLOCK as u64) * BLOCK as u64,
                )
            };
            offset = start;
            let end = end.min(disk.len);
            while offset < end {
                let count = (end - offset).min(next.len() as u64) as usize;
                image.read_exact_at(&mut next[..count], offset)?;
                disk.read(offset, &mut previous[..count])?;
                for (index, (new, old)) in next[..count]
                    .chunks(BLOCK)
                    .zip(previous[..count].chunks(BLOCK))
                    .enumerate()
                {
                    if new == old {
                        continue;
                    }
                    let start = offset + (index * BLOCK) as u64;
                    let page = start / BLOCK as u64;
                    if !disk.has_page(page) && new.iter().all(|&byte| byte == 0) {
                        // The bitmap masks the base even when the delta page is a hole.
                        disk.persistent_map.as_mut().unwrap().allocate(page);
                    } else {
                        disk.write(start, new)?;
                    }
                }
                offset += count as u64;
            }
        }
    }
    Ok(())
}

fn create_volume(
    volumes: &Path,
    path: &Path,
    source: &Path,
    name: &str,
    size: Option<u64>,
    owner: Option<&str>,
    snapshot_base: bool,
) -> Result<()> {
    ensure!(
        managed_name(volumes, path).is_some(),
        "invalid overlay path"
    );
    let original = fs::symlink_metadata(source)?;
    ensure!(original.is_file(), "overlay base must be a RAW file");
    ensure!(
        !snapshot_base || original.permissions().readonly(),
        "overlay artifact must be a read-only RAW image"
    );
    if !is_overlay(volumes, path) {
        create(volumes, path, source, name, size, owner, snapshot_base)?;
    }
    let overlay = manifest(path)?;
    let base = fs::symlink_metadata(path.join(BASE))?;
    ensure!(
        overlay.owner.as_deref() == owner
            && overlay.snapshot_base == snapshot_base
            && overlay.base == name
            && size.is_none_or(|size| size == overlay.size)
            && overlay.base_size() == original.len()
            && base.is_file()
            && base.dev() == original.dev()
            && base.ino() == original.ino()
            && overlay.modified == (base.mtime(), base.mtime_nsec()),
        "existing overlay has a different owner, base or size"
    );
    validate_extents(
        overlay.size,
        &fs::symlink_metadata(path.join(DATA))?,
        &fs::symlink_metadata(path.join(MAP))?,
    )
}

pub(crate) fn open(
    volumes: &Path,
    path: &Path,
    new_base: &str,
    size: Option<u64>,
    owner: &str,
) -> Result<Disk> {
    ensure!(
        managed_name(volumes, path).is_some(),
        "overlay must be a managed RAW disk"
    );
    if !new_base.is_empty() && !is_overlay(volumes, path) {
        inspect(volumes, path, new_base, size)?;
        let source = base_path(volumes, new_base)?;
        if is_overlay(volumes, &source) {
            create_child(volumes, path, &source, new_base, size, owner)?;
        } else {
            create(volumes, path, &source, new_base, size, Some(owner), false)?;
        }
    }
    open_existing(volumes, path, true, |info| {
        ensure!(
            new_base.is_empty() || (new_base == info.base && info.owner.as_deref() == Some(owner)),
            "overlay disk name already exists"
        );
        ensure!(
            new_base.is_empty() || size.unwrap_or_else(|| info.source_size()) == info.size,
            "overlay already exists with a different size"
        );
        Ok(())
    })
}

pub(crate) fn open_read_only(volumes: &Path, path: &Path) -> Result<Disk> {
    open_existing(volumes, path, false, |_| Ok(()))
}

fn open_existing(
    volumes: &Path,
    path: &Path,
    writable: bool,
    validate: impl FnOnce(&Manifest) -> Result<()>,
) -> Result<Disk> {
    let (disk, info) = open_chain(volumes, path, writable, MAX_LAYERS)?;
    validate(&info)?;
    Ok(disk)
}

fn lock_data(volumes: &Path, path: &Path, writable: bool) -> Result<(File, Metadata)> {
    ensure!(
        is_overlay(volumes, path),
        "overlay disk is unavailable on this node"
    );
    let data_path = path.join(DATA);
    let data = file(&data_path, writable)?;
    let mode = if writable {
        libc::LOCK_EX
    } else {
        libc::LOCK_SH
    };
    lock(&data, mode, "overlay disk")?;
    let data_metadata = data.metadata()?;
    let current = fs::symlink_metadata(&data_path)?;
    ensure!(
        (current.dev(), current.ino()) == (data_metadata.dev(), data_metadata.ino()),
        "overlay disk changed while opening it"
    );
    if writable {
        ensure_no_children(volumes, &data_metadata)?;
    }
    Ok((data, data_metadata))
}

fn open_chain(
    volumes: &Path,
    path: &Path,
    writable: bool,
    layers: usize,
) -> Result<(Disk, Manifest)> {
    open_chain_at(volumes, volumes, path, writable, layers)
}

fn open_chain_at(
    volumes: &Path,
    location: &Path,
    path: &Path,
    writable: bool,
    layers: usize,
) -> Result<(Disk, Manifest)> {
    ensure!(layers > 0, "RAW overlay chain exceeds {MAX_LAYERS} layers");
    let (data, data_metadata) = lock_data(location, path, writable)?;
    let info = manifest(path)?;
    let map = file(&path.join(MAP), writable)?;
    validate_extents(info.size, &data_metadata, &map.metadata()?)?;
    let base = file(&path.join(BASE), false)?;
    lock(&base, libc::LOCK_SH, "overlay base")?;
    let metadata = base.metadata()?;
    ensure!(
        metadata.len() == info.base_size()
            && (metadata.mtime(), metadata.mtime_nsec()) == info.modified,
        "overlay base or disk was modified outside REmu"
    );
    let map = AllocationMap::open(map, info.size)?;
    let mut disk = Disk::new(base, Some(data), Some(info.size))?;
    disk.persistent_map = Some(map);
    if let Some(state) = &info.parent {
        let source = base_path(volumes, &info.base)?;
        let (parent, _) = open_chain(volumes, &source, false, layers - 1)
            .with_context(|| format!("open parent overlay {}", info.base))?;
        let pin = fs::symlink_metadata(path.join(PARENT_DELTA))?;
        let parent_base = parent.base.as_ref().unwrap().metadata()?;
        let delta = parent.overlay.as_ref().unwrap().metadata()?;
        let map = parent.persistent_map.as_ref().unwrap().file.metadata()?;
        ensure!(
            pin.is_file()
                && (pin.dev(), pin.ino()) == (delta.dev(), delta.ino())
                && (metadata.dev(), metadata.ino()) == (parent_base.dev(), parent_base.ino())
                && parent.len == info.source_size()
                && (delta.mtime(), delta.mtime_nsec()) == state.delta_modified
                && (map.mtime(), map.mtime_nsec()) == state.map_modified,
            "parent overlay was replaced or modified outside REmu"
        );
        disk.parent = Some(Box::new(parent));
    }
    Ok((disk, info))
}

pub(super) fn prepare_restore(
    volumes: &Path,
    path: &Path,
    next: &Path,
    image: &File,
) -> Result<(Disk, Disk)> {
    let (old, info) = open_chain(volumes, path, true, MAX_LAYERS)?;
    ensure!(
        old.len == image.metadata()?.len(),
        "snapshot disk size differs from current disk"
    );
    fs::create_dir(next)?;
    fs::hard_link(path.join(BASE), next.join(BASE))?;
    if info.parent.is_some() {
        fs::hard_link(path.join(PARENT_DELTA), next.join(PARENT_DELTA))?;
    }
    let manifest = create_file(&next.join(MANIFEST))?;
    serde_json::to_writer(&manifest, &info)?;
    manifest.sync_all()?;
    let data = create_file(&next.join(DATA))?;
    data.set_len(info.size)?;
    let map = create_file(&next.join(MAP))?;
    map.set_len(map_bytes(info.size))?;
    map.sync_all()?;
    data.sync_all()?;
    let (mut disk, _) = open_chain_at(volumes, next.parent().unwrap(), next, true, MAX_LAYERS)?;
    if info.parent.is_none() {
        let base = disk.base.as_ref().unwrap().try_clone()?;
        seed(&mut disk, &base, image)?;
    } else {
        // Compare the effective parent chain, including pages masking its base.
        let mut saved = vec![0; 1 << 20];
        let mut current = vec![0; saved.len()];
        let mut offset = 0;
        while offset < disk.len {
            let count = (disk.len - offset).min(saved.len() as u64) as usize;
            image.read_exact_at(&mut saved[..count], offset)?;
            disk.read(offset, &mut current[..count])?;
            for (i, (new, old)) in saved[..count]
                .chunks(BLOCK)
                .zip(current[..count].chunks(BLOCK))
                .enumerate()
            {
                if new != old {
                    let position = offset + (i * BLOCK) as u64;
                    if new.iter().all(|&byte| byte == 0) {
                        disk.persistent_map
                            .as_mut()
                            .unwrap()
                            .allocate(position / BLOCK as u64);
                    } else {
                        disk.write(position, new)?;
                    }
                }
            }
            offset += count as u64;
        }
    }
    disk.flush()?;
    File::open(next)?.sync_all()?;
    Ok((old, disk))
}

pub(crate) fn resize(volumes: &Path, path: &Path, size: u64) -> Result<()> {
    let (data, data_meta) = lock_data(volumes, path, true)?;
    let mut info = manifest(path)?;
    ensure!(size >= info.size, "shrinking RAW images is unsupported");
    virtual_size(info.base_size(), Some(size))?;
    let map = file(&path.join(MAP), true)?;
    let map_meta = map.metadata()?;
    validate_extents(info.size, &data_meta, &map_meta)?;
    let directory = File::open(path)?;
    if size != info.size {
        let next = tempfile::NamedTempFile::new_in(path)?;
        info.base_size = Some(info.base_size());
        info.size = size;
        serde_json::to_writer(next.as_file(), &info)?;
        next.as_file().sync_all()?;

        if data_meta.len() < size {
            data.set_len(size)?;
        }
        if map_meta.len() < map_bytes(size) {
            map.set_len(map_bytes(size))?;
        }
        data.sync_all()?;
        map.sync_all()?;
        // Commit only after the new data and allocation range are durable.
        next.persist(path.join(MANIFEST))?;
    }
    directory.sync_all()?;
    Ok(())
}

pub(crate) fn ensure_unreferenced(volumes: &Path, base: &File) -> Result<()> {
    ensure_unused_link(
        volumes,
        &base.metadata()?,
        BASE,
        "RAW image is the base of a persistent overlay",
    )
}

fn ensure_no_children(volumes: &Path, delta: &Metadata) -> Result<()> {
    ensure_unused_link(
        volumes,
        delta,
        PARENT_DELTA,
        "overlay disk is the parent of another overlay",
    )
}

fn ensure_unused_link(volumes: &Path, file: &Metadata, name: &str, error: &str) -> Result<()> {
    if file.nlink() <= 1 {
        return Ok(());
    }
    let entries = match fs::read_dir(volumes) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let path = entry?.path();
        if !is_overlay(volumes, &path) {
            continue;
        }
        match fs::symlink_metadata(path.join(name)) {
            Ok(link) => ensure!(
                link.dev() != file.dev() || link.ino() != file.ino(),
                "{error}"
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

pub(crate) fn check_removable(volumes: &Path, path: &Path) -> Result<()> {
    let (_data, _) = lock_data(volumes, path, true)?;
    info(path)?;
    Ok(())
}

pub(crate) fn remove(volumes: &Path, path: &Path) -> Result<()> {
    let (_data, _) = lock_data(volumes, path, true)?;
    info(path)?;
    let temporary = tempfile::Builder::new()
        .prefix(".deleting-overlay-")
        .tempdir_in(volumes)?;
    fs::rename(path, temporary.path().join("overlay"))?;
    File::open(volumes)?.sync_all()?;
    temporary.close()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const FIRST: &str = "vm-11111111111111111111111111111111";
    const SECOND: &str = "vm-22222222222222222222222222222222";

    #[test]
    fn restore_nested_overlay_preserves_parent_and_persistent_writes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let volumes = dir.path();
        let base = volumes.join("base.raw");
        let parent = volumes.join("parent.raw");
        let child = volumes.join("child.raw");
        fs::write(&base, [0x55; 3 * BLOCK])?;
        create_from_raw(volumes, &parent, "base", None)?;
        let mut disk = open(volumes, &parent, "", None, FIRST)?;
        disk.write(0, &[0x77; BLOCK])?;
        disk.flush()?;
        drop(disk);
        let mut disk = open(volumes, &child, "parent", None, SECOND)?;
        disk.write(0, &[0x88; BLOCK])?;
        disk.flush()?;
        drop(disk);
        let image = tempfile::tempfile()?;
        image.set_len((3 * BLOCK) as u64)?;
        image.write_all_at(&[0x55; BLOCK], BLOCK as u64)?;
        image.write_all_at(&[0x99; BLOCK], (2 * BLOCK) as u64)?;
        let (pending, mut disk) = crate::disk::RestoreDisk::prepare(volumes, &child, &image)?;
        pending.commit()?;
        let mut actual = [0; 3 * BLOCK];
        let mut saved = [0; 3 * BLOCK];
        image.read_exact_at(&mut saved, 0)?;
        disk.read(0, &mut actual)?;
        assert_eq!(actual, saved);
        disk.write(0, b"after")?;
        disk.flush()?;
        drop(disk);
        open_read_only(volumes, &child)?.read(0, &mut actual)?;
        assert_eq!(&actual[..5], b"after");
        assert_eq!(&actual[5..], &saved[5..]);
        open_read_only(volumes, &parent)?.read(0, &mut actual)?;
        assert_eq!(&actual[..BLOCK], &[0x77; BLOCK]);
        assert_eq!(fs::read(base)?, [0x55; 3 * BLOCK]);
        Ok(())
    }

    #[test]
    fn populated_overlay_stores_changes_and_masks_base_data_with_holes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let volumes = dir.path();
        let base = volumes.join("base.raw");
        let path = volumes.join("populated.raw");
        fs::write(&base, [0x55; 2 * BLOCK])?;
        let size = (3 * BLOCK) as u64;

        assert!(
            create_populated(volumes, &path, "base", size, PopulatedFormat::Overlay, |_, _| -> Result<()> {
                anyhow::bail!("installer failed")
            }, |_, _| Ok(()))
            .is_err()
        );
        assert!(!path.exists());

        create_populated(volumes, &path, "base", size, PopulatedFormat::Overlay, |_, image| {
            let image = OpenOptions::new().write(true).open(image)?;
            image.set_len(size)?;
            image.write_all_at(&[0x55; BLOCK], 0)?;
            image.write_all_at(&[0x77], (2 * BLOCK) as u64)?;
            Ok(())
        }, |_, _| Ok(()))?;
        let disk = open_read_only(volumes, &path)?;
        let mut data = [0; 3 * BLOCK];
        disk.read(0, &mut data)?;
        assert_eq!(&data[..BLOCK], &[0x55; BLOCK]);
        assert_eq!(&data[BLOCK..2 * BLOCK], &[0; BLOCK]);
        assert_eq!(data[2 * BLOCK], 0x77);
        assert_eq!(&data[2 * BLOCK + 1..], &[0; BLOCK - 1]);
        assert!(fs::metadata(path.join(DATA))?.blocks() * 512 <= BLOCK as u64);
        assert_eq!(fs::read(base)?, [0x55; 2 * BLOCK]);
        Ok(())
    }

    #[test]
    fn storage_overlay_can_be_retried_and_attached_as_an_existing_disk() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let base = root.join("base.raw");
        let overlay = root.join("managed.raw");
        fs::write(&base, [0x45; BLOCK])?;
        let size = 2 * BLOCK as u64;

        create_from_raw(root, &overlay, "base", Some(size))?;
        create_from_raw(root, &overlay, "base", Some(size))?;
        assert!(create_from_raw(root, &overlay, "base", Some(size + 512)).is_err());
        assert!(ensure_unreferenced(root, &File::open(&base)?).is_err());
        assert_eq!(info(&overlay)?.allocated, 0);

        let mut disk = open(root, &overlay, "", None, FIRST)?;
        let mut bytes = [0; 2];
        disk.read(0, &mut bytes)?;
        assert_eq!(bytes, [0x45; 2]);
        disk.write(0, &[7])?;
        disk.flush()?;
        assert_eq!(fs::read(&base)?[0], 0x45);
        Ok(())
    }

    #[test]
    fn snapshot_overlays_share_a_read_only_base_and_persist_independent_writes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let volumes = dir.path().join("volumes");
        fs::create_dir(&volumes)?;
        let source = dir.path().join("artifact");
        fs::write(&source, [0x29; BLOCK * 2])?;
        fs::set_permissions(&source, fs::Permissions::from_mode(0o400))?;
        let id = "snap-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let first = volumes.join("first.raw");
        let second = volumes.join("second.raw");

        create_from_snapshot(&volumes, &first, &source, id, None, Some(FIRST))?;
        create_from_snapshot(&volumes, &second, &source, id, None, Some(SECOND))?;
        let image = info(&first)?;
        assert_eq!(image.base, id);
        assert!(image.snapshot_base);
        assert_eq!(image.allocated, 0);
        assert_eq!(fs::metadata(&source)?.nlink(), 3);
        assert!(create_from_snapshot(&volumes, &first, &source, id, None, Some(SECOND)).is_err());

        let mut disk = open(&volumes, &first, "", None, FIRST)?;
        disk.write(0, &[0])?;
        disk.flush()?;
        create_from_snapshot(&volumes, &first, &source, id, None, Some(FIRST))?;
        drop(disk);
        fs::remove_file(&source)?;
        let disk = open(&volumes, &first, "", None, FIRST)?;
        let sibling = open(&volumes, &second, "", None, SECOND)?;
        let mut bytes = [0; 2];
        disk.read(0, &mut bytes)?;
        assert_eq!(bytes, [0, 0x29]);
        sibling.read(0, &mut bytes)?;
        assert_eq!(bytes, [0x29; 2]);
        Ok(())
    }

    #[test]
    fn overlays_preserve_zero_writes_and_keep_the_base_protected_when_closed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let base = root.join("base.raw");
        let first = root.join("first.raw");
        let second = root.join("second.raw");
        super::super::create(&base, 1)?;
        let source = file(&base, true)?;
        source.write_all_at(&[0x9a; BLOCK * 2], 0)?;
        let mut disk = open(root, &first, "base", None, FIRST)?;
        let sibling = open(root, &second, "base", None, SECOND)?;
        assert!(open(root, &first, "", None, FIRST).is_err());
        assert!(open_read_only(root, &first).is_err());
        disk.write(0, &[0; BLOCK])?;
        disk.write(BLOCK as u64, &[5])?;
        disk.flush()?;
        drop(disk);
        drop(sibling);
        assert!(ensure_unreferenced(root, &source).is_err());
        assert!(open(root, &first, "base", None, SECOND).is_err());
        let disk = open_read_only(root, &first)?;
        let sibling = open(root, &second, "", None, SECOND)?;
        let mut bytes = [0; BLOCK + 2];
        disk.read(0, &mut bytes)?;
        assert_eq!(&bytes[..BLOCK], &[0; BLOCK]);
        assert_eq!(&bytes[BLOCK..], &[5, 0x9a]);
        sibling.read(0, &mut bytes)?;
        assert_eq!(bytes, [0x9a; BLOCK + 2]);
        let merged = tempfile::tempfile_in(root)?;
        disk.full_image(&merged)?;
        merged.read_exact_at(&mut bytes, 0)?;
        assert_eq!(&bytes[BLOCK - 1..], &[0, 5, 0x9a]);
        assert!(info(&first)?.allocated < 1 << 20);
        assert!(remove(root, &first).is_err());
        drop(disk);
        drop(sibling);

        remove(root, &first)?;
        assert!(ensure_unreferenced(root, &source).is_err());
        remove(root, &second)?;
        ensure_unreferenced(root, &source)?;
        source.read_exact_at(&mut bytes, 0)?;
        assert_eq!(bytes, [0x9a; BLOCK + 2]);
        Ok(())
    }

    #[test]
    fn expanded_overlay_keeps_base_bytes_and_persists_writes_in_zero_filled_space() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let base = root.join("base.raw");
        let expanded = root.join("expanded.raw");
        let source = create_file(&base)?;
        let base_size = BLOCK as u64 + 512;
        let size = (1 << 30) + 512;
        source.set_len(base_size)?;
        source.write_all_at(&[0x2a; 512], BLOCK as u64)?;

        assert!(inspect(root, &expanded, "base", Some(base_size - 512)).is_err());
        assert!(inspect(root, &expanded, "base", Some(MAX_DISK + 512)).is_err());
        assert!(inspect(root, &expanded, "base", Some(base_size + 1)).is_err());
        assert_eq!(inspect(root, &expanded, "base", Some(size))?, (size, 0));

        let mut disk = open(root, &expanded, "base", Some(size), FIRST)?;
        let mut bytes = [0xff; 6];
        disk.read(base_size - 2, &mut bytes)?;
        assert_eq!(bytes, [0x2a, 0x2a, 0, 0, 0, 0]);
        disk.write(base_size - 1, &[0, 0xb4])?;
        disk.write(size - 1, &[0xc7])?;
        disk.flush()?;
        drop(disk);

        assert!(open(root, &expanded, "base", Some(size + 512), FIRST).is_err());
        let disk = open(root, &expanded, "", None, FIRST)?;
        assert_eq!(disk.len, size);
        disk.read(base_size - 2, &mut bytes)?;
        assert_eq!(bytes, [0x2a, 0, 0xb4, 0, 0, 0]);
        disk.read(size - 6, &mut bytes)?;
        assert_eq!(bytes, [0, 0, 0, 0, 0, 0xc7]);
        assert_eq!(info(&expanded)?.size, size);
        assert!(info(&expanded)?.allocated < 1 << 20);

        let flat = tempfile::tempfile_in(root)?;
        disk.full_image(&flat)?;
        assert_eq!(flat.metadata()?.len(), size);
        flat.read_exact_at(&mut bytes, base_size - 2)?;
        assert_eq!(bytes, [0x2a, 0, 0xb4, 0, 0, 0]);
        flat.read_exact_at(&mut bytes, size - 6)?;
        assert_eq!(bytes, [0, 0, 0, 0, 0, 0xc7]);
        assert_eq!(source.metadata()?.len(), base_size);
        source.read_exact_at(&mut bytes, base_size - 6)?;
        assert_eq!(bytes, [0x2a; 6]);

        let larger = size + 8 * BLOCK as u64;
        assert!(resize(root, &expanded, larger).is_err());
        drop(disk);
        assert!(resize(root, &expanded, size - 512).is_err());
        resize(root, &expanded, larger)?;
        resize(root, &expanded, larger)?;
        let mut disk = open(root, &expanded, "", None, FIRST)?;
        assert_eq!(disk.len, larger);
        disk.read(base_size - 2, &mut bytes)?;
        assert_eq!(bytes, [0x2a, 0, 0xb4, 0, 0, 0]);
        disk.read(size - 1, &mut bytes)?;
        assert_eq!(bytes, [0xc7, 0, 0, 0, 0, 0]);
        disk.read(larger - 6, &mut bytes)?;
        assert_eq!(bytes, [0; 6]);
        disk.write(larger - 1, &[0x8d])?;
        disk.flush()?;
        drop(disk);

        let disk = open(root, &expanded, "", None, FIRST)?;
        disk.full_image(&flat)?;
        assert_eq!(flat.metadata()?.len(), larger);
        flat.read_exact_at(&mut bytes, larger - 6)?;
        assert_eq!(bytes, [0, 0, 0, 0, 0, 0x8d]);
        assert_eq!(source.metadata()?.len(), base_size);
        source.read_exact_at(&mut bytes, base_size - 6)?;
        assert_eq!(bytes, [0x2a; 6]);
        Ok(())
    }

    #[test]
    fn nested_overlays_share_parent_blocks_and_protect_the_chain() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let volumes = dir.path();
        let base = volumes.join("base.raw");
        let source = volumes.join("source.raw");
        let clone = volumes.join("clone.raw");
        let sibling = volumes.join("sibling.raw");
        let expanded = volumes.join("expanded.raw");
        let base_size = (2 * BLOCK) as u64;
        let source_size = (3 * BLOCK + 512) as u64;
        let expanded_size = (9 * BLOCK) as u64;
        fs::write(&base, [0x45; 2 * BLOCK])?;

        let mut disk = open(volumes, &source, "base", Some(source_size), FIRST)?;
        disk.write(0, &[0; BLOCK])?;
        disk.write(BLOCK as u64, &[7])?;
        disk.write(source_size - 1, &[8])?;
        disk.flush()?;
        assert!(inspect(volumes, &clone, "source", None).is_err());
        assert!(open(volumes, &clone, "source", None, SECOND).is_err());
        assert!(!clone.exists());
        drop(disk);

        // Model an interrupted resize with storage beyond the committed size.
        let delta = file(&source.join(DATA), true)?;
        delta.set_len(expanded_size)?;
        delta.write_all_at(&[9], source_size)?;
        let map = file(&source.join(MAP), true)?;
        map.write_all_at(&[1], map_bytes(source_size))?;

        assert!(inspect(volumes, &clone, "source", Some(source_size - 512)).is_err());
        assert_eq!(inspect(volumes, &clone, "source", None)?, (source_size, 0));
        let mut cloned = open(volumes, &clone, "source", None, SECOND)?;
        assert_eq!(cloned.len, source_size);
        assert_eq!(info(&clone)?.base, "source");
        assert_eq!(info(&clone)?.allocated, 0);
        assert_eq!(manifest(&clone)?.base_size(), base_size);
        assert_eq!(
            fs::metadata(clone.join(BASE))?.ino(),
            fs::metadata(&base)?.ino()
        );
        assert_eq!(
            fs::metadata(clone.join(PARENT_DELTA))?.ino(),
            fs::metadata(source.join(DATA))?.ino()
        );
        let other = open(volumes, &sibling, "source", None, FIRST)?;
        let mut data = [0; 2];
        cloned.read(0, &mut data)?;
        assert_eq!(data, [0, 0]);
        cloned.read(BLOCK as u64, &mut data)?;
        assert_eq!(data, [7, 0x45]);
        cloned.write(BLOCK as u64, &[10])?;
        cloned.flush()?;
        other.read(BLOCK as u64, &mut data)?;
        assert_eq!(data, [7, 0x45]);
        drop(cloned);
        drop(other);

        assert!(open(volumes, &source, "", None, FIRST).is_err());
        assert!(inspect(volumes, &source, "", None).is_err());
        assert!(resize(volumes, &source, expanded_size).is_err());
        assert!(remove(volumes, &source).is_err());

        // Further forks use the chosen source's complete view and capacity.
        let mut disk = open(volumes, &expanded, "clone", Some(expanded_size), SECOND)?;
        assert_eq!(info(&expanded)?.allocated, 0);
        disk.read(source_size - 1, &mut data)?;
        assert_eq!(data, [8, 0]);
        disk.read(BLOCK as u64, &mut data)?;
        assert_eq!(data, [10, 0x45]);
        disk.write(source_size, &[11])?;
        disk.flush()?;
        let flat = tempfile::tempfile_in(volumes)?;
        disk.full_image(&flat)?;
        assert_eq!(flat.metadata()?.len(), expanded_size);
        flat.read_exact_at(&mut data, 0)?;
        assert_eq!(data, [0, 0]);
        flat.read_exact_at(&mut data, BLOCK as u64)?;
        assert_eq!(data, [10, 0x45]);
        flat.read_exact_at(&mut data, source_size - 1)?;
        assert_eq!(data, [8, 11]);
        drop(disk);

        assert!(open(volumes, &clone, "source", None, SECOND).is_err());
        assert!(remove(volumes, &clone).is_err());
        let original = open_read_only(volumes, &source)?;
        original.read(BLOCK as u64, &mut data)?;
        assert_eq!(data, [7, 0x45]);
        drop(original);
        assert!(ensure_unreferenced(volumes, &File::open(&base)?).is_err());

        remove(volumes, &expanded)?;
        assert!(open(volumes, &clone, "source", None, FIRST).is_err());
        let disk = open(volumes, &clone, "source", None, SECOND)?;
        disk.read(0, &mut data)?;
        assert_eq!(data, [0, 0]);
        drop(disk);
        remove(volumes, &clone)?;
        remove(volumes, &sibling)?;
        open(volumes, &source, "", None, FIRST)?.write(0, &[12])?;
        Ok(())
    }

    #[test]
    fn nested_overlay_depth_is_checked_before_creation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let volumes = dir.path();
        fs::write(volumes.join("base.raw"), [0; 512])?;
        let mut source = "base".to_owned();
        for depth in 0..MAX_LAYERS {
            let name = format!("level-{depth}");
            drop(open(
                volumes,
                &volumes.join(format!("{name}.raw")),
                &source,
                None,
                FIRST,
            )?);
            source = name;
        }
        let too_deep = volumes.join("too-deep.raw");
        assert!(open(volumes, &too_deep, &source, None, FIRST).is_err());
        assert!(!too_deep.exists());
        Ok(())
    }

    #[test]
    fn interrupted_resize_keeps_legacy_overlay_readable_and_can_be_retried() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let path = root.join("child.raw");
        let source = create_file(&root.join("base.raw"))?;
        let size = BLOCK as u64 + 512;
        let larger = size + 16 * BLOCK as u64;
        source.set_len(size)?;
        source.write_all_at(&[0x77], size - 1)?;
        let mut disk = open(root, &path, "base", None, FIRST)?;
        disk.write(size - 1, &[0x18])?;
        disk.flush()?;
        drop(disk);
        assert!(manifest(&path)?.base_size.is_none());

        // Simulate an interrupted growth before the manifest replacement.
        file(&path.join(DATA), true)?.set_len(larger)?;
        file(&path.join(MAP), true)?.set_len(map_bytes(larger))?;
        assert_eq!(info(&path)?.size, size);
        let disk = open(root, &path, "", None, FIRST)?;
        assert_eq!(disk.len, size);
        let mut bytes = [0; 2];
        assert!(disk.read(size - 1, &mut bytes).is_err());
        drop(disk);

        resize(root, &path, larger)?;
        assert_eq!(info(&path)?.size, larger);
        assert_eq!(manifest(&path)?.base_size, Some(size));
        let disk = open(root, &path, "", None, FIRST)?;
        disk.read(size - 1, &mut bytes)?;
        assert_eq!(bytes, [0x18, 0]);
        assert_eq!(source.metadata()?.len(), size);
        source.read_exact_at(&mut bytes[..1], size - 1)?;
        assert_eq!(bytes[0], 0x77);
        Ok(())
    }
}
