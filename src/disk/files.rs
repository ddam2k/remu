//! Offline access to a single managed disk. All guest paths are resolved by
//! inode, never as paths in the host filesystem.
use super::Disk;
use anyhow::{Context, Result, bail, ensure};
use atlas_fs_core::{
    error::{Error, IoContext, Result as FsResult},
    fs::{DirBatch, DirProgress, FileSystem, NewTimes, NodeId, NodeKind, Stream, Timestamp},
    io::block::{BlockSource, BlockTarget, WritableSlice, check_range},
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    fs::OpenOptions,
    io::Read,
    ops::ControlFlow,
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::Path,
    sync::{Arc, Mutex},
    time::SystemTime,
};

pub(crate) fn open_raw(volumes: &Path, path: &Path, writable: bool) -> Result<Disk> {
    if super::overlay::is_overlay(volumes, path) {
        return if writable {
            super::overlay::open(volumes, path, "", None, "")
        } else {
            super::overlay::open_read_only(volumes, path)
        };
    }
    let file = OpenOptions::new()
        .read(true)
        .write(writable)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let mode = if writable {
        libc::LOCK_EX
    } else {
        libc::LOCK_SH
    };
    ensure!(
        unsafe { libc::flock(file.as_raw_fd(), mode | libc::LOCK_NB) } == 0,
        "RAW image is in use"
    );
    let disk = Disk::new(file, None, None)?;
    if writable {
        disk.protect_writable_base(volumes)?;
    }
    Ok(disk)
}

pub(crate) struct Device(Mutex<Disk>);

impl BlockSource for Device {
    fn len(&self) -> u64 {
        self.0.lock().unwrap().len
    }
    fn sector_size(&self) -> u32 {
        512
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> FsResult<()> {
        let disk = self.0.lock().unwrap();
        check_range(offset, buf.len(), disk.len)?;
        disk.read(offset, buf).map_err(|e| {
            Error::io(
                IoContext::Read {
                    offset,
                    len: buf.len() as u64,
                },
                e,
            )
        })
    }
}

impl BlockTarget for Device {
    fn write_at(&self, offset: u64, buf: &[u8]) -> FsResult<()> {
        let mut disk = self.0.lock().unwrap();
        check_range(offset, buf.len(), disk.len)?;
        disk.write(offset, buf).map_err(|e| {
            Error::io(
                IoContext::Write {
                    offset,
                    len: buf.len() as u64,
                },
                e,
            )
        })
    }

    fn flush(&self) -> FsResult<()> {
        self.0
            .lock()
            .unwrap()
            .flush()
            .map_err(|e| Error::io(IoContext::Write { offset: 0, len: 0 }, e))
    }
}

#[derive(Clone, Copy, Serialize)]
enum Format {
    #[serde(rename = "ext2/3/4")]
    Ext,
    #[serde(rename = "XFS")]
    Xfs,
    #[serde(rename = "NTFS")]
    Ntfs,
    #[serde(rename = "FAT")]
    Fat,
}

#[derive(Serialize)]
pub(crate) struct Volume {
    pub number: u32,
    #[serde(skip)]
    start: u64,
    size_bytes: u64,
    name: Option<String>,
    format: Option<Format>,
}

impl Device {
    pub fn new(disk: Disk) -> Arc<Self> {
        Arc::new(Self(Mutex::new(disk)))
    }

    // Probe only signatures here. Opening every journal on every request is
    // expensive on RBD and a broken filesystem must not hide its neighbours.
    fn probe(&self, start: u64, size: u64) -> Result<Option<Format>> {
        let mut head = [0; 2048];
        self.read_at(start, &mut head[..size.min(2048) as usize])?;
        Ok(if &head[..4] == b"XFSB" {
            Some(Format::Xfs)
        } else if &head[3..11] == b"NTFS    " {
            Some(Format::Ntfs)
        } else if &head[1080..1082] == b"\x53\xef" {
            Some(Format::Ext)
        } else if &head[54..57] == b"FAT" || &head[82..85] == b"FAT" {
            Some(Format::Fat)
        } else {
            None
        })
    }

    pub fn volumes(&self) -> Result<Vec<Volume>> {
        let Some(mut map) = atlas_partition::read(self)? else {
            return Ok(vec![Volume {
                number: 0,
                start: 0,
                size_bytes: self.len(),
                name: None,
                format: self.probe(0, self.len())?,
            }]);
        };
        ensure!(
            map.damage.is_empty() && map.partitions.len() <= 128,
            "invalid partition table"
        );
        map.partitions.sort_by_key(|part| part.start);
        let mut end = 512;
        let mut volumes = Vec::new();
        for part in map.partitions {
            ensure!(
                !part.truncated && part.start >= end,
                "overlapping or truncated partition"
            );
            end = part
                .start
                .checked_add(part.len)
                .context("invalid partition size")?;
            ensure!(end <= self.len(), "partition outside disk");
            volumes.push(Volume {
                number: part.number,
                start: part.start,
                size_bytes: part.len,
                name: part.name,
                format: self.probe(part.start, part.len)?,
            });
        }
        Ok(volumes)
    }

    pub fn open(self: Arc<Self>, number: u32, write: bool) -> Result<Box<dyn FileSystem>> {
        let part = self
            .volumes()?
            .into_iter()
            .find(|p| p.number == number)
            .context("volume not found")?;
        let format = part.format.context("unsupported or unformatted volume")?;
        let target = Arc::new(WritableSlice::new(self, part.start, part.size_bytes)?);
        Ok(match (format, write) {
            (Format::Ext, false) => Box::new(atlas_ext::mount(target)?),
            (Format::Ext, true) => Box::new(atlas_ext::mount_writable(target, Default::default())?),
            (Format::Xfs, false) => Box::new(atlas_xfs::mount(target)?),
            (Format::Xfs, true) => Box::new(atlas_xfs::mount_writable(target, Default::default())?),
            (Format::Fat, false) => Box::new(atlas_fat::mount(target)?),
            (Format::Fat, true) => Box::new(atlas_fat::write::mount_writable(
                target,
                Default::default(),
            )?),
            (Format::Ntfs, false) => Box::new(atlas_ntfs::mount(target)?),
            (Format::Ntfs, true) => Box::new(atlas_ntfs::write::mount_writable(
                target,
                Default::default(),
            )?),
        })
    }
}

#[derive(Serialize)]
pub(crate) struct Entry {
    name: String,
    directory: bool,
    regular: bool,
    size_bytes: Option<u64>,
    modified_unix: Option<i64>,
    version: Option<String>,
}

pub(crate) fn valid_path(path: &str) -> bool {
    path.is_empty()
        || (path.len() <= 4096
            && path.split('/').all(|s| {
                !matches!(s, "" | "." | "..")
                    && s.len() <= 255
                    && !s.contains(['\\', char::REPLACEMENT_CHARACTER])
                    && !s.chars().any(char::is_control)
            }))
}

fn directory(fs: &dyn FileSystem, path: &str) -> Result<NodeId> {
    let mut dir = fs.root();
    for name in path.split('/').filter(|part| !part.is_empty()) {
        dir = fs.lookup(dir, name)?.context("folder not found")?;
        ensure!(
            fs.metadata(dir)?.kind == NodeKind::Directory,
            "not a directory or is a link"
        );
    }
    Ok(dir)
}

fn version(id: NodeId, size: Option<u64>, modified: Option<Timestamp>) -> String {
    format!(
        "{}-{}-{}",
        id.0,
        size.unwrap_or_default(),
        modified.map_or(0, Timestamp::unix_nanos)
    )
}

pub(crate) fn list(fs: &dyn FileSystem, path: &str) -> Result<Vec<Entry>> {
    let mut stream = fs.read_dir(directory(fs, path)?)?;
    let mut batch = DirBatch::new();
    loop {
        let previous = batch.len();
        let progress = stream.next_batch(&mut batch, 256)?;
        ensure!(
            batch.len() <= 5000,
            "directory contains more than 5000 entries"
        );
        if progress == DirProgress::Done {
            break;
        }
        ensure!(batch.len() > previous, "directory listing made no progress");
    }
    let mut entries = Vec::with_capacity(batch.len());
    for item in batch.iter() {
        let usable = valid_path(item.name) && !item.name.is_empty() && !item.name.contains('/');
        let regular = usable && item.kind == NodeKind::File;
        entries.push(Entry {
            name: item.name.to_owned(),
            directory: usable && item.kind == NodeKind::Directory,
            regular,
            size_bytes: item.size,
            modified_unix: item.modified.map(Timestamp::unix_seconds),
            version: regular.then(|| version(item.node, item.size, item.modified)),
        });
    }
    entries.sort_by(|a, b| {
        b.directory
            .cmp(&a.directory)
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(entries)
}

fn parent<'a>(fs: &dyn FileSystem, path: &'a str) -> Result<(NodeId, &'a str)> {
    let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
    Ok((directory(fs, folder)?, name))
}

fn regular(fs: &dyn FileSystem, dir: NodeId, name: &str) -> Result<atlas_fs_core::fs::Metadata> {
    let node = fs.lookup(dir, name)?.context("file not found")?;
    let info = fs.metadata(node)?;
    ensure!(
        info.kind == NodeKind::File,
        "only regular files are supported"
    );
    Ok(info)
}

pub(crate) const MAX_EDIT: u64 = 512 << 20;

fn checked_file<'a>(
    fs: &dyn FileSystem,
    path: &'a str,
    expected: Option<&str>,
) -> Result<(NodeId, &'a str, atlas_fs_core::fs::Metadata)> {
    let (dir, name) = parent(fs, path)?;
    let info = regular(fs, dir, name)?;
    if let Some(expected) = expected {
        ensure!(
            version(info.node, info.size, info.modified) == expected,
            "file changed; refresh the directory"
        );
    }
    Ok((dir, name, info))
}

// Timestamp resolution can be as coarse as two seconds on FAT. Compare the
// original bytes too, under the same disk lock as the read or overwrite.
fn edit_tag(file: &dyn BlockSource) -> Result<String> {
    ensure!(file.len() <= MAX_EDIT, "file is too large to edit");
    let mut hash = Sha256::new();
    let mut chunk = vec![0; 256 << 10];
    let mut offset = 0;
    while offset < file.len() {
        let n = (file.len() - offset).min(chunk.len() as u64) as usize;
        file.read_bulk(offset, &mut chunk[..n])?;
        hash.update(&chunk[..n]);
        offset += n as u64;
    }
    let hex: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("\"{hex}\""))
}

pub(crate) fn download(
    fs: &dyn FileSystem,
    path: &str,
    expected: Option<&str>,
) -> Result<(Arc<dyn BlockSource>, Option<String>)> {
    let (_, _, info) = checked_file(fs, path, expected)?;
    let file = fs.open(info.node, Stream::Data)?;
    ensure!(file.len() <= super::MAX_DISK, "file is too large");
    let tag = expected.map(|_| edit_tag(file.as_ref())).transpose()?;
    Ok((file, tag))
}

pub(crate) fn overwrite(
    fs: &dyn FileSystem,
    path: &str,
    expected: &str,
    tag: &str,
    data: &mut dyn Read,
    len: u64,
) -> Result<()> {
    ensure!(len <= MAX_EDIT, "file is too large to edit");
    let (_, _, info) = checked_file(fs, path, Some(expected))?;
    let writer = fs.writer().context("read-only volume")?;
    ensure!(
        writer.write_support(info.node).overwrite.is_yes(),
        "file is not editable"
    );
    let file = fs.open(info.node, Stream::Data)?;
    ensure!(
        edit_tag(file.as_ref())? == tag,
        "file changed; refresh the directory"
    );
    drop(file);
    // Use the filesystem's block swap. Removing the original first would
    // lose its permissions and expose partial data on a failed upload.
    writer.overwrite(
        info.node,
        data,
        len,
        &NewTimes {
            created: info.created,
            modified: Some(Timestamp::from_system_time(SystemTime::now())),
        },
        &mut |_| ControlFlow::Continue(()),
    )?;
    Ok(())
}

pub(crate) fn upload(fs: &dyn FileSystem, path: &str, data: &mut dyn Read, len: u64) -> Result<()> {
    let (dir, name) = parent(fs, path)?;
    if fs.lookup(dir, name)?.is_some() {
        bail!("file or folder already exists");
    }
    let writer = fs.writer().context("read-only volume")?;
    writer.check_name(dir, name)?;
    let now = Some(Timestamp::from_system_time(SystemTime::now()));
    writer.create_file(
        dir,
        name,
        data,
        len,
        &NewTimes {
            created: now,
            modified: now,
        },
        &mut |_| ControlFlow::Continue(()),
    )?;
    Ok(())
}

pub(crate) fn delete(fs: &dyn FileSystem, path: &str, expected: &str) -> Result<()> {
    let (dir, name, info) = checked_file(fs, path, Some(expected))?;
    let writer = fs.writer().context("read-only volume")?;
    if writer.write_support(info.node).links.is_yes() {
        writer.remove_name(dir, name)?;
    } else {
        writer.remove(info.node)?;
    }
    Ok(())
}
