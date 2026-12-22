use crate::{memory::Memory, virtio::BLOCK_SEGMENTS};
use anyhow::{Context, Result, ensure};
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

pub mod container;
pub(crate) mod overlay;

pub const BLOCK: usize = 4096;
pub const MAX_DISK: u64 = 128 << 30;

pub fn create(path: &Path, gib: u16) -> Result<()> {
    ensure!((1..=128).contains(&gib), "disk capacity must be 1–128 GiB");
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("create {}", path.display()))?;
    if let Err(error) = file
        .set_len(u64::from(gib) << 30)
        .and_then(|()| file.sync_all())
    {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(error).context("initialize sparse disk");
    }
    Ok(())
}

pub struct Disk {
    serial: [u8; 20],
    base: Option<File>,
    base_len: u64,
    parent: Option<Box<Disk>>,
    rbd: Option<crate::rbd::Image>,
    overlay: Option<File>,
    persistent_map: Option<overlay::AllocationMap>,
    shared_snapshot_base: bool,
    allocated: BTreeSet<u64>,
    can_discard: bool,
    tracking: bool,
    pub dirty: BTreeSet<u64>,
    pub len: u64,
}

/// A replacement disk is prepared on the same filesystem while the old disk
/// remains exclusively locked. The caller commits only after restoring KVM.
pub(crate) struct RestoreDisk {
    _old: Disk,
    stage: tempfile::TempDir,
    path: std::path::PathBuf,
}

impl RestoreDisk {
    pub(crate) fn prepare(volumes: &Path, path: &Path, image: &File) -> Result<(Self, Disk)> {
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let stage = tempfile::Builder::new()
            .prefix(".restoring-")
            .tempdir_in(parent)?;
        let next = stage.path().join("image.raw");
        let (old, disk) = if overlay::is_overlay(volumes, path) {
            overlay::prepare_restore(volumes, path, &next, image)?
        } else {
            let metadata = std::fs::symlink_metadata(path)?;
            ensure!(metadata.is_file(), "restore requires a persistent RAW disk");
            let old = Disk::open(path, 0)?;
            old.protect_writable_base(volumes)?;
            let locked = old.base.as_ref().unwrap().metadata()?;
            ensure!(
                locked.nlink() == 1
                    && (locked.dev(), locked.ino()) == (metadata.dev(), metadata.ino()),
                "RAW disk is linked or was replaced"
            );
            ensure!(
                old.len == image.metadata()?.len(),
                "snapshot disk size differs from current disk"
            );
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&next)?;
            sparse_copy(image, &file)?;
            file.set_permissions(metadata.permissions())?;
            file.sync_all()?;
            let disk = Disk::open(&next, 0)?;
            (old, disk)
        };
        File::open(stage.path())?.sync_all()?;
        Ok((
            Self {
                _old: old,
                stage,
                path: path.to_owned(),
            },
            disk,
        ))
    }

    pub(crate) fn commit(self) -> Result<()> {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let parent = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let from = CString::new(self.stage.path().join("image.raw").as_os_str().as_bytes())?;
        let to = CString::new(self.path.as_os_str().as_bytes())?;
        let directory = File::open(parent)?;
        let exchange = || -> io::Result<()> {
            if unsafe {
                libc::renameat2(
                    libc::AT_FDCWD,
                    from.as_ptr(),
                    libc::AT_FDCWD,
                    to.as_ptr(),
                    libc::RENAME_EXCHANGE,
                )
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        };
        exchange()?;
        if let Err(error) = directory
            .sync_all()
            .and_then(|()| File::open(self.stage.path())?.sync_all())
        {
            if exchange().is_err() {
                // Preserve both copies if the filesystem cannot roll back the exchange.
                let _ = self.stage.keep();
            }
            return Err(error).context("sync restored disk");
        }
        Ok(())
    }
}

impl Disk {
    pub fn open_rbd(uri: &str) -> Result<Self> {
        let image = crate::rbd::Image::open(uri)?;
        ensure!(
            image.len <= MAX_DISK,
            "RBD disk exceeds maximum supported size"
        );
        Ok(Self {
            serial: *b"remu-virtio-disk\0\0\0\0",
            len: image.len,
            base: None,
            base_len: 0,
            parent: None,
            rbd: Some(image),
            overlay: None,
            persistent_map: None,
            shared_snapshot_base: false,
            allocated: BTreeSet::new(),
            can_discard: false,
            tracking: false,
            dirty: BTreeSet::new(),
        })
    }

    pub fn is_rbd(&self) -> bool {
        self.rbd.is_some()
    }

    /// Physical blocks consumed by a RAW image, including a private overlay.
    /// RBD images have no comparable local filesystem allocation measurement.
    pub(crate) fn allocated_bytes(&self) -> io::Result<Option<u64>> {
        let Some(base) = &self.base else {
            return Ok(None);
        };
        let mut blocks = base.metadata()?.blocks();
        if self.persistent_map.is_some() || self.shared_snapshot_base {
            blocks = 0; // The shared base is charged once, as its own RAW volume.
        }
        if let Some(overlay) = &self.overlay {
            blocks = blocks.saturating_add(overlay.metadata()?.blocks());
        }
        if let Some(map) = &self.persistent_map {
            blocks = blocks.saturating_add(map.blocks()?);
        }
        Ok(Some(blocks.saturating_mul(512)))
    }

    pub fn open(path: &Path, create_gib: u16) -> Result<Self> {
        if create_gib != 0 {
            create(path, create_gib)?;
        }
        let base = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .with_context(|| format!("open disk {}", path.display()))?;
        if unsafe { libc::flock(base.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error()).context("lock writable disk");
        }
        let mut disk = Self::new(base, None, None)?;
        // Probe beyond EOF so capability detection cannot change guest data.
        let probe = disk.len.next_multiple_of(BLOCK as u64);
        disk.can_discard = punch_hole(disk.base.as_ref().unwrap(), probe, BLOCK).is_ok();
        Ok(disk)
    }

    pub(crate) fn open_private(path: &Path) -> Result<Self> {
        let base =
            File::open(path).with_context(|| format!("open disk template {}", path.display()))?;
        if unsafe { libc::flock(base.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error()).context("lock disk template");
        }
        let directory = path
            .parent()
            .context("disk template has no parent directory")?;
        let overlay = tempfile::tempfile_in(directory)?;
        overlay.set_len(base.metadata()?.len())?;
        Self::new(base, Some(overlay), None)
    }

    pub(crate) fn protect_writable_base(&self, volumes: &Path) -> Result<()> {
        overlay::ensure_unreferenced(volumes, self.base.as_ref().unwrap())
    }

    #[cfg(target_arch = "aarch64")]
    pub(crate) fn raw_file(&self) -> &File {
        self.base.as_ref().expect("RAW disk has a file")
    }

    pub fn private(base: File) -> Result<Self> {
        let file = tempfile::tempfile()?;
        file.set_len(base.metadata()?.len())?;
        Self::new(base, Some(file), None)
    }

    pub(crate) fn private_in(base: File, directory: &Path) -> Result<Self> {
        let file = tempfile::tempfile_in(directory)?;
        file.set_len(base.metadata()?.len())?;
        let mut disk = Self::new(base, Some(file), None)?;
        disk.shared_snapshot_base = true;
        Ok(disk)
    }

    fn new(base: File, overlay: Option<File>, virtual_len: Option<u64>) -> Result<Self> {
        let metadata = base.metadata()?;
        let base_len = metadata.len();
        ensure!(
            metadata.is_file() && (512..=MAX_DISK).contains(&base_len) && base_len % 512 == 0,
            "invalid RAW disk size"
        );
        let len = match (virtual_len, &overlay) {
            (Some(len), _) => len,
            (None, Some(overlay)) => overlay.metadata()?.len(),
            (None, None) => base_len,
        };
        ensure!(
            (base_len..=MAX_DISK).contains(&len) && len % 512 == 0,
            "invalid overlay size"
        );
        Ok(Self {
            serial: *b"remu-virtio-disk\0\0\0\0",
            base: Some(base),
            base_len,
            parent: None,
            rbd: None,
            overlay,
            persistent_map: None,
            shared_snapshot_base: false,
            len,
            allocated: BTreeSet::new(),
            can_discard: false,
            tracking: false,
            dirty: BTreeSet::new(),
        })
    }

    pub fn read(&self, offset: u64, data: &mut [u8]) -> io::Result<()> {
        self.check(offset, data.len())?;
        if let Some(image) = &self.rbd {
            return image.read(offset, data);
        }
        let base = self.base.as_ref().expect("RAW disk has a file");
        if self.overlay.is_none() {
            return base.read_exact_at(data, offset);
        }
        let mut position = offset;
        let mut rest = data;
        while !rest.is_empty() {
            let page = position / BLOCK as u64;
            let size = (BLOCK - position as usize % BLOCK).min(rest.len());
            if let Some(file) = self.overlay.as_ref().filter(|_| self.has_page(page)) {
                file.read_exact_at(&mut rest[..size], position)?;
            } else {
                self.read_base(base, position, &mut rest[..size])?;
            }
            position += size as u64;
            rest = &mut rest[size..];
        }
        Ok(())
    }

    pub(crate) fn serial(&self) -> &[u8; 20] { &self.serial }

    pub(crate) fn set_serial(&mut self, serial: [u8; 20]) { self.serial = serial; }

    pub(crate) fn detach(&mut self) -> io::Result<()> {
        self.flush()?;
        if let Some(image) = self.rbd.as_mut() { image.release_lock()?; }
        Ok(())
    }

    fn read_base(&self, base: &File, offset: u64, data: &mut [u8]) -> io::Result<()> {
        if let Some(parent) = &self.parent {
            let count = parent.len.saturating_sub(offset).min(data.len() as u64) as usize;
            if count != 0 {
                parent.read(offset, &mut data[..count])?;
            }
            data[count..].fill(0);
            return Ok(());
        }
        let count = self.base_len.saturating_sub(offset).min(data.len() as u64) as usize;
        if count != 0 {
            base.read_exact_at(&mut data[..count], offset)?;
        }
        data[count..].fill(0);
        Ok(())
    }

    pub fn write(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.check(offset, data.len())?;
        if data.is_empty() {
            return Ok(());
        }
        self.mark_dirty(offset, data.len());
        if let Some(image) = &self.rbd {
            return image.write(offset, data);
        }
        let base = self.base.as_ref().expect("RAW disk has a file");
        if let Some(overlay) = &self.overlay {
            let mut position = offset;
            let mut rest = data;
            let mut buffer = [0; BLOCK];
            while !rest.is_empty() {
                let page = position / BLOCK as u64;
                if self.tracking {
                    self.dirty.insert(page);
                }
                let page_start = page * BLOCK as u64;
                let start = (position - page_start) as usize;
                let size = (BLOCK - start).min(rest.len());
                if !self.has_page(page) {
                    let count = ((self.len - page_start) as usize).min(BLOCK);
                    self.read_base(base, page_start, &mut buffer[..count])?;
                    buffer[start..start + size].copy_from_slice(&rest[..size]);
                    overlay.write_all_at(&buffer[..count], page_start)?;
                    if let Some(map) = &mut self.persistent_map {
                        map.allocate(page);
                    } else {
                        self.allocated.insert(page);
                    }
                } else {
                    overlay.write_all_at(&rest[..size], position)?;
                }
                rest = &rest[size..];
                position += size as u64;
            }
            return Ok(());
        }
        base.write_all_at(data, offset)
    }

    pub(crate) fn supports_discard(&self) -> bool {
        self.can_discard
    }

    pub(crate) fn discard(&mut self, offset: u64, len: usize) -> io::Result<()> {
        if !self.supports_discard() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        self.check(offset, len)?;
        if len == 0 {
            return Ok(());
        }
        if self.tracking {
            // Record data that could change, including on a partial failure.
            self.mark_discard_dirty(offset, offset + len as u64);
        }
        punch_hole(self.base.as_ref().unwrap(), offset, len)
    }

    fn mark_discard_dirty(&mut self, mut offset: u64, end: u64) {
        let fd = self.base.as_ref().unwrap().as_raw_fd();
        while offset < end {
            let data = unsafe { libc::lseek(fd, offset as i64, libc::SEEK_DATA) };
            if data >= end as i64
                || data < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ENXIO)
            {
                return;
            }
            if data >= offset as i64 {
                let hole = unsafe { libc::lseek(fd, data, libc::SEEK_HOLE) };
                if hole > data {
                    offset = (hole as u64).min(end);
                    self.mark_dirty(data as u64, (offset - data as u64) as usize);
                    continue;
                }
            }
            // A filesystem may support hole punching without reporting extents.
            self.mark_dirty(offset, (end - offset) as usize);
            break;
        }
    }

    pub(crate) fn set_tracking(&mut self, tracking: bool) {
        self.tracking = tracking;
        self.dirty.clear();
    }

    fn mark_dirty(&mut self, offset: u64, len: usize) {
        if self.tracking && len != 0 {
            self.dirty
                .extend(offset / BLOCK as u64..=(offset + len as u64 - 1) / BLOCK as u64);
        }
    }

    pub(crate) fn guest_io(
        &mut self,
        memory: &mut Memory,
        offset: u64,
        ranges: impl ExactSizeIterator<Item = (u64, usize)> + Clone,
        read: bool,
        scratch: &mut Vec<u8>,
    ) -> io::Result<usize> {
        let len: usize = ranges.clone().map(|(_, len)| len).sum();
        self.check(offset, len)?;
        if self.overlay.is_none() && self.rbd.is_none() {
            if !read {
                // A short write can leave changes before returning an error.
                self.mark_dirty(offset, len);
            }
            return memory.file_io(self.base.as_ref().unwrap(), offset, ranges, read);
        }

        if self.rbd.is_some() {
            if read {
                // librbd writes directly into the checked guest pages. Keep
                // this device lock until the asynchronous read has completed.
                let mut vectors = [libc::iovec {
                    iov_base: std::ptr::null_mut(),
                    iov_len: 0,
                }; BLOCK_SEGMENTS];
                let count = memory.io_vectors(ranges, true, &mut vectors)?;
                // io_vectors checked every guest range; the device lock keeps
                // the RAM mapping and the stack vectors alive until completion.
                unsafe {
                    self.rbd
                        .as_ref()
                        .unwrap()
                        .readv(offset, &vectors[..count])?
                };
                return Ok(len);
            }
            // Collect write descriptors into one librbd request instead of
            // serializing a separate remote write for each guest page.
            if !ranges
                .clone()
                .all(|(address, count)| memory.offset(address, count).is_some())
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "disk buffer outside guest RAM",
                ));
            }
            scratch.resize(len, 0);
            let mut position = 0;
            for (address, count) in ranges {
                memory.read(address, &mut scratch[position..position + count]);
                position += count;
            }
            self.write(offset, &scratch[..len])?;
            return Ok(len);
        }

        let mut transferred = 0;
        for (address, count) in ranges {
            scratch.resize(count, 0);
            let position = offset + transferred as u64;
            let done = if read {
                self.read(position, scratch).is_ok() && memory.write(address, scratch)
            } else {
                memory.read(address, scratch) && self.write(position, scratch).is_ok()
            };
            if !done {
                break;
            }
            transferred += count;
        }
        Ok(transferred)
    }

    pub fn flush(&self) -> io::Result<()> {
        if let Some(image) = &self.rbd {
            return image.flush();
        }
        self.overlay
            .as_ref()
            .or(self.base.as_ref())
            .unwrap()
            .sync_data()?;
        if let Some(map) = &self.persistent_map {
            map.flush()?;
        }
        Ok(())
    }

    fn has_page(&self, page: u64) -> bool {
        self.persistent_map
            .as_ref()
            .map_or_else(|| self.allocated.contains(&page), |map| map.contains(page))
    }

    fn check(&self, offset: u64, len: usize) -> io::Result<()> {
        if offset > self.len || len as u64 > self.len - offset {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "disk access outside image",
            ));
        }
        Ok(())
    }

    pub fn full_image(&self, out: &File) -> Result<()> {
        ensure!(self.rbd.is_none(), "RBD snapshots are not supported");
        self.write_image(out)?;
        out.sync_all()?;
        Ok(())
    }

    fn write_image(&self, out: &File) -> Result<()> {
        if let Some(parent) = &self.parent {
            parent.write_image(out)?;
        } else {
            sparse_copy(self.base.as_ref().unwrap(), out)?;
        }
        out.set_len(self.len)?;
        let mut data = [0; BLOCK];
        let pages: Box<dyn Iterator<Item = u64> + '_> = match &self.persistent_map {
            Some(map) => Box::new(map.pages()),
            None => Box::new(self.allocated.iter().copied()),
        };
        for page in pages {
            let offset = page * BLOCK as u64;
            let len = BLOCK.min((self.len - offset) as usize);
            self.read(offset, &mut data[..len])?;
            out.write_all_at(&data[..len], offset)?;
        }
        Ok(())
    }

    pub fn delta(&self, out: File) -> Result<u64> {
        write_delta(out, self.len, &self.dirty, |offset, data| {
            Ok(self.read(offset, data)?)
        })
    }
}

fn punch_hole(file: &File, offset: u64, len: usize) -> io::Result<()> {
    let result = unsafe {
        libc::fallocate(
            file.as_raw_fd(),
            libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
            offset as libc::off_t,
            len as libc::off_t,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod template_tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    #[test]
    fn restore_raw_disk_commits_only_after_preparation() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("vm.raw");
        std::fs::write(&path, [0x11; BLOCK])?;
        let image = tempfile::tempfile()?;
        image.set_len(BLOCK as u64)?;
        image.write_all_at(b"saved", 0)?;
        let (pending, disk) = RestoreDisk::prepare(directory.path(), &path, &image)?;
        drop(disk);
        drop(pending);
        assert_eq!(std::fs::read(&path)?, [0x11; BLOCK]);
        let (pending, mut disk) = RestoreDisk::prepare(directory.path(), &path, &image)?;
        pending.commit()?;
        assert_eq!(&std::fs::read(&path)?[..5], b"saved");
        assert!(Disk::open(&path, 0).is_err());
        disk.write(0, b"after")?;
        disk.flush()?;
        drop(disk);
        assert_eq!(&std::fs::read(&path)?[..5], b"after");
        Ok(())
    }

    #[test]
    fn allocated_bytes_tracks_sparse_raw_blocks() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("sparse.raw");
        create(&path, 1)?;
        let mut disk = Disk::open(&path, 0)?;
        let before = disk.allocated_bytes()?.unwrap();
        assert!(before < disk.len);
        disk.write(0, &[1; BLOCK])?;
        assert!(disk.allocated_bytes()?.unwrap() >= before + BLOCK as u64);
        Ok(())
    }

    #[test]
    fn private_disk_uses_template_filesystem_without_modifying_base() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("template.raw");
        let base = File::create(&path)?;
        base.set_len(BLOCK as u64)?;
        base.write_all_at(b"BASE", 0)?;
        base.set_permissions(std::fs::Permissions::from_mode(0o400))?;
        drop(base);

        let mut disk = Disk::open_private(&path)?;
        assert_eq!(
            disk.overlay.as_ref().unwrap().metadata()?.dev(),
            std::fs::metadata(&path)?.dev()
        );
        disk.write(0, b"EDIT")?;
        let mut result = [0; 4];
        disk.read(0, &mut result)?;
        assert_eq!(&result, b"EDIT");
        File::open(&path)?.read_exact_at(&mut result, 0)?;
        assert_eq!(&result, b"BASE");
        Ok(())
    }

    #[test]
    fn service_snapshot_disks_share_the_base_without_counting_it_per_replica() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let base = tempfile::tempfile_in(directory.path())?;
        base.set_len((2 * BLOCK) as u64)?;
        base.write_all_at(&[7; BLOCK], 0)?;
        let mut first = Disk::private_in(base.try_clone()?, directory.path())?;
        let second = Disk::private_in(base.try_clone()?, directory.path())?;
        assert_eq!(first.allocated_bytes()?, Some(0));
        assert_eq!(second.allocated_bytes()?, Some(0));
        first.write(0, &[9])?;
        let mut value = [0];
        second.read(0, &mut value)?;
        assert_eq!(value, [7]);
        base.read_exact_at(&mut value, 0)?;
        assert_eq!(value, [7]);
        assert!(first.allocated_bytes()?.unwrap() >= BLOCK as u64);
        assert_eq!(second.allocated_bytes()?, Some(0));
        Ok(())
    }
}

pub fn sparse_copy(src: &File, dest: &File) -> Result<()> {
    let len = src.metadata()?.len();
    dest.set_len(len)?;
    // FICLONE copies data with filesystem-level copy-on-write when available.
    if unsafe { libc::ioctl(dest.as_raw_fd(), 0x4004_9409, src.as_raw_fd()) } == 0 {
        return Ok(());
    }
    sparse_copy_range(src, dest, 0..len)
}

pub(crate) fn nonzero_ranges(data: &[u8]) -> impl Iterator<Item = Range<usize>> {
    let nonzero = |block: &[u8]| block.iter().any(|&byte| byte != 0);
    let mut blocks = data.chunks(BLOCK).enumerate().peekable();
    std::iter::from_fn(move || {
        let (first, block) = blocks.find(|(_, block)| nonzero(block))?;
        let start = first * BLOCK;
        let mut end = start + block.len();
        while let Some((_, block)) = blocks.next_if(|(_, block)| nonzero(block)) {
            end += block.len();
        }
        Some(start..end)
    })
}

pub(crate) fn write_sparse(file: &File, data: &[u8], offset: u64) -> io::Result<()> {
    for range in nonzero_ranges(data) {
        let start = offset + range.start as u64;
        file.write_all_at(&data[range], start)?;
    }
    Ok(())
}

// The destination range must read as zero before copying.
fn sparse_copy_range(src: &File, dest: &File, range: Range<u64>) -> Result<()> {
    let mut offset = range.start;
    let len = range.end;
    let mut buffer = vec![0; 1024 * 1024];
    while offset < len {
        let data = unsafe { libc::lseek(src.as_raw_fd(), offset as i64, libc::SEEK_DATA) };
        if data >= len as i64 {
            break;
        }
        let (start, end) = if data < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENXIO) {
                break;
            }
            if err.raw_os_error() != Some(libc::EINVAL) {
                return Err(err.into());
            }
            (offset, len)
        } else {
            let hole = unsafe { libc::lseek(src.as_raw_fd(), data, libc::SEEK_HOLE) };
            if hole < 0 {
                return Err(io::Error::last_os_error().into());
            }
            (data as u64, (hole as u64).min(len))
        };
        offset = start;
        while offset < end {
            let count = buffer.len().min((end - offset) as usize);
            src.read_exact_at(&mut buffer[..count], offset)?;
            write_sparse(dest, &buffer[..count], offset)?;
            offset += count as u64;
        }
    }
    Ok(())
}

pub fn write_delta(
    file: File,
    len: u64,
    pages: &BTreeSet<u64>,
    mut read: impl FnMut(u64, &mut [u8]) -> Result<()>,
) -> Result<u64> {
    let mut writer = BufWriter::new(file);
    let mut data = [0; BLOCK];
    for &page in pages {
        let offset = page
            .checked_mul(BLOCK as u64)
            .context("invalid delta page")?;
        ensure!(offset < len, "delta page outside image");
        let size = BLOCK.min((len - offset) as usize);
        read(offset, &mut data[..size])?;
        writer.write_all(&offset.to_le_bytes())?;
        writer.write_all(&data[..size])?;
    }
    writer.flush()?;
    writer.get_ref().sync_all()?;
    Ok(writer.get_ref().metadata()?.len())
}

pub fn apply_delta(delta: File, dest: &File) -> Result<()> {
    let len = dest.metadata()?.len();
    let mut remaining = delta.metadata()?.len();
    let mut reader = BufReader::new(delta);
    let mut previous = None;
    let mut data = [0; BLOCK];
    while remaining != 0 {
        let mut header = [0; 8];
        reader.read_exact(&mut header)?;
        let offset = u64::from_le_bytes(header);
        ensure!(
            offset < len
                && offset % BLOCK as u64 == 0
                && previous.is_none_or(|value| offset > value),
            "invalid snapshot delta offset"
        );
        let size = BLOCK.min((len - offset) as usize);
        reader.read_exact(&mut data[..size])?;
        dest.write_all_at(&data[..size], offset)?;
        remaining = remaining
            .checked_sub(size as u64 + 8)
            .context("truncated snapshot delta")?;
        previous = Some(offset);
    }
    Ok(())
}
