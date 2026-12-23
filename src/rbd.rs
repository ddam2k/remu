//! Minimal, pool-scoped librados/librbd client for VM disks.
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use std::{
    env,
    ffi::{CStr, CString, c_char, c_int, c_void},
    io, ptr,
};

type Handle = *mut c_void;
const RBD_IMAGE_OPTION_FEATURES: c_int = 1;
const RBD_IMAGE_OPTION_CLONE_FORMAT: c_int = 12;

#[repr(C)]
#[derive(Default)]
struct ClusterStat {
    kb: u64,
    kb_used: u64,
    kb_avail: u64,
    num_objects: u64,
}

#[link(name = "librados.so.2", kind = "dylib", modifiers = "+verbatim")]
unsafe extern "C" {
    fn rados_create2(
        cluster: *mut Handle,
        name: *const c_char,
        user: *const c_char,
        flags: u64,
    ) -> c_int;
    fn rados_conf_read_file(cluster: Handle, path: *const c_char) -> c_int;
    fn rados_conf_set(cluster: Handle, option: *const c_char, value: *const c_char) -> c_int;
    fn rados_connect(cluster: Handle) -> c_int;
    fn rados_cluster_stat(cluster: Handle, stat: *mut ClusterStat) -> c_int;
    fn rados_shutdown(cluster: Handle);
    fn rados_ioctx_create(cluster: Handle, pool: *const c_char, io: *mut Handle) -> c_int;
    fn rados_ioctx_destroy(io: Handle);
    fn rados_read(
        io: Handle,
        name: *const c_char,
        data: *mut c_char,
        len: usize,
        offset: u64,
    ) -> c_int;
    fn rados_write_full(io: Handle, name: *const c_char, data: *const c_char, len: usize) -> c_int;
    fn rados_remove(io: Handle, name: *const c_char) -> c_int;
}

#[link(name = "librbd.so.1", kind = "dylib", modifiers = "+verbatim")]
unsafe extern "C" {
    fn rbd_open(io: Handle, name: *const c_char, image: *mut Handle, snap: *const c_char) -> c_int;
    fn rbd_open_read_only(
        io: Handle,
        name: *const c_char,
        image: *mut Handle,
        snap: *const c_char,
    ) -> c_int;
    fn rbd_close(image: Handle) -> c_int;
    fn rbd_get_size(image: Handle, size: *mut u64) -> c_int;
    fn rbd_get_features(image: Handle, features: *mut u64) -> c_int;
    fn rbd_lock_acquire(image: Handle, mode: c_int) -> c_int;
    fn rbd_lock_release(image: Handle) -> c_int;
    fn rbd_read(image: Handle, offset: u64, len: usize, data: *mut c_char) -> isize;
    fn rbd_write(image: Handle, offset: u64, len: usize, data: *const c_char) -> isize;
    fn rbd_aio_create_completion(
        arg: *mut c_void,
        callback: Option<unsafe extern "C" fn(Handle, *mut c_void)>,
        completion: *mut Handle,
    ) -> c_int;
    fn rbd_aio_readv(
        image: Handle,
        vectors: *const libc::iovec,
        count: c_int,
        offset: u64,
        completion: Handle,
    ) -> c_int;
    fn rbd_aio_wait_for_complete(completion: Handle) -> c_int;
    fn rbd_aio_get_return_value(completion: Handle) -> isize;
    fn rbd_aio_release(completion: Handle);
    fn rbd_flush(image: Handle) -> c_int;
    fn rbd_create2(
        io: Handle,
        name: *const c_char,
        size: u64,
        features: u64,
        order: *mut c_int,
    ) -> c_int;
    fn rbd_list(io: Handle, names: *mut c_char, size: *mut usize) -> c_int;
    fn rbd_remove(io: Handle, name: *const c_char) -> c_int;
    fn rbd_resize(image: Handle, size: u64) -> c_int;
    fn rbd_snap_create(image: Handle, name: *const c_char) -> c_int;
    fn rbd_snap_remove(image: Handle, name: *const c_char) -> c_int;
    fn rbd_image_options_create(options: *mut Handle);
    fn rbd_image_options_destroy(options: Handle);
    fn rbd_image_options_set_uint64(options: Handle, name: c_int, value: u64) -> c_int;
    fn rbd_clone3(
        parent_io: Handle,
        parent: *const c_char,
        snapshot: *const c_char,
        child_io: Handle,
        child: *const c_char,
        options: Handle,
    ) -> c_int;
    fn rbd_get_parent_info(
        image: Handle,
        pool: *mut c_char,
        pool_len: usize,
        name: *mut c_char,
        name_len: usize,
        snap: *mut c_char,
        snap_len: usize,
    ) -> c_int;
}

fn check(code: c_int) -> io::Result<()> {
    if code < 0 {
        Err(io::Error::from_raw_os_error(-code))
    } else {
        Ok(())
    }
}

pub fn parse(uri: &str) -> Result<(&str, &str)> {
    let (pool, image) = uri
        .strip_prefix("rbd:")
        .context("RBD URI must start with rbd:")?
        .split_once('/')
        .context("RBD URI must be rbd:pool/image")?;
    let valid = |s: &str| {
        !s.is_empty()
            && s.len() <= 128
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    ensure!(
        valid(pool) && valid(image),
        "invalid RBD pool or image name"
    );
    Ok((pool, image))
}

pub fn is_uri(path: &str) -> bool {
    path.starts_with("rbd:")
}

pub struct Pool {
    cluster: Handle,
    io: Handle,
}

// The handles are owned and used by the VM worker thread. librados/librbd
// permits a connected cluster and image to move between threads.
unsafe impl Send for Pool {}

impl Pool {
    pub fn open(name: &str) -> Result<Self> {
        let id = env::var("REMU_CEPH_ID").unwrap_or_else(|_| "remu".into());
        let id = CString::new(if id.starts_with("client.") {
            id
        } else {
            format!("client.{id}")
        })?;
        let conf = CString::new(
            env::var("REMU_CEPH_CONF").unwrap_or_else(|_| "/etc/ceph/ceph.conf".into()),
        )?;
        let keyring = CString::new(
            env::var("REMU_CEPH_KEYRING")
                .unwrap_or_else(|_| "/etc/ceph/ceph.client.remu.keyring".into()),
        )?;
        let mut cluster = ptr::null_mut();
        check(unsafe { rados_create2(&mut cluster, ptr::null(), id.as_ptr(), 0) })
            .context("create Ceph client")?;
        let mut pool = Self {
            cluster,
            io: ptr::null_mut(),
        };
        check(unsafe { rados_conf_read_file(pool.cluster, conf.as_ptr()) })
            .context("read Ceph configuration")?;
        check(unsafe { rados_conf_set(pool.cluster, c"keyring".as_ptr(), keyring.as_ptr()) })
            .context("configure Ceph keyring")?;
        for (option, value) in [
            (c"client_mount_timeout", c"10"),
            (c"rados_mon_op_timeout", c"10"),
            (c"rados_osd_op_timeout", c"10"),
        ] {
            check(unsafe { rados_conf_set(pool.cluster, option.as_ptr(), value.as_ptr()) })
                .context("configure Ceph timeout")?;
        }
        check(unsafe { rados_connect(pool.cluster) }).context("connect to Ceph")?;
        let name = CString::new(name)?;
        check(unsafe { rados_ioctx_create(pool.cluster, name.as_ptr(), &mut pool.io) })
            .context("open Ceph pool")?;
        Ok(pool)
    }

    pub fn image_size(&self, name: &str) -> Result<u64> {
        let image = self.open_image(name, false)?;
        image.size()
    }

    pub fn space(&self) -> Result<(u64, u64)> {
        let mut stat = ClusterStat::default();
        check(unsafe { rados_cluster_stat(self.cluster, &mut stat) })?;
        Ok((
            stat.kb.saturating_mul(1024),
            stat.kb_avail.saturating_mul(1024),
        ))
    }

    pub fn create_image(&self, name: &str, size: u64) -> Result<()> {
        ensure!(size >= 512 && size % 512 == 0, "invalid RBD image size");
        let (_, available) = self.space()?;
        ensure!(
            size <= available.saturating_mul(9) / 10,
            "RBD image size exceeds available Ceph capacity after a 10% safety margin"
        );
        let mut order = 22;
        // layering + exclusive-lock. The latter is required for an exclusive VM writer.
        let name = CString::new(name)?;
        check(unsafe { rbd_create2(self.io, name.as_ptr(), size, 1 | 4, &mut order) })
            .context("create RBD image")
    }

    pub fn list_images(&self) -> Result<Vec<String>> {
        let mut names = vec![0u8; 4096];
        loop {
            let mut size = names.len();
            let result = unsafe { rbd_list(self.io, names.as_mut_ptr().cast(), &mut size) };
            if result == -libc::ERANGE {
                ensure!(size <= 4 << 20, "RBD image list is too large");
                names.resize(size.max(names.len() * 2), 0);
                continue;
            }
            check(result).context("list RBD images")?;
            names.truncate(size);
            let mut result = names
                .split(|byte| *byte == 0)
                .filter(|name| !name.is_empty())
                .map(|name| String::from_utf8(name.to_vec()))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            result.sort();
            return Ok(result);
        }
    }

    pub fn resize_image(&self, name: &str, size: u64) -> Result<()> {
        ensure!(
            size >= 512 && size <= crate::disk::MAX_DISK && size % 512 == 0,
            "invalid RBD image size"
        );
        let image = self.open_image(name, true)?;
        ensure!(size >= image.size()?, "shrinking RBD images is unsupported");
        check(unsafe { rbd_resize(image.0, size) }).context("resize RBD image")
    }

    pub fn remove_image(&self, name: &str) -> Result<()> {
        let name = CString::new(name)?;
        check(unsafe { rbd_remove(self.io, name.as_ptr()) }).context("remove RBD image")
    }

    pub fn read_object(&self, name: &str, len: usize) -> Result<Option<Vec<u8>>> {
        let name = CString::new(name)?;
        let mut data = vec![0; len];
        let count = unsafe { rados_read(self.io, name.as_ptr(), data.as_mut_ptr().cast(), len, 0) };
        if count == -libc::ENOENT {
            return Ok(None);
        }
        check(count).context("read Ceph object")?;
        ensure!(count as usize == len, "invalid Ceph object size");
        Ok(Some(data))
    }

    pub fn write_object(&self, name: &str, data: &[u8]) -> Result<()> {
        let name = CString::new(name)?;
        check(unsafe { rados_write_full(self.io, name.as_ptr(), data.as_ptr().cast(), data.len()) })
            .context("write Ceph object")
    }

    fn remove_object(&self, name: &str) -> Result<()> {
        let name = CString::new(name)?;
        let result = unsafe { rados_remove(self.io, name.as_ptr()) };
        if result == -libc::ENOENT {
            return Ok(());
        }
        check(result).context("remove Ceph object")
    }

    fn open_image(&self, name: &str, writable: bool) -> Result<ImageRef> {
        let name = CString::new(name)?;
        let mut image = ptr::null_mut();
        let result = if writable {
            unsafe { rbd_open(self.io, name.as_ptr(), &mut image, ptr::null()) }
        } else {
            unsafe { rbd_open_read_only(self.io, name.as_ptr(), &mut image, ptr::null()) }
        };
        check(result).context("open RBD image")?;
        Ok(ImageRef(image))
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        if !self.io.is_null() {
            unsafe { rados_ioctx_destroy(self.io) };
        }
        if !self.cluster.is_null() {
            unsafe { rados_shutdown(self.cluster) };
        }
    }
}

struct ImageRef(Handle);
impl ImageRef {
    fn size(&self) -> Result<u64> {
        let mut size = 0;
        check(unsafe { rbd_get_size(self.0, &mut size) })?;
        ensure!(size >= 512 && size % 512 == 0, "invalid RBD image size");
        Ok(size)
    }

    fn parent(&self) -> Result<Option<String>> {
        let mut pool = [0u8; 256];
        let mut name = [0u8; 256];
        let mut snap = [0u8; 256];
        let result = unsafe {
            rbd_get_parent_info(
                self.0,
                pool.as_mut_ptr().cast(),
                pool.len(),
                name.as_mut_ptr().cast(),
                name.len(),
                snap.as_mut_ptr().cast(),
                snap.len(),
            )
        };
        if result == -libc::ENOENT {
            return Ok(None);
        }
        check(result).context("get RBD parent")?;
        let pool = CStr::from_bytes_until_nul(&pool)?.to_str()?;
        let name = CStr::from_bytes_until_nul(&name)?.to_str()?;
        Ok(Some(format!("rbd:{pool}/{name}")))
    }
}
impl Drop for ImageRef {
    fn drop(&mut self) {
        unsafe { rbd_close(self.0) };
    }
}
unsafe impl Send for ImageRef {}

struct Completion(Handle);
impl Completion {
    fn new() -> io::Result<Self> {
        let mut completion = ptr::null_mut();
        check(unsafe { rbd_aio_create_completion(ptr::null_mut(), None, &mut completion) })?;
        Ok(Self(completion))
    }
}
impl Drop for Completion {
    fn drop(&mut self) {
        unsafe { rbd_aio_release(self.0) };
    }
}

pub struct Image {
    // Drop order matters: close the image before its pool.
    image: ImageRef,
    _pool: Pool,
    pub len: u64,
    locked: bool,
}

impl Image {
    pub fn open(uri: &str) -> Result<Self> {
        let (pool_name, image_name) = parse(uri)?;
        let pool = Pool::open(pool_name)?;
        let image = pool.open_image(image_name, true)?;
        let len = image.size()?;
        let mut features = 0;
        check(unsafe { rbd_get_features(image.0, &mut features) })?;
        ensure!(
            features & 4 != 0,
            "RBD image must have exclusive-lock feature"
        );
        check(unsafe { rbd_lock_acquire(image.0, 0) }).context("acquire exclusive RBD lock")?;
        Ok(Self {
            image,
            _pool: pool,
            len,
            locked: true,
        })
    }

    pub fn read(&self, offset: u64, data: &mut [u8]) -> io::Result<()> {
        let count = unsafe { rbd_read(self.image.0, offset, data.len(), data.as_mut_ptr().cast()) };
        if count < 0 {
            return Err(io::Error::from_raw_os_error(-count as i32));
        }
        if count as usize != data.len() {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        Ok(())
    }
    /// # Safety
    /// Every iovec must point to writable memory that remains mapped and
    /// reserved for this request until the completion wait returns.
    pub(crate) unsafe fn readv(&self, offset: u64, vectors: &[libc::iovec]) -> io::Result<()> {
        let expected: usize = vectors.iter().map(|vector| vector.iov_len).sum();
        let count = c_int::try_from(vectors.len())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        let completion = Completion::new()?;
        check(unsafe {
            rbd_aio_readv(self.image.0, vectors.as_ptr(), count, offset, completion.0)
        })?;
        // Guest RAM and its vectors must remain mapped until librbd completes.
        check(unsafe { rbd_aio_wait_for_complete(completion.0) })?;
        let result = unsafe { rbd_aio_get_return_value(completion.0) };
        if result < 0 {
            return Err(io::Error::from_raw_os_error(-result as i32));
        }
        if result as usize != expected {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        Ok(())
    }
    pub fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        let count = unsafe { rbd_write(self.image.0, offset, data.len(), data.as_ptr().cast()) };
        if count < 0 {
            return Err(io::Error::from_raw_os_error(-count as i32));
        }
        if count as usize != data.len() {
            return Err(io::Error::from(io::ErrorKind::WriteZero));
        }
        Ok(())
    }
    pub fn flush(&self) -> io::Result<()> {
        check(unsafe { rbd_flush(self.image.0) })
    }

    pub(crate) fn release_lock(&mut self) -> io::Result<()> {
        if self.locked {
            check(unsafe { rbd_lock_release(self.image.0) })?;
            self.locked = false;
        }
        Ok(())
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        // A failed flush must be reported by the VM before dropping this image.
        let _ = self.release_lock();
    }
}

pub fn inspect(uri: &str) -> Result<u64> {
    let (pool, image) = parse(uri)?;
    Pool::open(pool)?.image_size(image)
}

pub fn create(uri: &str, size: u64) -> Result<()> {
    let (pool, image) = parse(uri)?;
    let pool = Pool::open(pool)?;
    match pool.image_size(image) {
        Ok(_) => bail!("RBD image already exists"),
        Err(error)
            if error
                .root_cause()
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) => {}
        Err(error) => return Err(error).context("check existing RBD image"),
    }
    pool.create_image(image, size)
}

struct CloneOptions(Handle);

impl CloneOptions {
    fn new() -> Result<Self> {
        let mut options = ptr::null_mut();
        unsafe { rbd_image_options_create(&mut options) };
        let options = Self(options);
        // Keep the same image features as other remu-managed disks. Clone format
        // 2 allows removal of the temporary snapshot while the child retains it.
        check(unsafe {
            rbd_image_options_set_uint64(options.0, RBD_IMAGE_OPTION_FEATURES, 1 | 4)
        })?;
        check(unsafe {
            rbd_image_options_set_uint64(options.0, RBD_IMAGE_OPTION_CLONE_FORMAT, 2)
        })?;
        Ok(options)
    }
}

impl Drop for CloneOptions {
    fn drop(&mut self) {
        unsafe { rbd_image_options_destroy(self.0) };
    }
}

pub fn clone_managed(source: &str, name: &str, size: u64) -> Result<ManagedImage> {
    let source_uri = format!("rbd:remu-vm/{source}");
    let uri = format!("rbd:remu-vm/{name}");
    parse(&source_uri)?;
    parse(&uri)?;
    ensure!(source != name, "RBD clone must have a different name");
    let parent = Image::open(&source_uri)?;
    ensure!(
        parent.len <= size && size <= crate::disk::MAX_DISK && size % 512 == 0,
        "RBD clone size must be at least the source size and at most 128 GiB"
    );
    parent.flush()?;
    let pool = &parent._pool;
    let source_name = CString::new(source)?;
    let child_name = CString::new(name)?;
    let options = CloneOptions::new()?;
    let snapshot = CString::new(format!("remu-linked-{}", crate::api::random_id()?))?;
    check(unsafe { rbd_snap_create(parent.image.0, snapshot.as_ptr()) })
        .context("create RBD clone snapshot")?;
    let cloned = check(unsafe {
        rbd_clone3(
            pool.io,
            source_name.as_ptr(),
            snapshot.as_ptr(),
            pool.io,
            child_name.as_ptr(),
            options.0,
        )
    })
    .context("create linked RBD clone");
    // Ceph keeps a clone-format-2 snapshot in its trash until the last child is
    // removed, so no separate user-facing snapshot or protection is necessary.
    let snapshot_removed = check(unsafe { rbd_snap_remove(parent.image.0, snapshot.as_ptr()) })
        .context("release temporary RBD clone snapshot");
    if let Err(error) = cloned {
        snapshot_removed.with_context(|| format!("{error:#}"))?;
        return Err(error);
    }
    let finish = (|| -> Result<ManagedImage> {
        snapshot_removed?;
        if size > parent.len {
            pool.resize_image(name, size)?;
        }
        let source_boot = crate::api::Boot {
            disk: source_uri,
            ..Default::default()
        };
        let child_boot = crate::api::Boot {
            disk: uri,
            ..Default::default()
        };
        crate::boot::write_rbd_vars(&child_boot, &crate::boot::read_vars(&source_boot)?)?;
        managed_image(name)
    })();
    if finish.is_err() {
        pool.remove_image(name)
            .context("remove unfinished RBD clone")?;
        let result = unsafe { rbd_snap_remove(parent.image.0, snapshot.as_ptr()) };
        if result != -libc::ENOENT {
            check(result).context("remove unfinished RBD clone snapshot")?;
        }
        pool.remove_object(&crate::boot::rbd_vars_key(&format!("rbd:remu-vm/{name}")))?;
    }
    finish
}

#[derive(Serialize)]
pub struct ManagedImage {
    pub name: String,
    pub uri: String,
    pub supported_architectures: [crate::api::Architecture; 1],
    pub size_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
}

pub fn list_managed() -> Result<Vec<ManagedImage>> {
    let pool = Pool::open("remu-vm")?;
    pool.list_images()?
        .into_iter()
        .map(|name| {
            let image = pool.open_image(&name, false)?;
            Ok(ManagedImage {
                uri: format!("rbd:remu-vm/{name}"),
                name,
                supported_architectures: [crate::api::Architecture::X86_64],
                size_bytes: image.size()?,
                parent: image.parent()?,
            })
        })
        .collect()
}

pub fn managed_image(name: &str) -> Result<ManagedImage> {
    let uri = format!("rbd:remu-vm/{name}");
    parse(&uri)?;
    let pool = Pool::open("remu-vm")?;
    let image = pool.open_image(name, false)?;
    Ok(ManagedImage {
        name: name.into(),
        uri: uri.clone(),
        supported_architectures: [crate::api::Architecture::X86_64],
        size_bytes: image.size()?,
        parent: image.parent()?,
    })
}

pub fn resize_managed(name: &str, size: u64) -> Result<ManagedImage> {
    let uri = format!("rbd:remu-vm/{name}");
    parse(&uri)?;
    Pool::open("remu-vm")?.resize_image(name, size)?;
    managed_image(name)
}

pub(crate) fn check_managed_removable(name: &str) -> Result<()> {
    let uri = format!("rbd:remu-vm/{name}");
    parse(&uri)?;
    let pool = Pool::open("remu-vm")?;
    check_linked_clones(&pool, name, &uri)
}

fn check_linked_clones(pool: &Pool, name: &str, uri: &str) -> Result<()> {
    for other in pool.list_images()? {
        if other == name {
            continue;
        }
        let image = match pool.open_image(&other, false) {
            Ok(image) => image,
            Err(error)
                if error
                    .root_cause()
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        if image.parent()?.as_deref() == Some(uri) {
            bail!("RBD image has dependent linked clones");
        }
    }
    Ok(())
}

pub fn remove_managed(name: &str) -> Result<()> {
    let uri = format!("rbd:remu-vm/{name}");
    parse(&uri)?;
    let pool = Pool::open("remu-vm")?;
    check_linked_clones(&pool, name, &uri)?;
    pool.remove_image(name)?;
    pool.remove_object(&crate::boot::rbd_vars_key(&uri))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rbd_uri_rejects_paths_and_option_injection() {
        assert_eq!(parse("rbd:remu-vm/vm_01").unwrap(), ("remu-vm", "vm_01"));
        for invalid in [
            "rbd:remu-vm/",
            "rbd:/image",
            "rbd:pool/a/b",
            "rbd:pool/a:b",
            "rbd:pool/../x",
            "rbd:pool/a b",
        ] {
            assert!(parse(invalid).is_err(), "accepted {invalid}");
        }
    }

    #[test]
    fn live_image_round_trip_when_requested() -> Result<()> {
        let Ok(uri) = std::env::var("REMU_CEPH_TEST_IMAGE") else {
            return Ok(());
        };
        let image = Image::open(&uri)?;
        let marker = b"remu-librbd-round-trip";
        image.write(0, marker)?;
        image.flush()?;
        let mut data = vec![0; marker.len()];
        image.read(0, &mut data)?;
        ensure!(&data == marker, "RBD read did not match the write");
        let mut first = [0; 7];
        let mut second = vec![0; marker.len() - first.len()];
        let vectors = [
            libc::iovec {
                iov_base: first.as_mut_ptr().cast(),
                iov_len: first.len(),
            },
            libc::iovec {
                iov_base: second.as_mut_ptr().cast(),
                iov_len: second.len(),
            },
        ];
        // Both local buffers remain writable and alive until readv completes.
        unsafe { image.readv(0, &vectors)? };
        ensure!(
            first
                .iter()
                .chain(&second)
                .copied()
                .eq(marker.iter().copied()),
            "RBD vectored read did not match the write"
        );
        Ok(())
    }

    #[test]
    fn managed_image_round_trip_when_requested() -> Result<()> {
        if std::env::var_os("REMU_RBD_STORAGE_TEST").is_none() {
            return Ok(());
        }
        let name = format!("remu_test_{}", std::process::id());
        let uri = format!("rbd:remu-vm/{name}");
        create(&uri, 1 << 30)?;
        let result = (|| {
            ensure!(
                list_managed()?.iter().any(|image| image.name == name),
                "image absent from list"
            );
            ensure!(
                managed_image(&name)?.size_bytes == 1 << 30,
                "image size mismatch"
            );
            ensure!(
                resize_managed(&name, 2 << 30)?.size_bytes == 2 << 30,
                "resized image size mismatch"
            );
            Ok(())
        })();
        let cleanup = remove_managed(&name);
        result?;
        cleanup
    }
}
