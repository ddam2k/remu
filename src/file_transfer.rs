use std::{
    ffi::CStr,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use serde::Serialize;
use virtiofsd::{
    filesystem::{
        Context, Entry, Extensions, FileSystem, FsOptions, OpenOptions, SetattrValid,
        ZeroCopyReader, ZeroCopyWriter,
    },
    passthrough::{CachePolicy, Config, PassthroughFs},
};

pub(crate) const TAG: &str = "remu-transfer";
pub(crate) const MOUNT_PATH: &str = "/mnt/remu-transfer";
pub(crate) const MARKER: &str = ".remu-transfer-attached";

#[derive(Clone, Copy, Default, Serialize)]
pub(crate) struct Status {
    pub requested: bool,
    pub mounted: bool,
}

pub(crate) struct Transfer {
    pub root: PathBuf,
    pub staging: PathBuf,
    state: Mutex<Status>,
    operations: Arc<tokio::sync::RwLock<bool>>,
}

impl Transfer {
    pub fn new(base: &Path, vm: &str) -> io::Result<Arc<Self>> {
        use std::os::unix::fs::DirBuilderExt;
        let parent = base.join("file-transfers").join(vm);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&parent)?;
        let root = parent.join("files");
        let staging = parent.join("uploads");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(&root)?;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&staging)?;
        let transfer = Arc::new(Self {
            root,
            staging,
            state: Mutex::new(Status::default()),
            operations: Arc::new(tokio::sync::RwLock::new(false)),
        });
        Ok(transfer)
    }

    pub fn begin(&self) -> io::Result<tokio::sync::OwnedRwLockReadGuard<bool>> {
        let guard = self.operations.clone().try_read_owned().map_err(|_| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "file transfer deletion in progress",
            )
        })?;
        if *guard {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "file transfer deleted",
            ));
        }
        Ok(guard)
    }

    pub(crate) fn archive_lock(&self) -> io::Result<tokio::sync::OwnedRwLockWriteGuard<bool>> {
        self.operations.clone().try_write_owned().map_err(|_| io::Error::new(io::ErrorKind::WouldBlock, "file transfers are in progress"))
    }

    pub fn remove(&self, base: &Path, vm: &str) -> io::Result<()> {
        let mut removed = self.operations.try_write().map_err(|_| {
            io::Error::new(io::ErrorKind::WouldBlock, "file transfers are in progress")
        })?;
        Self::remove_directory(base, vm)?;
        *removed = true;
        Ok(())
    }

    // The guest is stopped and all browser file operations have finished.
    // Guest chmod may have removed the service's access to nested directories.
    pub fn remove_directory(base: &Path, vm: &str) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        if !crate::cluster::valid_vm_id(vm) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid VM ID"));
        }
        let parent = base.join("file-transfers").join(vm);
        let metadata = match std::fs::symlink_metadata(&parent) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if !metadata.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid transfer directory",
            ));
        }
        let mut directories = vec![parent.clone()];
        while let Some(directory) = directories.pop() {
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
            for entry in std::fs::read_dir(directory)? {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    directories.push(entry.path());
                }
            }
        }
        std::fs::remove_dir_all(parent)
    }

    pub fn status(&self) -> Status {
        *self.state.lock().unwrap()
    }

    pub fn request(&self, attached: bool) -> io::Result<Status> {
        let mut state = self.state.lock().unwrap();
        let marker = self.root.join(MARKER);
        if attached {
            // The guest can read this indicator but cannot change it.
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&marker)
            {
                Ok(file) => file.sync_all()?,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        } else {
            match std::fs::remove_file(marker) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        state.requested = attached;
        Ok(*state)
    }

    pub fn stopped(&self) {
        let _ = self.request(false);
        self.state.lock().unwrap().mounted = false;
    }
}

/// A local, single-VM export. All I/O uses the remud service identity, as
/// with CephFS. Only regular files and directories can be created by the guest.
pub(crate) struct LocalFs {
    fs: PassthroughFs,
    transfer: Arc<Transfer>,
    marker_inode: AtomicU64,
}

impl LocalFs {
    pub fn new(transfer: Arc<Transfer>) -> io::Result<Self> {
        let fs = PassthroughFs::new(Config {
            root_dir: transfer
                .root
                .to_str()
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "invalid local transfer directory",
                    )
                })?
                .to_owned(),
            cache_policy: CachePolicy::Never,
            entry_timeout: Duration::ZERO,
            attr_timeout: Duration::ZERO,
            ..Default::default()
        })?;
        Ok(Self {
            fs,
            transfer,
            marker_inode: AtomicU64::new(0),
        })
    }

    fn ctx(mut ctx: Context) -> Context {
        ctx.uid = 0;
        ctx.gid = 0;
        ctx
    }
    fn marker(&self, inode: u64) -> bool {
        self.marker_inode.load(Ordering::Acquire) == inode
    }
    fn validate_name(name: &CStr) -> io::Result<()> {
        let bytes = name.to_bytes();
        if bytes.is_empty() || bytes == b"." || bytes == b".." || bytes.contains(&b'/') {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        Ok(())
    }
    fn protect_name(parent: u64, name: &CStr) -> io::Result<()> {
        Self::validate_name(name)?;
        if parent == 1 && name.to_bytes().starts_with(b".remu-transfer-") {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        Ok(())
    }
    fn writable(&self, inode: u64) -> io::Result<()> {
        if self.marker(inode) {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        Ok(())
    }
}

impl FileSystem for LocalFs {
    type Inode = u64;
    type Handle = u64;
    type DirIter = <PassthroughFs as FileSystem>::DirIter;

    fn init(&self, capable: FsOptions) -> io::Result<FsOptions> {
        let mut state = self.transfer.state.lock().unwrap();
        if !state.requested {
            return Err(io::Error::from_raw_os_error(libc::ENODEV));
        }
        let options = self.fs.init(capable & !FsOptions::CREATE_SUPP_GROUP)?;
        self.marker_inode.store(0, Ordering::Release);
        state.mounted = true;
        Ok(options)
    }
    fn destroy(&self) {
        self.fs.destroy();
        self.transfer.state.lock().unwrap().mounted = false;
    }
    fn lookup(&self, ctx: Context, parent: u64, name: &CStr) -> io::Result<Entry> {
        Self::validate_name(name)?;
        let entry = self.fs.lookup(Self::ctx(ctx), parent, name)?;
        if !matches!(
            entry.attr.st_mode & libc::S_IFMT,
            libc::S_IFREG | libc::S_IFDIR
        ) {
            self.fs.forget(Self::ctx(ctx), entry.inode, 1);
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        if parent == 1 && name.to_bytes() == MARKER.as_bytes() {
            self.marker_inode.store(entry.inode, Ordering::Release);
        }
        Ok(entry)
    }
    fn forget(&self, ctx: Context, inode: u64, count: u64) {
        self.fs.forget(Self::ctx(ctx), inode, count)
    }
    fn getattr(
        &self,
        ctx: Context,
        inode: u64,
        handle: Option<u64>,
    ) -> io::Result<(libc::stat64, Duration)> {
        self.fs.getattr(Self::ctx(ctx), inode, handle)
    }
    fn setattr(
        &self,
        ctx: Context,
        inode: u64,
        mut attr: libc::stat64,
        handle: Option<u64>,
        mut valid: SetattrValid,
    ) -> io::Result<(libc::stat64, Duration)> {
        self.writable(inode)?;
        if inode == 1 {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        valid.remove(SetattrValid::UID | SetattrValid::GID);
        attr.st_mode &= !0o6000;
        self.fs.setattr(Self::ctx(ctx), inode, attr, handle, valid)
    }
    fn mkdir(
        &self,
        ctx: Context,
        parent: u64,
        name: &CStr,
        mode: u32,
        umask: u32,
        extensions: Extensions,
    ) -> io::Result<Entry> {
        Self::protect_name(parent, name)?;
        self.fs.mkdir(
            Self::ctx(ctx),
            parent,
            name,
            mode & 0o777,
            umask,
            extensions,
        )
    }
    fn unlink(&self, ctx: Context, parent: u64, name: &CStr) -> io::Result<()> {
        Self::protect_name(parent, name)?;
        self.fs.unlink(Self::ctx(ctx), parent, name)
    }
    fn rmdir(&self, ctx: Context, parent: u64, name: &CStr) -> io::Result<()> {
        Self::protect_name(parent, name)?;
        self.fs.rmdir(Self::ctx(ctx), parent, name)
    }
    fn rename(
        &self,
        ctx: Context,
        old: u64,
        name: &CStr,
        new: u64,
        newname: &CStr,
        flags: u32,
    ) -> io::Result<()> {
        Self::protect_name(old, name)?;
        Self::protect_name(new, newname)?;
        self.fs
            .rename(Self::ctx(ctx), old, name, new, newname, flags)
    }
    fn open(
        &self,
        ctx: Context,
        inode: u64,
        kill_priv: bool,
        flags: u32,
    ) -> io::Result<(Option<u64>, OpenOptions)> {
        if flags & (libc::O_ACCMODE | libc::O_TRUNC) as u32 != 0 {
            self.writable(inode)?;
        }
        self.fs.open(Self::ctx(ctx), inode, kill_priv, flags)
    }
    fn create(
        &self,
        ctx: Context,
        parent: u64,
        name: &CStr,
        mode: u32,
        kill_priv: bool,
        flags: u32,
        umask: u32,
        extensions: Extensions,
    ) -> io::Result<(Entry, Option<u64>, OpenOptions)> {
        Self::protect_name(parent, name)?;
        self.fs.create(
            Self::ctx(ctx),
            parent,
            name,
            mode & 0o777,
            kill_priv,
            flags,
            umask,
            extensions,
        )
    }
    fn read<W: io::Write + ZeroCopyWriter>(
        &self,
        ctx: Context,
        inode: u64,
        handle: u64,
        w: W,
        size: u32,
        offset: u64,
        owner: Option<u64>,
        flags: u32,
    ) -> io::Result<usize> {
        self.fs
            .read(Self::ctx(ctx), inode, handle, w, size, offset, owner, flags)
    }
    fn write<R: io::Read + ZeroCopyReader>(
        &self,
        ctx: Context,
        inode: u64,
        handle: u64,
        r: R,
        size: u32,
        offset: u64,
        owner: Option<u64>,
        delayed: bool,
        kill_priv: bool,
        flags: u32,
    ) -> io::Result<usize> {
        self.writable(inode)?;
        self.fs.write(
            Self::ctx(ctx),
            inode,
            handle,
            r,
            size,
            offset,
            owner,
            delayed,
            kill_priv,
            flags,
        )
    }
    fn flush(&self, ctx: Context, inode: u64, handle: u64, owner: u64) -> io::Result<()> {
        self.fs.flush(Self::ctx(ctx), inode, handle, owner)
    }
    fn fsync(&self, ctx: Context, inode: u64, datasync: bool, handle: u64) -> io::Result<()> {
        self.fs.fsync(Self::ctx(ctx), inode, datasync, handle)
    }
    fn release(
        &self,
        ctx: Context,
        inode: u64,
        flags: u32,
        handle: u64,
        flush: bool,
        flock: bool,
        owner: Option<u64>,
    ) -> io::Result<()> {
        self.fs
            .release(Self::ctx(ctx), inode, flags, handle, flush, flock, owner)
    }
    fn statfs(&self, ctx: Context, inode: u64) -> io::Result<libc::statvfs64> {
        self.fs.statfs(Self::ctx(ctx), inode)
    }
    fn opendir(
        &self,
        ctx: Context,
        inode: u64,
        flags: u32,
    ) -> io::Result<(Option<u64>, OpenOptions)> {
        self.fs.opendir(Self::ctx(ctx), inode, flags)
    }
    fn readdir(
        &self,
        ctx: Context,
        inode: u64,
        handle: u64,
        size: u32,
        offset: u64,
    ) -> io::Result<Self::DirIter> {
        self.fs.readdir(Self::ctx(ctx), inode, handle, size, offset)
    }
    fn fsyncdir(&self, ctx: Context, inode: u64, datasync: bool, handle: u64) -> io::Result<()> {
        self.fs.fsyncdir(Self::ctx(ctx), inode, datasync, handle)
    }
    fn releasedir(&self, ctx: Context, inode: u64, flags: u32, handle: u64) -> io::Result<()> {
        self.fs.releasedir(Self::ctx(ctx), inode, flags, handle)
    }
    fn access(&self, ctx: Context, inode: u64, mask: u32) -> io::Result<()> {
        self.fs.access(Self::ctx(ctx), inode, mask)
    }
    fn syncfs(&self, ctx: Context, inode: u64) -> io::Result<()> {
        self.fs.syncfs(Self::ctx(ctx), inode)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_share_names_cannot_escape_the_export() {
        for name in [
            c"",
            c".",
            c"..",
            c"../outside",
            c"/etc/passwd",
            c"nested/file",
        ] {
            assert!(LocalFs::validate_name(name).is_err());
        }
        assert!(LocalFs::validate_name(c"file.txt").is_ok());
        assert!(LocalFs::protect_name(1, c".remu-transfer-attached").is_err());
    }

    #[test]
    fn permanent_delete_removes_only_the_vm_transfer_directory() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let base = tempfile::tempdir().unwrap();
        let vm = "vm-11111111111111111111111111111111";
        let other = Transfer::new(base.path(), "vm-22222222222222222222222222222222").unwrap();
        let transfer = Transfer::new(base.path(), vm).unwrap();
        let private = transfer.root.join("private");
        std::fs::create_dir(&private).unwrap();
        std::fs::write(private.join("data"), b"file").unwrap();
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o000)).unwrap();
        std::fs::write(other.root.join("keep"), b"keep").unwrap();
        symlink(&other.root, transfer.root.join("outside")).unwrap();
        let operation = transfer.begin().unwrap();
        assert_eq!(
            transfer.remove(base.path(), vm).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(operation);
        transfer.remove(base.path(), vm).unwrap();
        assert!(transfer.begin().is_err());
        assert!(!transfer.root.parent().unwrap().exists());
        assert_eq!(std::fs::read(other.root.join("keep")).unwrap(), b"keep");
        Transfer::remove_directory(base.path(), vm).unwrap();
        assert!(Transfer::remove_directory(base.path(), "../").is_err());
    }
}
