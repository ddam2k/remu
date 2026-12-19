//! CephFS inode backend for the in-process VirtIO-fs server.
//! No path is handed to the host VFS: libcephfs is mounted at /vm-shared.

use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    ffi::{CStr, CString, c_char, c_int, c_void},
    io::{self, Read, Write},
    mem, ptr,
    sync::Mutex,
    time::Duration,
};
use virtiofsd::filesystem::{
    Context, DirEntry, DirectoryIterator, Entry, Extensions, FileSystem, FsOptions, GetxattrReply,
    ListxattrReply, OpenOptions, SetattrValid, SetxattrFlags, ZeroCopyReader, ZeroCopyWriter,
};

const STATS: u32 = 0x7ff;
const TIMEOUT: Duration = Duration::ZERO;
const MAX_IO: u32 = 16 * 1024 * 1024;
const MAX_XATTR: u32 = 64 * 1024;
const SERVICE_ID: u32 = 1000;
const SETATTR_MODE: c_int = 1 << 0;
const SETATTR_UID: c_int = 1 << 1;
const SETATTR_GID: c_int = 1 << 2;
const SETATTR_MTIME: c_int = 1 << 3;
const SETATTR_ATIME: c_int = 1 << 4;
const SETATTR_SIZE: c_int = 1 << 5;
static SHARE_MUTATIONS: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy)]
pub(crate) struct SharePermissions {
    pub uid: u32,
    pub gid: u32,
    pub mode: u16,
}

impl Default for SharePermissions {
    fn default() -> Self {
        Self {
            uid: SERVICE_ID,
            gid: SERVICE_ID,
            mode: 0o2770,
        }
    }
}

impl SharePermissions {
    fn valid(self) -> bool {
        self.uid != u32::MAX && self.gid != u32::MAX && self.mode <= 0o7777
    }

    fn matches(self, attr: Statx) -> bool {
        self.uid == attr.uid && self.gid == attr.gid && self.mode == attr.mode & 0o7777
    }
}

#[derive(Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct CreateShare {
    pub name: String,
    pub quota_bytes: Option<u64>,
    uid: u32,
    gid: u32,
    mode: String,
}

impl Default for CreateShare {
    fn default() -> Self {
        let permissions = SharePermissions::default();
        Self {
            name: String::new(),
            quota_bytes: None,
            uid: permissions.uid,
            gid: permissions.gid,
            mode: format!("{:04o}", permissions.mode),
        }
    }
}

impl CreateShare {
    pub fn permissions(&self) -> anyhow::Result<SharePermissions> {
        anyhow::ensure!(CephFs::valid_share(&self.name), "invalid CephFS share name");
        anyhow::ensure!(
            (3..=4).contains(&self.mode.len())
                && self.mode.bytes().all(|digit| matches!(digit, b'0'..=b'7')),
            "CephFS directory mode must be 3 or 4 octal digits"
        );
        let permissions = SharePermissions {
            uid: self.uid,
            gid: self.gid,
            mode: u16::from_str_radix(&self.mode, 8)?,
        };
        anyhow::ensure!(permissions.valid(), "invalid CephFS UID or GID");
        Ok(permissions)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Statx {
    mask: u32,
    blksize: u32,
    nlink: u32,
    uid: u32,
    gid: u32,
    mode: u16,
    ino: u64,
    size: u64,
    blocks: u64,
    dev: u64,
    rdev: u64,
    atime: libc::timespec,
    ctime: libc::timespec,
    mtime: libc::timespec,
    btime: libc::timespec,
    version: u64,
}

#[link(name = "libcephfs.so.2", kind = "dylib", modifiers = "+verbatim")]
unsafe extern "C" {
    fn ceph_create(out: *mut *mut c_void, id: *const c_char) -> c_int;
    fn ceph_conf_read_file(m: *mut c_void, path: *const c_char) -> c_int;
    fn ceph_conf_set(m: *mut c_void, key: *const c_char, value: *const c_char) -> c_int;
    fn ceph_select_filesystem(m: *mut c_void, fs: *const c_char) -> c_int;
    fn ceph_mount(m: *mut c_void, root: *const c_char) -> c_int;
    fn ceph_unmount(m: *mut c_void) -> c_int;
    fn ceph_release(m: *mut c_void) -> c_int;
    fn ceph_userperm_new(uid: u32, gid: u32, n: c_int, gids: *const u32) -> *mut c_void;
    fn ceph_userperm_destroy(p: *mut c_void);
    fn ceph_ll_lookup_root(m: *mut c_void, out: *mut *mut c_void) -> c_int;
    fn ceph_ll_lookup(
        m: *mut c_void,
        parent: *mut c_void,
        name: *const c_char,
        out: *mut *mut c_void,
        st: *mut Statx,
        want: u32,
        flags: u32,
        perm: *mut c_void,
    ) -> c_int;
    fn ceph_ll_forget(m: *mut c_void, inode: *mut c_void, count: c_int) -> c_int;
    fn ceph_ll_getattr(
        m: *mut c_void,
        inode: *mut c_void,
        st: *mut Statx,
        want: u32,
        flags: u32,
        perm: *mut c_void,
    ) -> c_int;
    fn ceph_ll_setattr(
        m: *mut c_void,
        inode: *mut c_void,
        st: *mut Statx,
        mask: c_int,
        perm: *mut c_void,
    ) -> c_int;
    fn ceph_ll_open(
        m: *mut c_void,
        inode: *mut c_void,
        flags: c_int,
        out: *mut *mut c_void,
        perm: *mut c_void,
    ) -> c_int;
    fn ceph_ll_read(
        m: *mut c_void,
        fh: *mut c_void,
        offset: i64,
        len: u64,
        buf: *mut c_char,
    ) -> c_int;
    fn ceph_ll_write(
        m: *mut c_void,
        fh: *mut c_void,
        offset: i64,
        len: u64,
        buf: *const c_char,
    ) -> c_int;
    fn ceph_ll_fsync(m: *mut c_void, fh: *mut c_void, data_only: c_int) -> c_int;
    fn ceph_ll_sync_inode(m: *mut c_void, inode: *mut c_void, data_only: c_int) -> c_int;
    fn ceph_ll_fallocate(
        m: *mut c_void,
        fh: *mut c_void,
        mode: c_int,
        offset: i64,
        length: i64,
    ) -> c_int;
    fn ceph_ll_close(m: *mut c_void, fh: *mut c_void) -> c_int;
    fn ceph_ll_create(
        m: *mut c_void,
        parent: *mut c_void,
        name: *const c_char,
        mode: u32,
        flags: c_int,
        inode: *mut *mut c_void,
        fh: *mut *mut c_void,
        st: *mut Statx,
        want: u32,
        lflags: u32,
        perm: *mut c_void,
    ) -> c_int;
    fn ceph_ll_mknod(
        m: *mut c_void,
        parent: *mut c_void,
        name: *const c_char,
        mode: u32,
        dev: u64,
        inode: *mut *mut c_void,
        st: *mut Statx,
        want: u32,
        flags: u32,
        perm: *mut c_void,
    ) -> c_int;
    fn ceph_ll_mkdir(
        m: *mut c_void,
        parent: *mut c_void,
        name: *const c_char,
        mode: u32,
        inode: *mut *mut c_void,
        st: *mut Statx,
        want: u32,
        flags: u32,
        perm: *mut c_void,
    ) -> c_int;
    fn ceph_ll_unlink(
        m: *mut c_void,
        parent: *mut c_void,
        name: *const c_char,
        perm: *mut c_void,
    ) -> c_int;
    fn ceph_ll_rmdir(
        m: *mut c_void,
        parent: *mut c_void,
        name: *const c_char,
        perm: *mut c_void,
    ) -> c_int;
    fn ceph_ll_rename(
        m: *mut c_void,
        parent: *mut c_void,
        name: *const c_char,
        newparent: *mut c_void,
        newname: *const c_char,
        perm: *mut c_void,
    ) -> c_int;
    fn ceph_ll_link(
        m: *mut c_void,
        inode: *mut c_void,
        parent: *mut c_void,
        name: *const c_char,
        perm: *mut c_void,
    ) -> c_int;
    fn ceph_ll_opendir(
        m: *mut c_void,
        inode: *mut c_void,
        out: *mut *mut c_void,
        perm: *mut c_void,
    ) -> c_int;
    fn ceph_ll_releasedir(m: *mut c_void, dir: *mut c_void) -> c_int;
    fn ceph_readdir(m: *mut c_void, dir: *mut c_void) -> *mut libc::dirent64;
    fn ceph_seekdir(m: *mut c_void, dir: *mut c_void, offset: i64);
    fn ceph_telldir(m: *mut c_void, dir: *mut c_void) -> i64;
    fn ceph_ll_statfs(m: *mut c_void, inode: *mut c_void, st: *mut libc::statvfs64) -> c_int;
    fn ceph_sync_fs(m: *mut c_void) -> c_int;
    fn ceph_ll_readlink(
        m: *mut c_void,
        inode: *mut c_void,
        buf: *mut c_char,
        len: usize,
        perm: *mut c_void,
    ) -> c_int;
    fn ceph_ll_symlink(
        m: *mut c_void,
        parent: *mut c_void,
        name: *const c_char,
        value: *const c_char,
        out: *mut *mut c_void,
        st: *mut Statx,
        want: u32,
        flags: u32,
        perm: *mut c_void,
    ) -> c_int;
    fn ceph_ll_getxattr(
        m: *mut c_void,
        inode: *mut c_void,
        name: *const c_char,
        buf: *mut c_void,
        size: usize,
        perm: *mut c_void,
    ) -> c_int;
    fn ceph_ll_setxattr(
        m: *mut c_void,
        inode: *mut c_void,
        name: *const c_char,
        buf: *const c_void,
        size: usize,
        flags: c_int,
        perm: *mut c_void,
    ) -> c_int;
    fn ceph_ll_listxattr(
        m: *mut c_void,
        inode: *mut c_void,
        buf: *mut c_char,
        size: usize,
        actual: *mut usize,
        perm: *mut c_void,
    ) -> c_int;
    fn ceph_ll_removexattr(
        m: *mut c_void,
        inode: *mut c_void,
        name: *const c_char,
        perm: *mut c_void,
    ) -> c_int;
}

fn ok(rc: c_int) -> io::Result<()> {
    if rc < 0 {
        Err(io::Error::from_raw_os_error(-rc))
    } else {
        Ok(())
    }
}
fn result(rc: c_int) -> io::Result<usize> {
    ok(rc).map(|_| rc as usize)
}
fn missing() -> io::Error {
    io::Error::from_raw_os_error(libc::ESTALE)
}
fn bounded(size: u32, limit: u32) -> io::Result<usize> {
    if size > limit {
        Err(io::Error::from_raw_os_error(libc::E2BIG))
    } else {
        Ok(size as usize)
    }
}
fn valid_name(name: &CStr) -> io::Result<()> {
    let bytes = name.to_bytes();
    if bytes.is_empty() || bytes.contains(&b'/') {
        Err(io::Error::from_raw_os_error(libc::EINVAL))
    } else {
        Ok(())
    }
}

struct Perm(*mut c_void);
impl Perm {
    fn service() -> io::Result<Self> {
        // All VMs share one CephFS export identity. Guest UIDs never become host credentials.
        Self::new(SERVICE_ID, SERVICE_ID)
    }

    fn new(uid: u32, gid: u32) -> io::Result<Self> {
        let p = unsafe { ceph_userperm_new(uid, gid, 0, ptr::null()) };
        if p.is_null() {
            Err(io::Error::other("CephFS UserPerm allocation failed"))
        } else {
            Ok(Self(p))
        }
    }
}
impl Drop for Perm {
    fn drop(&mut self) {
        unsafe { ceph_userperm_destroy(self.0) }
    }
}

struct Inode {
    ptr: *mut c_void,
    refs: u64,
}
struct Handle {
    ptr: *mut c_void,
    inode: u64,
    dir: bool,
    append: bool,
}
struct State {
    mount: *mut c_void,
    inodes: HashMap<u64, Inode>,
    handles: HashMap<u64, Handle>,
    next_handle: u64,
}
unsafe impl Send for State {}

impl State {
    fn inode(&self, id: u64) -> io::Result<*mut c_void> {
        self.inodes.get(&id).map(|v| v.ptr).ok_or_else(missing)
    }
    fn handle(&self, id: u64, inode: u64, dir: bool) -> io::Result<*mut c_void> {
        self.handles
            .get(&id)
            .filter(|h| h.inode == inode && h.dir == dir)
            .map(|h| h.ptr)
            .ok_or_else(missing)
    }
    fn add_inode(&mut self, st: Statx, ptr: *mut c_void) -> Entry {
        self.inodes
            .entry(st.ino)
            .and_modify(|v| v.refs += 1)
            .or_insert(Inode { ptr, refs: 1 });
        Entry {
            inode: st.ino,
            generation: 0,
            attr: stat(st),
            attr_flags: 0,
            attr_timeout: TIMEOUT,
            entry_timeout: TIMEOUT,
        }
    }
    fn add_handle(&mut self, ptr: *mut c_void, inode: u64, dir: bool, append: bool) -> u64 {
        let id = self.next_handle;
        self.next_handle += 1;
        self.handles.insert(
            id,
            Handle {
                ptr,
                inode,
                dir,
                append,
            },
        );
        id
    }
    fn lookup(&mut self, parent: u64, name: &CStr, perm: *mut c_void) -> io::Result<Entry> {
        valid_name(name)?;
        let mut ptr = ptr::null_mut();
        let mut st = Statx::default();
        ok(unsafe {
            ceph_ll_lookup(
                self.mount,
                self.inode(parent)?,
                name.as_ptr(),
                &mut ptr,
                &mut st,
                STATS,
                0,
                perm,
            )
        })?;
        Ok(self.add_inode(st, ptr))
    }
    fn getattr(&self, id: u64, perm: *mut c_void) -> io::Result<libc::stat64> {
        let mut st = Statx::default();
        ok(unsafe { ceph_ll_getattr(self.mount, self.inode(id)?, &mut st, STATS, 0, perm) })?;
        Ok(stat(st))
    }
}

impl Drop for State {
    fn drop(&mut self) {
        for (_, h) in self.handles.drain() {
            unsafe {
                if h.dir {
                    ceph_ll_releasedir(self.mount, h.ptr);
                } else {
                    ceph_ll_close(self.mount, h.ptr);
                }
            }
        }
        for (_, inode) in self.inodes.drain() {
            unsafe {
                ceph_ll_forget(
                    self.mount,
                    inode.ptr,
                    inode.refs.min(c_int::MAX as u64) as c_int,
                );
            }
        }
        unsafe {
            ceph_unmount(self.mount);
            ceph_release(self.mount);
        }
    }
}

fn stat(s: Statx) -> libc::stat64 {
    let mut out: libc::stat64 = unsafe { mem::zeroed() };
    out.st_dev = s.dev;
    out.st_ino = s.ino;
    out.st_mode = s.mode as _;
    out.st_nlink = s.nlink as _;
    out.st_uid = s.uid;
    out.st_gid = s.gid;
    out.st_rdev = s.rdev;
    out.st_size = s.size as _;
    out.st_blksize = s.blksize as _;
    out.st_blocks = s.blocks as _;
    out.st_atime = s.atime.tv_sec;
    out.st_atime_nsec = s.atime.tv_nsec;
    out.st_mtime = s.mtime.tv_sec;
    out.st_mtime_nsec = s.mtime.tv_nsec;
    out.st_ctime = s.ctime.tv_sec;
    out.st_ctime_nsec = s.ctime.tv_nsec;
    out
}

pub struct CephFs {
    state: Mutex<State>,
}
impl CephFs {
    pub fn valid_share(name: &str) -> bool {
        (1..=48).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    }

    pub fn valid_export(export: &str) -> bool {
        export == "remu-share"
            || export
                .strip_prefix("remu-share/")
                .is_some_and(Self::valid_share)
    }
    pub fn available() -> anyhow::Result<()> {
        let _ = Self::identity()?;
        Ok(())
    }
    fn identity() -> anyhow::Result<(&'static str, &'static str)> {
        for (id, key) in [
            (
                "remu_virtiofs_a",
                "/etc/ceph/ceph.client.remu_virtiofs_a.keyring",
            ),
            (
                "remu_virtiofs_b",
                "/etc/ceph/ceph.client.remu_virtiofs_b.keyring",
            ),
        ] {
            if std::fs::metadata(key).is_ok_and(|m| m.is_file()) {
                std::fs::File::open(key)
                    .map_err(|e| anyhow::anyhow!("CephFS keyring {key}: {e}"))?;
                return Ok((id, key));
            }
        }
        anyhow::bail!("CephFS client keyring is missing")
    }
    fn auth_command() -> anyhow::Result<std::process::Command> {
        let identity =
            std::env::var("REMU_CEPHFS_AUTH_ID").unwrap_or_else(|_| "remu_virtiofs_auth".into());
        let keyring = std::env::var("REMU_CEPHFS_AUTH_KEYRING")
            .unwrap_or_else(|_| format!("/etc/ceph/ceph.client.{identity}.keyring"));
        std::fs::File::open(&keyring).context("CephFS provisioning keyring unavailable")?;
        let mut command = std::process::Command::new("ceph");
        command.args([
            "--conf",
            "/etc/ceph/ceph.conf",
            "--name",
            &format!("client.{identity}"),
            "--keyring",
            &keyring,
            "--connect-timeout",
            "10",
        ]);
        Ok(command)
    }

    fn folder_identity(name: &str) -> String {
        format!("remu_folder_{name}")
    }

    fn folder_key(name: &str) -> anyhow::Result<(String, String)> {
        Self::provision_folder_key(name, Self::folder_identity(name), false)
    }

    fn provision_folder_key(
        name: &str,
        id: String,
        quota: bool,
    ) -> anyhow::Result<(String, String)> {
        anyhow::ensure!(Self::valid_share(name), "invalid CephFS shared folder");
        let mut command = Self::auth_command()?;
        command.args(["auth", "get-or-create"]);
        if let Ok(key_type) = std::env::var("REMU_CEPHFS_AUTH_KEY_TYPE") {
            anyhow::ensure!(
                key_type == "aes",
                "unsupported CephFS provisioning key type"
            );
            command.arg("--key-type=aes");
        }
        let output = command
            .args([
                &format!("client.{id}"),
                "mon",
                "allow r fsname=remu-share",
                "mds",
                &format!(
                    "allow {} fsname=remu-share path=/vm-shared/{name}",
                    if quota { "rwp" } else { "rw" }
                ),
                "osd",
                "allow rw tag cephfs data=remu-share",
                "--format",
                "json",
            ])
            .output()
            .context("provision CephFS folder identity")?;
        anyhow::ensure!(
            output.status.success(),
            "CephFS folder credential provisioning failed ({})",
            output.status
        );
        let value: serde_json::Value = serde_json::from_slice(&output.stdout)
            .map_err(|_| anyhow::anyhow!("invalid CephFS credential response"))?;
        let key = value
            .get(0)
            .and_then(|entry| entry["key"].as_str())
            .filter(|key| !key.is_empty())
            .context("CephFS folder credential missing")?;
        Ok((id, key.to_owned()))
    }

    fn revoke_folder(name: &str) -> anyhow::Result<()> {
        let id = Self::folder_identity(name);
        let folder = Self::revoke_identity(&id);
        let quota = Self::revoke_identity(&format!("{id}.quota"));
        folder.and(quota)
    }

    fn revoke_identity(id: &str) -> anyhow::Result<()> {
        let entity = format!("client.{id}");
        let output = Self::auth_command()?
            .args(["auth", "del", &entity])
            .output()
            .context("revoke CephFS folder identity")?;
        anyhow::ensure!(
            output.status.success(),
            "CephFS folder credential revocation failed ({})",
            output.status
        );
        Ok(())
    }

    pub fn connect() -> anyhow::Result<Self> {
        Self::connect_management("remu-share")
    }

    fn connect_management(export: &str) -> anyhow::Result<Self> {
        let (id, keyring) = Self::identity()?;
        Self::mount_export(export, id, "keyring", keyring)
    }

    pub fn connect_share(export: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(Self::valid_export(export), "invalid CephFS shared folder");
        if let Some(name) = export.strip_prefix("remu-share/") {
            let (id, key) = Self::folder_key(name)?;
            Self::mount_export(export, &id, "key", &key)
        } else {
            Self::connect_management(export)
        }
    }

    fn mount_export(
        export: &str,
        id: &str,
        credential_option: &str,
        credential: &str,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(Self::valid_export(export), "invalid CephFS shared folder");
        let root_path = match export.strip_prefix("remu-share/") {
            Some(name) => CString::new(format!("/vm-shared/{name}"))?,
            None => CString::new("/vm-shared")?,
        };
        let mut mount = ptr::null_mut();
        ok(unsafe { ceph_create(&mut mount, CString::new(id)?.as_ptr()) })
            .context("ceph_create")?;
        let setup = (|| -> anyhow::Result<*mut c_void> {
            ok(unsafe { ceph_conf_read_file(mount, c"/etc/ceph/ceph.conf".as_ptr()) })
                .context("ceph_conf_read_file")?;
            ok(unsafe {
                ceph_conf_set(
                    mount,
                    CString::new(credential_option)?.as_ptr(),
                    CString::new(credential)?.as_ptr(),
                )
            })
            .context("configure CephFS credential")?;
            ok(unsafe { ceph_select_filesystem(mount, c"remu-share".as_ptr()) })
                .context("ceph_select_filesystem")?;
            ok(unsafe { ceph_mount(mount, root_path.as_ptr()) })
                .context("ceph_mount shared folder")?;
            let mut root = ptr::null_mut();
            ok(unsafe { ceph_ll_lookup_root(mount, &mut root) }).context("ceph_ll_lookup_root")?;
            Ok(root)
        })();
        let root = match setup {
            Ok(root) => root,
            Err(error) => {
                unsafe {
                    ceph_unmount(mount);
                    ceph_release(mount);
                }
                return Err(error).context("initialize CephFS /vm-shared");
            }
        };
        let mut inodes = HashMap::new();
        inodes.insert(1, Inode { ptr: root, refs: 1 });
        Ok(Self {
            state: Mutex::new(State {
                mount,
                inodes,
                handles: HashMap::new(),
                next_handle: 1,
            }),
        })
    }

    pub fn list_shares() -> anyhow::Result<Vec<String>> {
        let fs = Self::connect()?;
        let state = fs.state.lock().unwrap();
        let perm = Perm::service()?;
        let mut dir = ptr::null_mut();
        ok(unsafe { ceph_ll_opendir(state.mount, state.inode(1)?, &mut dir, perm.0) })?;
        let mut out = Vec::new();
        loop {
            let entry = unsafe { ceph_readdir(state.mount, dir) };
            if entry.is_null() {
                break;
            }
            let entry = unsafe { &*entry };
            if entry.d_type != libc::DT_DIR {
                continue;
            }
            let name = unsafe { CStr::from_ptr(entry.d_name.as_ptr()) }.to_string_lossy();
            if Self::valid_share(&name) {
                out.push(name.into_owned());
            }
        }
        ok(unsafe { ceph_ll_releasedir(state.mount, dir) })?;
        out.sort();
        Ok(out)
    }

    fn set_quota(state: &State, inode: *mut c_void, bytes: u64) -> anyhow::Result<()> {
        let admin = Perm::new(0, 0)?;
        let quota = c"ceph.quota.max_bytes";
        let value = bytes.to_string();
        ok(unsafe {
            ceph_ll_setxattr(
                state.mount,
                inode,
                quota.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
                admin.0,
            )
        })
        .context("set CephFS share quota")?;
        let mut actual = [0u8; 32];
        let len = result(unsafe {
            ceph_ll_getxattr(
                state.mount,
                inode,
                quota.as_ptr(),
                actual.as_mut_ptr().cast(),
                actual.len(),
                admin.0,
            )
        })?;
        anyhow::ensure!(
            std::str::from_utf8(&actual[..len])?.trim().parse::<u64>()? == bytes,
            "CephFS did not apply the requested quota"
        );
        Ok(())
    }

    fn apply_share_quota(
        name: &str,
        state: &State,
        inode: *mut c_void,
        bytes: u64,
    ) -> anyhow::Result<()> {
        match Self::set_quota(state, inode, bytes) {
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::PermissionDenied) => {}
            result => return result,
        }
        // On older nodes the shared management identity may lack the MDS p cap.
        // Give only this folder a temporary quota credential. Guest credentials
        // remain the existing rw-only identities.
        let id = format!("{}.quota", Self::folder_identity(name));
        let (id, key) = Self::provision_folder_key(name, id, true)?;
        let quota_result = (|| {
            let fs = Self::mount_export(&format!("remu-share/{name}"), &id, "key", &key)?;
            let state = fs.state.lock().unwrap();
            Self::set_quota(&state, state.inode(1)?, bytes)
        })();
        let revoke = Self::revoke_identity(&id);
        match (quota_result, revoke) {
            (Ok(()), result) => result,
            (Err(error), Ok(())) => Err(error),
            (Err(error), Err(revoke)) => Err(error.context(format!(
                "could not revoke temporary quota credential: {revoke:#}"
            ))),
        }
    }

    pub(crate) fn set_share_quota(name: &str, bytes: u64) -> anyhow::Result<()> {
        anyhow::ensure!(
            Self::valid_share(name) && bytes > 0 && bytes <= i64::MAX as u64,
            "invalid CephFS share quota"
        );
        let _mutation = SHARE_MUTATIONS.lock().unwrap();
        let fs = Self::connect_management(&format!("remu-share/{name}"))?;
        let state = fs.state.lock().unwrap();
        Self::apply_share_quota(name, &state, state.inode(1)?, bytes)
    }

    pub(crate) fn share_quota(name: &str) -> anyhow::Result<Option<u64>> {
        anyhow::ensure!(Self::valid_share(name), "invalid CephFS share name");
        let _mutation = SHARE_MUTATIONS.lock().unwrap();
        let fs = Self::connect_management(&format!("remu-share/{name}"))?;
        let state = fs.state.lock().unwrap();
        let admin = Perm::new(0, 0)?;
        let mut actual = [0u8; 32];
        let len = unsafe {
            ceph_ll_getxattr(
                state.mount,
                state.inode(1)?,
                c"ceph.quota.max_bytes".as_ptr(),
                actual.as_mut_ptr().cast(),
                actual.len(),
                admin.0,
            )
        };
        if len == -libc::ENODATA {
            return Ok(None);
        }
        let len = result(len)?;
        let size = std::str::from_utf8(&actual[..len])?.trim().parse::<u64>()?;
        Ok((size > 0).then_some(size))
    }

    pub fn create_share(name: &str) -> anyhow::Result<()> {
        Self::create_share_with_permissions(name, SharePermissions::default())
    }

    pub(crate) fn create_share_with_permissions(
        name: &str,
        permissions: SharePermissions,
    ) -> anyhow::Result<()> {
        Self::create_share_with_quota(name, permissions, None)
    }

    pub(crate) fn create_share_with_quota(
        name: &str,
        permissions: SharePermissions,
        quota_bytes: Option<u64>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(Self::valid_share(name), "invalid CephFS share name");
        anyhow::ensure!(permissions.valid(), "invalid CephFS share permissions");
        anyhow::ensure!(
            quota_bytes.is_none_or(|bytes| bytes > 0 && bytes <= i64::MAX as u64),
            "invalid CephFS quota"
        );
        let _mutation = SHARE_MUTATIONS.lock().unwrap();
        let _ = Self::folder_key(name)?;
        let share_name = name.to_owned();
        let fs = Self::connect()?;
        let state = fs.state.lock().unwrap();
        let parent = state.inode(1)?;
        let perm = Perm::service()?;
        let mut inode = ptr::null_mut();
        let mut st = Statx::default();
        let name = CString::new(name)?;
        let same_owner = permissions.uid == SERVICE_ID && permissions.gid == SERVICE_ID;
        let initial_mode = if same_owner { permissions.mode } else { 0 };
        ok(unsafe {
            ceph_ll_mkdir(
                state.mount,
                parent,
                name.as_ptr(),
                initial_mode.into(),
                &mut inode,
                &mut st,
                STATS,
                0,
                perm.0,
            )
        })?;
        anyhow::ensure!(!inode.is_null(), "CephFS mkdir did not return an inode");
        let result: anyhow::Result<()> = (|| {
            if let Some(bytes) = quota_bytes {
                Self::apply_share_quota(&share_name, &state, inode, bytes)?;
            }
            if !permissions.matches(st) {
                // Only managed share creation can submit ownership changes as UID 0.
                let admin = Perm::new(0, 0)?;
                let mut attr = Statx {
                    uid: permissions.uid,
                    gid: permissions.gid,
                    mode: permissions.mode,
                    ..Statx::default()
                };
                ok(unsafe {
                    ceph_ll_setattr(
                        state.mount,
                        inode,
                        &mut attr,
                        SETATTR_MODE | SETATTR_UID | SETATTR_GID,
                        admin.0,
                    )
                })
                .context("set CephFS share owner and mode")?;
                ok(unsafe { ceph_ll_getattr(state.mount, inode, &mut attr, STATS, 0, admin.0) })?;
                anyhow::ensure!(
                    permissions.matches(attr),
                    "CephFS did not apply the requested share permissions"
                );
            }
            let _verified = Self::connect_share(&format!("remu-share/{share_name}"))
                .context("verify CephFS share credential and mount")?;
            Ok(())
        })();
        if let Err(error) = result {
            let mut current = ptr::null_mut();
            let mut attr = Statx::default();
            let cleanup: io::Result<()> = (|| {
                ok(unsafe {
                    ceph_ll_lookup(
                        state.mount,
                        parent,
                        name.as_ptr(),
                        &mut current,
                        &mut attr,
                        STATS,
                        0,
                        perm.0,
                    )
                })?;
                unsafe { ceph_ll_forget(state.mount, current, 1) };
                if attr.ino == st.ino {
                    ok(unsafe { ceph_ll_rmdir(state.mount, parent, name.as_ptr(), perm.0) })?;
                }
                Ok(())
            })();
            unsafe { ceph_ll_forget(state.mount, inode, 1) };
            if let Err(cleanup) = cleanup
                && cleanup.kind() != io::ErrorKind::NotFound
            {
                return Err(error.context(format!(
                    "could not remove incomplete CephFS share: {cleanup}"
                )));
            }
            if let Err(revoke) = Self::revoke_folder(&share_name) {
                return Err(error.context(format!(
                    "could not revoke incomplete CephFS share credential: {revoke:#}"
                )));
            }
            return Err(error);
        }
        unsafe { ceph_ll_forget(state.mount, inode, 1) };
        Ok(())
    }

    pub fn delete_share(name: &str) -> anyhow::Result<()> {
        anyhow::ensure!(Self::valid_share(name), "invalid CephFS share name");
        let _mutation = SHARE_MUTATIONS.lock().unwrap();
        let fs = Self::connect()?;
        let state = fs.state.lock().unwrap();
        let perm = Perm::service()?;
        let entry = CString::new(name)?;
        match ok(unsafe { ceph_ll_rmdir(state.mount, state.inode(1)?, entry.as_ptr(), perm.0) }) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Self::revoke_folder(name)?;
        Ok(())
    }
}

pub struct Entries {
    items: Vec<(u64, u64, u32, CString)>,
    at: usize,
}
impl DirectoryIterator for Entries {
    fn next(&mut self) -> Option<DirEntry<'_>> {
        let (ino, offset, kind, name) = self.items.get(self.at)?;
        self.at += 1;
        Some(DirEntry {
            ino: *ino,
            offset: *offset,
            type_: *kind,
            name,
        })
    }
}

impl FileSystem for CephFs {
    type Inode = u64;
    type Handle = u64;
    type DirIter = Entries;

    fn init(&self, _: FsOptions) -> io::Result<FsOptions> {
        Ok(FsOptions::empty())
    }
    fn lookup(&self, _: Context, parent: u64, name: &CStr) -> io::Result<Entry> {
        let p = Perm::service()?;
        self.state.lock().unwrap().lookup(parent, name, p.0)
    }
    fn forget(&self, _: Context, id: u64, count: u64) {
        if id == 1 {
            return;
        }
        let mut s = self.state.lock().unwrap();
        let Some(inode) = s.inodes.get_mut(&id) else {
            return;
        };
        let n = count.min(inode.refs).min(c_int::MAX as u64);
        if n == 0 {
            return;
        }
        inode.refs -= n;
        let ptr = inode.ptr;
        if inode.refs == 0 {
            s.inodes.remove(&id);
        }
        unsafe {
            ceph_ll_forget(s.mount, ptr, n as c_int);
        }
    }
    fn getattr(&self, _: Context, id: u64, _: Option<u64>) -> io::Result<(libc::stat64, Duration)> {
        let p = Perm::service()?;
        Ok((self.state.lock().unwrap().getattr(id, p.0)?, TIMEOUT))
    }
    fn setattr(
        &self,
        _: Context,
        id: u64,
        attr: libc::stat64,
        _: Option<u64>,
        valid: SetattrValid,
    ) -> io::Result<(libc::stat64, Duration)> {
        let p = Perm::service()?;
        let s = self.state.lock().unwrap();
        let mut st = Statx::default();
        let mut mask = 0;
        if valid.contains(SetattrValid::MODE) {
            st.mode = attr.st_mode as _;
            mask |= SETATTR_MODE;
        }
        if valid.contains(SetattrValid::UID) {
            st.uid = attr.st_uid;
            mask |= SETATTR_UID;
        }
        if valid.contains(SetattrValid::GID) {
            st.gid = attr.st_gid;
            mask |= SETATTR_GID;
        }
        if valid.contains(SetattrValid::SIZE) {
            st.size = attr.st_size as _;
            mask |= SETATTR_SIZE;
        }
        if valid.contains(SetattrValid::ATIME) {
            st.atime = libc::timespec {
                tv_sec: attr.st_atime,
                tv_nsec: attr.st_atime_nsec,
            };
            mask |= SETATTR_ATIME;
        }
        if valid.contains(SetattrValid::MTIME) {
            st.mtime = libc::timespec {
                tv_sec: attr.st_mtime,
                tv_nsec: attr.st_mtime_nsec,
            };
            mask |= SETATTR_MTIME;
        }
        if valid.intersects(SetattrValid::ATIME_NOW | SetattrValid::MTIME_NOW) {
            let mut now: libc::timespec = unsafe { mem::zeroed() };
            if unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut now) } < 0 {
                return Err(io::Error::last_os_error());
            }
            if valid.contains(SetattrValid::ATIME_NOW) {
                st.atime = now;
                mask |= SETATTR_ATIME;
            }
            if valid.contains(SetattrValid::MTIME_NOW) {
                st.mtime = now;
                mask |= SETATTR_MTIME;
            }
        }
        ok(unsafe { ceph_ll_setattr(s.mount, s.inode(id)?, &mut st, mask, p.0) })?;
        Ok((s.getattr(id, p.0)?, TIMEOUT))
    }
    fn open(
        &self,
        _: Context,
        id: u64,
        _: bool,
        flags: u32,
    ) -> io::Result<(Option<u64>, OpenOptions)> {
        let p = Perm::service()?;
        let mut s = self.state.lock().unwrap();
        let mut fh = ptr::null_mut();
        ok(unsafe { ceph_ll_open(s.mount, s.inode(id)?, flags as _, &mut fh, p.0) })?;
        Ok((
            Some(s.add_handle(fh, id, false, flags & libc::O_APPEND as u32 != 0)),
            OpenOptions::DIRECT_IO,
        ))
    }
    fn create(
        &self,
        _: Context,
        parent: u64,
        name: &CStr,
        mode: u32,
        _: bool,
        flags: u32,
        umask: u32,
        _: Extensions,
    ) -> io::Result<(Entry, Option<u64>, OpenOptions)> {
        valid_name(name)?;
        let p = Perm::service()?;
        let mut s = self.state.lock().unwrap();
        let mut inode = ptr::null_mut();
        let mut fh = ptr::null_mut();
        let mut st = Statx::default();
        ok(unsafe {
            ceph_ll_create(
                s.mount,
                s.inode(parent)?,
                name.as_ptr(),
                mode & !umask,
                flags as _,
                &mut inode,
                &mut fh,
                &mut st,
                STATS,
                0,
                p.0,
            )
        })?;
        let e = s.add_inode(st, inode);
        let h = s.add_handle(fh, e.inode, false, flags & libc::O_APPEND as u32 != 0);
        Ok((e, Some(h), OpenOptions::DIRECT_IO))
    }
    fn read<W: Write + ZeroCopyWriter>(
        &self,
        _: Context,
        id: u64,
        handle: u64,
        mut writer: W,
        size: u32,
        offset: u64,
        _: Option<u64>,
        _: u32,
    ) -> io::Result<usize> {
        bounded(size, MAX_IO)?;
        let s = self.state.lock().unwrap();
        let fh = s.handle(handle, id, false)?;
        let mut buf = vec![0; size as usize];
        let n = result(unsafe {
            ceph_ll_read(
                s.mount,
                fh,
                offset
                    .try_into()
                    .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?,
                size as _,
                buf.as_mut_ptr().cast(),
            )
        })?;
        writer.write_all(&buf[..n])?;
        Ok(n)
    }
    fn write<R: Read + ZeroCopyReader>(
        &self,
        _: Context,
        id: u64,
        handle: u64,
        mut reader: R,
        size: u32,
        offset: u64,
        _: Option<u64>,
        _: bool,
        _: bool,
        _: u32,
    ) -> io::Result<usize> {
        bounded(size, MAX_IO)?;
        let mut buf = vec![0; size as usize];
        reader.read_exact(&mut buf)?;
        let s = self.state.lock().unwrap();
        let fh = s.handle(handle, id, false)?;
        let append = s.handles.get(&handle).is_some_and(|h| h.append);
        result(unsafe {
            ceph_ll_write(
                s.mount,
                fh,
                if append {
                    -1
                } else {
                    offset
                        .try_into()
                        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?
                },
                size as _,
                buf.as_ptr().cast(),
            )
        })
    }
    fn flush(&self, _: Context, id: u64, handle: u64, _: u64) -> io::Result<()> {
        let s = self.state.lock().unwrap();
        // FUSE FLUSH is sent on close, including after an explicit FSYNC. It
        // does not promise durability; syncing here doubles the remote syncs
        // for common close paths. FSYNC and RELEASE with flush still sync.
        s.handle(handle, id, false)?;
        Ok(())
    }
    fn fsync(&self, _: Context, id: u64, data: bool, handle: u64) -> io::Result<()> {
        let s = self.state.lock().unwrap();
        ok(unsafe { ceph_ll_fsync(s.mount, s.handle(handle, id, false)?, i32::from(data)) })
    }
    fn fallocate(
        &self,
        _: Context,
        id: u64,
        handle: u64,
        mode: u32,
        offset: u64,
        length: u64,
    ) -> io::Result<()> {
        let s = self.state.lock().unwrap();
        ok(unsafe {
            ceph_ll_fallocate(
                s.mount,
                s.handle(handle, id, false)?,
                mode as _,
                offset.try_into().map_err(|_| missing())?,
                length.try_into().map_err(|_| missing())?,
            )
        })
    }
    fn release(
        &self,
        _: Context,
        id: u64,
        _: u32,
        handle: u64,
        flush: bool,
        _: bool,
        _: Option<u64>,
    ) -> io::Result<()> {
        let mut s = self.state.lock().unwrap();
        let fh = s.handle(handle, id, false)?;
        if flush {
            ok(unsafe { ceph_ll_fsync(s.mount, fh, 0) })?;
        }
        s.handles.remove(&handle);
        ok(unsafe { ceph_ll_close(s.mount, fh) })
    }
    fn mkdir(
        &self,
        _: Context,
        parent: u64,
        name: &CStr,
        mode: u32,
        umask: u32,
        _: Extensions,
    ) -> io::Result<Entry> {
        valid_name(name)?;
        let p = Perm::service()?;
        let mut s = self.state.lock().unwrap();
        let mut inode = ptr::null_mut();
        let mut st = Statx::default();
        ok(unsafe {
            ceph_ll_mkdir(
                s.mount,
                s.inode(parent)?,
                name.as_ptr(),
                mode & !umask,
                &mut inode,
                &mut st,
                STATS,
                0,
                p.0,
            )
        })?;
        Ok(s.add_inode(st, inode))
    }
    fn mknod(
        &self,
        _: Context,
        parent: u64,
        name: &CStr,
        mode: u32,
        dev: u32,
        umask: u32,
        _: Extensions,
    ) -> io::Result<Entry> {
        valid_name(name)?;
        let p = Perm::service()?;
        let mut s = self.state.lock().unwrap();
        let mut inode = ptr::null_mut();
        let mut st = Statx::default();
        ok(unsafe {
            ceph_ll_mknod(
                s.mount,
                s.inode(parent)?,
                name.as_ptr(),
                mode & !umask,
                dev as _,
                &mut inode,
                &mut st,
                STATS,
                0,
                p.0,
            )
        })?;
        Ok(s.add_inode(st, inode))
    }
    fn unlink(&self, _: Context, parent: u64, name: &CStr) -> io::Result<()> {
        valid_name(name)?;
        let p = Perm::service()?;
        let s = self.state.lock().unwrap();
        ok(unsafe { ceph_ll_unlink(s.mount, s.inode(parent)?, name.as_ptr(), p.0) })
    }
    fn rmdir(&self, _: Context, parent: u64, name: &CStr) -> io::Result<()> {
        valid_name(name)?;
        let p = Perm::service()?;
        let s = self.state.lock().unwrap();
        ok(unsafe { ceph_ll_rmdir(s.mount, s.inode(parent)?, name.as_ptr(), p.0) })
    }
    fn rename(
        &self,
        _: Context,
        olddir: u64,
        oldname: &CStr,
        newdir: u64,
        newname: &CStr,
        flags: u32,
    ) -> io::Result<()> {
        valid_name(oldname)?;
        valid_name(newname)?;
        if flags != 0 {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        let p = Perm::service()?;
        let s = self.state.lock().unwrap();
        ok(unsafe {
            ceph_ll_rename(
                s.mount,
                s.inode(olddir)?,
                oldname.as_ptr(),
                s.inode(newdir)?,
                newname.as_ptr(),
                p.0,
            )
        })
    }
    fn link(&self, _: Context, inode: u64, parent: u64, name: &CStr) -> io::Result<Entry> {
        valid_name(name)?;
        let p = Perm::service()?;
        let mut s = self.state.lock().unwrap();
        ok(unsafe {
            ceph_ll_link(
                s.mount,
                s.inode(inode)?,
                s.inode(parent)?,
                name.as_ptr(),
                p.0,
            )
        })?;
        s.lookup(parent, name, p.0)
    }
    fn symlink(
        &self,
        _: Context,
        target: &CStr,
        parent: u64,
        name: &CStr,
        _: Extensions,
    ) -> io::Result<Entry> {
        valid_name(name)?;
        let p = Perm::service()?;
        let mut s = self.state.lock().unwrap();
        let mut inode = ptr::null_mut();
        let mut st = Statx::default();
        ok(unsafe {
            ceph_ll_symlink(
                s.mount,
                s.inode(parent)?,
                name.as_ptr(),
                target.as_ptr(),
                &mut inode,
                &mut st,
                STATS,
                0,
                p.0,
            )
        })?;
        Ok(s.add_inode(st, inode))
    }
    fn readlink(&self, _: Context, id: u64) -> io::Result<Vec<u8>> {
        let p = Perm::service()?;
        let s = self.state.lock().unwrap();
        let mut buf = vec![0; 4096];
        let n = result(unsafe {
            ceph_ll_readlink(
                s.mount,
                s.inode(id)?,
                buf.as_mut_ptr().cast(),
                buf.len(),
                p.0,
            )
        })?;
        buf.truncate(n);
        Ok(buf)
    }
    fn opendir(&self, _: Context, id: u64, _: u32) -> io::Result<(Option<u64>, OpenOptions)> {
        let p = Perm::service()?;
        let mut s = self.state.lock().unwrap();
        let mut dir = ptr::null_mut();
        ok(unsafe { ceph_ll_opendir(s.mount, s.inode(id)?, &mut dir, p.0) })?;
        Ok((
            Some(s.add_handle(dir, id, true, false)),
            OpenOptions::empty(),
        ))
    }
    fn readdir(
        &self,
        _: Context,
        id: u64,
        handle: u64,
        _: u32,
        offset: u64,
    ) -> io::Result<Entries> {
        let s = self.state.lock().unwrap();
        let dir = s.handle(handle, id, true)?;
        unsafe {
            ceph_seekdir(s.mount, dir, offset as i64);
        }
        let mut items = Vec::new();
        loop {
            let de = unsafe { ceph_readdir(s.mount, dir) };
            if de.is_null() {
                break;
            }
            let de = unsafe { &*de };
            let name = unsafe { CStr::from_ptr(de.d_name.as_ptr()) }.to_owned();
            let next = unsafe { ceph_telldir(s.mount, dir) };
            items.push((de.d_ino as _, next as _, de.d_type as _, name));
            if items.len() >= 4096 {
                break;
            }
        }
        Ok(Entries { items, at: 0 })
    }
    fn releasedir(&self, _: Context, id: u64, _: u32, handle: u64) -> io::Result<()> {
        let mut s = self.state.lock().unwrap();
        let dir = s.handle(handle, id, true)?;
        s.handles.remove(&handle);
        ok(unsafe { ceph_ll_releasedir(s.mount, dir) })
    }
    fn fsyncdir(&self, _: Context, id: u64, data: bool, handle: u64) -> io::Result<()> {
        let s = self.state.lock().unwrap();
        s.handle(handle, id, true)?;
        ok(unsafe { ceph_ll_sync_inode(s.mount, s.inode(id)?, i32::from(data)) })
    }
    fn statfs(&self, _: Context, id: u64) -> io::Result<libc::statvfs64> {
        let s = self.state.lock().unwrap();
        let mut st = unsafe { mem::zeroed() };
        ok(unsafe { ceph_ll_statfs(s.mount, s.inode(id)?, &mut st) })?;
        Ok(st)
    }
    fn syncfs(&self, _: Context, _: u64) -> io::Result<()> {
        let s = self.state.lock().unwrap();
        ok(unsafe { ceph_sync_fs(s.mount) })
    }
    fn setxattr(
        &self,
        _: Context,
        id: u64,
        name: &CStr,
        value: &[u8],
        flags: u32,
        _: SetxattrFlags,
    ) -> io::Result<()> {
        valid_name(name)?;
        if name.to_bytes().starts_with(b"ceph.") {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        bounded(
            value
                .len()
                .try_into()
                .map_err(|_| io::Error::from_raw_os_error(libc::E2BIG))?,
            MAX_XATTR,
        )?;
        let p = Perm::service()?;
        let s = self.state.lock().unwrap();
        ok(unsafe {
            ceph_ll_setxattr(
                s.mount,
                s.inode(id)?,
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                flags as _,
                p.0,
            )
        })
    }
    fn getxattr(&self, _: Context, id: u64, name: &CStr, size: u32) -> io::Result<GetxattrReply> {
        valid_name(name)?;
        bounded(size, MAX_XATTR)?;
        let p = Perm::service()?;
        let s = self.state.lock().unwrap();
        let mut buf = vec![0; size as usize];
        let n = result(unsafe {
            ceph_ll_getxattr(
                s.mount,
                s.inode(id)?,
                name.as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                p.0,
            )
        })?;
        if size == 0 {
            Ok(GetxattrReply::Count(n as _))
        } else {
            buf.truncate(n);
            Ok(GetxattrReply::Value(buf))
        }
    }
    fn listxattr(&self, _: Context, id: u64, size: u32) -> io::Result<ListxattrReply> {
        bounded(size, MAX_XATTR)?;
        let p = Perm::service()?;
        let s = self.state.lock().unwrap();
        let mut buf = vec![0; size as usize];
        let mut actual = 0;
        ok(unsafe {
            ceph_ll_listxattr(
                s.mount,
                s.inode(id)?,
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut actual,
                p.0,
            )
        })?;
        if size == 0 {
            Ok(ListxattrReply::Count(actual as _))
        } else {
            buf.truncate(actual);
            Ok(ListxattrReply::Names(buf))
        }
    }
    fn removexattr(&self, _: Context, id: u64, name: &CStr) -> io::Result<()> {
        valid_name(name)?;
        if name.to_bytes().starts_with(b"ceph.") {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        let p = Perm::service()?;
        let s = self.state.lock().unwrap();
        ok(unsafe { ceph_ll_removexattr(s.mount, s.inode(id)?, name.as_ptr(), p.0) })
    }
}

#[cfg(test)]
mod storage_tests {
    use super::*;

    #[test]
    fn share_creation_parses_octal_permissions() -> anyhow::Result<()> {
        let defaults: CreateShare = serde_json::from_str(r#"{"name":"share"}"#)?;
        let permissions = defaults.permissions()?;
        assert_eq!(
            (permissions.uid, permissions.gid, permissions.mode),
            (1000, 1000, 0o2770)
        );

        let custom: CreateShare =
            serde_json::from_str(r#"{"name":"share","uid":0,"gid":101,"mode":"750"}"#)?;
        let permissions = custom.permissions()?;
        assert_eq!(
            (permissions.uid, permissions.gid, permissions.mode),
            (0, 101, 0o750)
        );
        for invalid in ["778", "77777", "+770", "77"] {
            let request: CreateShare =
                serde_json::from_value(serde_json::json!({"name":"share","mode":invalid}))?;
            assert!(request.permissions().is_err());
        }
        let invalid_id: CreateShare = serde_json::from_str(r#"{"name":"share","gid":4294967295}"#)?;
        assert!(invalid_id.permissions().is_err());
        Ok(())
    }

    #[test]
    fn managed_share_round_trip_when_requested() -> anyhow::Result<()> {
        if std::env::var_os("REMU_CEPHFS_STORAGE_TEST").is_none() {
            return Ok(());
        }
        for (tag, permissions) in [
            ("default", SharePermissions::default()),
            (
                "custom",
                SharePermissions {
                    uid: 12345,
                    gid: 23456,
                    mode: 0o2755,
                },
            ),
        ] {
            let name = format!("test_{tag}_{}", crate::api::random_id()?);
            CephFs::create_share_with_permissions(&name, permissions)?;
            let result = (|| -> anyhow::Result<()> {
                anyhow::ensure!(
                    CephFs::list_shares()?.contains(&name),
                    "share absent from list"
                );
                anyhow::ensure!(
                    CephFs::create_share(&name).is_err(),
                    "duplicate share was accepted"
                );
                let fs = CephFs::connect()?;
                let perm = Perm::service()?;
                let stat = fs
                    .state
                    .lock()
                    .unwrap()
                    .lookup(1, &CString::new(name.as_str())?, perm.0)?
                    .attr;
                anyhow::ensure!(
                    (stat.st_uid, stat.st_gid, stat.st_mode & 0o7777)
                        == (
                            permissions.uid,
                            permissions.gid,
                            u32::from(permissions.mode)
                        ),
                    "unexpected CephFS owner or mode for {tag}: {}:{} {:04o}",
                    stat.st_uid,
                    stat.st_gid,
                    stat.st_mode & 0o7777
                );
                Ok(())
            })();
            let cleanup = CephFs::delete_share(&name);
            cleanup?;
            result?;
        }
        Ok(())
    }

    #[test]
    fn folder_credentials_are_isolated_when_requested() -> anyhow::Result<()> {
        if std::env::var_os("REMU_CEPHFS_STORAGE_TEST").is_none() {
            return Ok(());
        }
        let first = format!("isolated_a_{}", crate::api::random_id()?);
        let second = format!("isolated_b_{}", crate::api::random_id()?);
        CephFs::create_share(&first)?;
        CephFs::create_share(&second)?;
        let result = (|| -> anyhow::Result<()> {
            let (id, key) = CephFs::folder_key(&first)?;
            let (other_id, other_key) = CephFs::folder_key(&second)?;
            assert!(id != other_id && key != other_key);
            drop(CephFs::mount_export(
                &format!("remu-share/{first}"),
                &id,
                "key",
                &key,
            )?);
            assert!(CephFs::mount_export("remu-share", &id, "key", &key).is_err());
            assert!(
                CephFs::mount_export(&format!("remu-share/{second}"), &id, "key", &key).is_err()
            );
            drop(CephFs::mount_export(
                &format!("remu-share/{second}"),
                &other_id,
                "key",
                &other_key,
            )?);
            Ok(())
        })();
        let first_cleanup = CephFs::delete_share(&first);
        let second_cleanup = CephFs::delete_share(&second);
        result?;
        first_cleanup?;
        second_cleanup?;
        Ok(())
    }

    #[test]
    fn managed_share_quota_when_requested() -> anyhow::Result<()> {
        if std::env::var_os("REMU_CEPHFS_STORAGE_TEST").is_none() {
            return Ok(());
        }
        let name = format!("quota_{}", crate::api::random_id()?);
        CephFs::create_share_with_quota(&name, SharePermissions::default(), Some(1 << 20))?;
        let result = (|| -> anyhow::Result<()> {
            assert_eq!(CephFs::share_quota(&name)?, Some(1 << 20));
            let fs = CephFs::connect_share(&format!("remu-share/{name}"))?;
            let context = Context {
                uid: 1000,
                gid: 1000,
                pid: std::process::id() as _,
            };
            let file = c"quota-test";
            let (entry, handle, _) = fs.create(
                context,
                1,
                file,
                0o100600,
                false,
                (libc::O_CREAT | libc::O_RDWR) as _,
                0,
                Extensions::default(),
            )?;
            let handle = handle.unwrap();
            let data = vec![0x5a; 2 << 20];
            let outcome = {
                let state = fs.state.lock().unwrap();
                result(unsafe {
                    ceph_ll_write(
                        state.mount,
                        state.handle(handle, entry.inode, false)?,
                        0,
                        data.len() as _,
                        data.as_ptr().cast(),
                    )
                })
            };
            fs.release(context, entry.inode, 0, handle, false, false, None)?;
            fs.unlink(context, 1, file)?;
            fs.forget(context, entry.inode, 1);
            anyhow::ensure!(
                outcome
                    .as_ref()
                    .is_err_and(|error| error.raw_os_error() == Some(libc::EDQUOT))
                    || outcome.is_ok_and(|written| written <= 1 << 20),
                "CephFS accepted data beyond the group folder quota"
            );
            Ok(())
        })();
        let cleanup = CephFs::delete_share(&name);
        result?;
        cleanup
    }
}
