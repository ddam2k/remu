use super::{
    AUTOSTART_PATH, CONFIG_PATH, ROOT_LABEL,
    image::Partition,
    registry::{Layer, OCI_ZSTD},
};
use anyhow::{Context, Result, ensure};
use flate2::read::MultiGzDecoder;
use fs_ext4::{Error, Filesystem, block_io::BlockDevice};
use oci_client::manifest::{IMAGE_LAYER_GZIP_MEDIA_TYPE, IMAGE_LAYER_MEDIA_TYPE};
use std::{
    collections::VecDeque,
    fs::File,
    io::{self, Read},
    sync::Arc,
    time::Instant,
};
use tar::{Archive, Entry};

const ROOT: u32 = 2;
const RESERVED: &[u8] = b".remu-container";
const WHITEOUT: &[u8] = b".wh.";
const OPAQUE: &[u8] = b".wh..wh..opq";
const MAX_DEPTH: usize = 256;
const MAX_ENTRIES: usize = 1_000_000;

fn archive(layer: &Layer, limit: u64) -> Result<Archive<io::Take<Box<dyn Read>>>> {
    let file = File::open(&layer.path)?;
    let reader: Box<dyn Read> = match layer.media_type {
        IMAGE_LAYER_MEDIA_TYPE => Box::new(file),
        IMAGE_LAYER_GZIP_MEDIA_TYPE => Box::new(MultiGzDecoder::new(file)),
        OCI_ZSTD => {
            let mut decoder = zstd::stream::read::Decoder::new(file)?;
            decoder.window_log_max(27)?;
            Box::new(decoder)
        }
        _ => anyhow::bail!("unsupported OCI layer"),
    };
    Ok(Archive::new(reader.take(limit + 1)))
}

fn components(path: &[u8]) -> Result<Vec<&[u8]>> {
    ensure!(
        !path.starts_with(b"/") && !path.contains(&0) && path.len() <= 4096,
        "invalid OCI path"
    );
    let parts: Vec<_> = path
        .split(|&b| b == b'/')
        .filter(|part| !part.is_empty() && *part != b".")
        .collect();
    ensure!(
        parts.len() <= MAX_DEPTH
            && parts.iter().all(|p| *p != b".." && p.len() <= 255)
            && parts.first().is_none_or(|p| *p != RESERVED),
        "invalid or reserved OCI path"
    );
    Ok(parts)
}

fn lookup(fs: &Filesystem, parent: u32, name: &[u8]) -> Result<Option<u32>> {
    match fs.lookup_at(parent, name) {
        Ok(ino) => Ok(Some(ino)),
        Err(Error::NotFound) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

// Resolve links in the disk's inode tree, including absolute links relative to
// the guest root. No archive name or symlink target is opened by the host.
fn directory(fs: &Filesystem, parts: &[&[u8]], create: bool) -> Result<Option<u32>> {
    let mut pending: VecDeque<Vec<u8>> = parts.iter().map(|part| part.to_vec()).collect();
    let mut stack = vec![ROOT];
    let mut links = 0;
    while let Some(name) = pending.pop_front() {
        if name.is_empty() || name == b"." {
            continue;
        }
        if name == b".." {
            ensure!(stack.len() > 1, "OCI link escapes root");
            stack.pop();
            continue;
        }
        let parent = *stack.last().unwrap();
        ensure!(
            parent != ROOT || name != RESERVED,
            "OCI link targets a reserved path"
        );
        let ino = match lookup(fs, parent, &name)? {
            Some(ino) => ino,
            None if create => fs.apply_mkdir_at(parent, &name, 0o755)?,
            None => return Ok(None),
        };
        let inode = fs.stat_ino(ino)?;
        if inode.is_symlink() {
            links += 1;
            ensure!(links <= 40, "too many OCI symbolic links");
            let target = fs.read_link_ino(ino)?;
            if target.starts_with(b"/") {
                stack.truncate(1);
            }
            for part in target.rsplit(|b| *b == b'/') {
                pending.push_front(part.to_vec());
            }
        } else {
            ensure!(inode.is_dir(), "OCI parent is not a directory");
            stack.push(ino);
            ensure!(stack.len() <= MAX_DEPTH, "OCI directory tree too deep");
        }
    }
    Ok(stack.last().copied())
}

fn clear(fs: &Filesystem, dir: u32, depth: usize) -> Result<()> {
    ensure!(depth <= MAX_DEPTH, "OCI directory tree too deep");
    for entry in fs.read_dir_ino(dir)? {
        if entry.name != b"." && entry.name != b".." {
            remove(fs, dir, &entry.name, entry.inode, depth + 1)?;
        }
    }
    Ok(())
}

fn remove(fs: &Filesystem, dir: u32, name: &[u8], ino: u32, depth: usize) -> Result<()> {
    if fs.stat_ino(ino)?.is_dir() {
        clear(fs, ino, depth)?;
        fs.apply_rmdir_at(dir, name)?;
    } else {
        fs.apply_unlink_at(dir, name)?;
    }
    Ok(())
}

fn whiteout(fs: &Filesystem, parents: &[&[u8]], name: &[u8]) -> Result<()> {
    let Some(dir) = directory(fs, parents, false)? else {
        return Ok(());
    };
    if name == OPAQUE {
        return clear(fs, dir, 0);
    }
    let target = name.strip_prefix(WHITEOUT).unwrap();
    ensure!(
        !target.is_empty() && target != b"." && target != b"..",
        "invalid OCI whiteout"
    );
    if let Some(ino) = lookup(fs, dir, target)? {
        remove(fs, dir, target, ino, 0)?;
    }
    Ok(())
}

fn write_file(
    fs: &Filesystem,
    ino: u32,
    input: &mut dyn Read,
    size: u64,
    deadline: Instant,
) -> Result<()> {
    let mut buffer = vec![0; size.min(1 << 20) as usize];
    let mut offset = 0;
    while offset < size {
        ensure!(Instant::now() < deadline, "container disk build timed out");
        let len = (size - offset).min(buffer.len() as u64) as usize;
        input.read_exact(&mut buffer[..len])?;
        ensure!(
            fs.apply_pwrite_ino(ino, offset, &buffer[..len])? == offset + len as u64,
            "short ext4 write"
        );
        offset += len as u64;
    }
    Ok(())
}

fn apply_entry<R: Read>(
    fs: &Filesystem,
    entry: &mut Entry<'_, R>,
    deadline: Instant,
) -> Result<()> {
    let path = entry.path_bytes().into_owned();
    let parts = components(&path)?;
    let header = entry.header();
    let kind = header.entry_type();
    let mode = (header.mode()? & 0o7777) as u16;
    let uid = u32::try_from(header.uid()?)?;
    let gid = u32::try_from(header.gid()?)?;
    let time = i64::try_from(header.mtime()?)?;
    let ino = if let Some((&name, parents)) = parts.split_last() {
        if name.starts_with(WHITEOUT) {
            return Ok(());
        }
        let dir = directory(fs, parents, true)?.context("missing OCI directory")?;
        let target = if kind.is_hard_link() {
            let target = entry
                .link_name_bytes()
                .context("missing hard link target")?;
            let target = components(&target)?;
            let (&file, parents) = target.split_last().context("invalid hard link target")?;
            let source = directory(fs, parents, false)?.context("missing hard link directory")?;
            Some(lookup(fs, source, file)?.context("missing hard link target")?)
        } else {
            None
        };
        let mut existing = lookup(fs, dir, name)?;
        if let Some(ino) = existing
            && !(kind.is_dir() && fs.stat_ino(ino)?.is_dir())
        {
            ensure!(target != Some(ino), "self-referential OCI hard link");
            remove(fs, dir, name, ino, 0)?;
            existing = None;
        }
        if let Some(target) = target {
            fs.apply_link_at(target, dir, name)?;
            return Ok(());
        } else if kind.is_dir() {
            match existing {
                Some(ino) => ino,
                None => fs.apply_mkdir_at(dir, name, mode)?,
            }
        } else if kind.is_file() || kind.is_gnu_sparse() || kind.is_contiguous() {
            let ino = fs.apply_create_at(dir, name, mode)?;
            let size = entry.size();
            write_file(fs, ino, entry, size, deadline)?;
            ino
        } else if kind.is_symlink() {
            let target = entry
                .link_name_bytes()
                .context("missing symbolic link target")?;
            fs.apply_symlink_at(dir, name, &target)?
        } else if kind.is_fifo() {
            fs.apply_mknod_at(dir, name, 0o010000 | mode, 0, 0)?
        } else if kind.is_block_special() || kind.is_character_special() {
            let ty = if kind.is_block_special() {
                0o060000
            } else {
                0o020000
            };
            fs.apply_mknod_at(
                dir,
                name,
                ty | mode,
                header.device_major()?.context("missing device major")?,
                header.device_minor()?.context("missing device minor")?,
            )?
        } else {
            anyhow::bail!("unsupported OCI layer entry type");
        }
    } else {
        ensure!(kind.is_dir(), "invalid OCI root entry");
        ROOT
    };
    fs.apply_chown_ino(ino, uid, gid)?;
    if !kind.is_symlink() {
        fs.apply_chmod_ino(ino, mode)?;
    }
    if let Some(extensions) = entry.pax_extensions()? {
        for extension in extensions {
            let extension = extension?;
            if let Some(key) = extension.key_bytes().strip_prefix(b"SCHILY.xattr.") {
                let name = std::str::from_utf8(key)?;
                let path = std::str::from_utf8(&path)?;
                fs.apply_setxattr(path, name, extension.value_bytes())?;
            }
        }
    }
    fs.apply_utimens_ino(ino, time, 0, time, 0)?;
    Ok(())
}

pub(super) fn install(
    root: Partition,
    layers: &[Layer],
    config: &[u8],
    startup: &[u8],
    deadline: Instant,
) -> Result<()> {
    let size = root.size_bytes() / 4096 * 4096;
    let root = Arc::new(root);
    fs_ext4::mkfs::format_filesystem(&*root, Some(ROOT_LABEL), None, size, 4096)?;
    let fs = Filesystem::mount(root)?;
    fs.apply_rmdir_at(ROOT, b"lost+found")?;
    let mut count = 0;
    for layer in layers {
        // A later layer can replace files and reuse the blocks they occupied.
        let mut remaining = size;
        // Whiteouts only remove entries from lower layers, regardless of archive order.
        let mut archive = archive(layer, size + (128 << 20))?;
        for entry in archive.entries()? {
            let entry = entry?;
            count += 1;
            ensure!(
                count <= MAX_ENTRIES && Instant::now() < deadline,
                "OCI layer limit exceeded"
            );
            let path = entry.path_bytes();
            let parts = components(&path)?;
            if let Some((&name, parents)) = parts.split_last()
                && name.starts_with(WHITEOUT)
            {
                whiteout(&fs, parents, name)?;
            }
            if entry.header().entry_type().is_file() || entry.header().entry_type().is_gnu_sparse()
            {
                remaining = remaining
                    .checked_sub(entry.size())
                    .context("OCI image exceeds the root disk size")?;
            }
        }
        ensure!(
            archive.into_inner().limit() > 0,
            "OCI layer exceeds disk size"
        );
        for entry in self::archive(layer, size + (128 << 20))?.entries()? {
            apply_entry(&fs, &mut entry?, deadline)?;
        }
    }
    for name in [b"dev".as_slice(), b"proc", b"sys", b"run", b"etc"] {
        if let Some(ino) = lookup(&fs, ROOT, name)? {
            ensure!(fs.stat_ino(ino)?.is_dir(), "invalid OCI runtime directory");
        } else {
            fs.apply_mkdir_at(ROOT, name, 0o755)?;
        }
    }
    fs.apply_mkdir_at(ROOT, RESERVED, 0o700)?;
    for (path, contents) in [(CONFIG_PATH, config), (AUTOSTART_PATH, startup)] {
        let ino = fs.apply_create(path, 0o600)?;
        write_file(
            &fs,
            ino,
            &mut &contents[..],
            contents.len() as u64,
            deadline,
        )?;
    }
    fs.finish()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::container::image;
    use std::time::Duration;
    use tar::{Builder, EntryType, Header};

    fn layer(
        folder: &std::path::Path,
        name: &str,
        entries: &[(&str, EntryType, &str)],
    ) -> Result<Layer> {
        let path = folder.join(name);
        let mut archive = Builder::new(File::create(&path)?);
        for &(file, kind, data) in entries {
            let mut header = Header::new_gnu();
            header.set_entry_type(kind);
            header.set_mode(0o755);
            header.set_uid(1000);
            header.set_gid(1000);
            header.set_mtime(1);
            if kind.is_symlink() || kind.is_hard_link() {
                header.set_size(0);
                archive.append_link(&mut header, file, data)?;
            } else {
                header.set_size(data.len() as u64);
                header.set_cksum();
                archive.append_data(&mut header, file, data.as_bytes())?;
            }
        }
        archive.finish()?;
        Ok(Layer {
            path,
            media_type: IMAGE_LAYER_MEDIA_TYPE,
        })
    }

    #[test]
    fn applies_whiteouts_and_guest_links_in_layer_order() -> Result<()> {
        let work = tempfile::tempdir()?;
        let layers = [
            layer(
                work.path(),
                "lower",
                &[
                    ("dir/old", EntryType::Regular, "old"),
                    ("remove", EntryType::Regular, "old"),
                    ("alias", EntryType::Symlink, "/dir"),
                ],
            )?,
            layer(
                work.path(),
                "upper",
                &[
                    ("alias/keep", EntryType::Regular, "new"),
                    ("copy", EntryType::Link, "dir/keep"),
                    ("dir/.wh..wh..opq", EntryType::Regular, ""),
                    (".wh.remove", EntryType::Regular, ""),
                ],
            )?,
        ];
        let base = image::test_disk()?;
        let disk = tempfile::tempfile()?;
        let partition = image::prepare(&base, &disk, 64 << 20)?;
        install(
            partition,
            &layers,
            b"config",
            b"{}",
            Instant::now() + Duration::from_secs(30),
        )?;
        let fs = Filesystem::mount(Arc::new(image::test_root(&disk)?))?;
        let dir = fs.lookup_at(ROOT, b"dir")?;
        assert_eq!(lookup(&fs, dir, b"old")?, None);
        assert_eq!(lookup(&fs, ROOT, b"remove")?, None);
        let file = fs.lookup_at(dir, b"keep")?;
        assert_eq!(fs.lookup_at(ROOT, b"copy")?, file);
        let mut contents = [0; 3];
        assert_eq!(fs.read_ino(file, 0, &mut contents)?, 3);
        assert_eq!(&contents, b"new");
        let reserved = fs.lookup_at(ROOT, RESERVED)?;
        assert!(fs.lookup_at(reserved, b"autostart.json").is_ok());
        Ok(())
    }

    #[test]
    fn rejects_paths_outside_the_guest_and_reserved_metadata() {
        for path in ["../host", "/etc", "dir/../host", "./.remu-container/config"] {
            assert!(components(path.as_bytes()).is_err());
        }
    }
}
