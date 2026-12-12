//! Run explicitly on a node with the dedicated CephFS keyring.
use anyhow::Context as _;
use remu::cephfs::CephFs;
use remu::cephfs_virtio::Worker;
use std::{
    ffi::CString,
    fs::File,
    io::{self, Cursor, Read, Write},
    time::Duration,
};
use vhost::{VhostBackend, vhost_user::Frontend};
use virtiofsd::filesystem::{
    Context, DirectoryIterator, Extensions, FileSystem, ZeroCopyReader, ZeroCopyWriter,
};

struct Input(Cursor<Vec<u8>>);
impl Read for Input {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}
impl ZeroCopyReader for Input {
    fn read_to(
        &mut self,
        _: &File,
        _: usize,
        _: u64,
        _: Option<virtiofsd::oslib::WritevFlags>,
    ) -> io::Result<usize> {
        unreachable!()
    }
}
struct Output(Vec<u8>);
impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl ZeroCopyWriter for Output {
    fn write_from(&mut self, _: &File, _: usize, _: u64) -> io::Result<usize> {
        unreachable!()
    }
}

#[test]
#[ignore = "requires a live CephFS cluster and dedicated client keyring"]
fn inode_io_and_cross_client_visibility() -> anyhow::Result<()> {
    let a = CephFs::connect().context("connect a")?;
    let b = CephFs::connect().context("connect b")?;
    let context = Context {
        uid: 1000,
        gid: 1000,
        pid: std::process::id() as _,
    };
    let name = CString::new(format!("remu-live-{}", std::process::id()))?;
    let renamed = CString::new(format!("remu-renamed-{}", std::process::id()))?;
    let content = b"cephfs in-process write/read";
    let (entry, fh, _) = a
        .create(
            context,
            1,
            &name,
            0o100600,
            false,
            (libc::O_CREAT | libc::O_RDWR) as _,
            0,
            Extensions::default(),
        )
        .context("create")?;
    let fh = fh.unwrap();
    assert_eq!(
        a.write(
            context,
            entry.inode,
            fh,
            Input(Cursor::new(content.to_vec())),
            content.len() as _,
            0,
            None,
            false,
            false,
            0
        )
        .context("write")?,
        content.len()
    );
    a.fsync(context, entry.inode, false, fh).context("fsync")?;
    a.release(context, entry.inode, 0, fh, false, false, None)
        .context("release")?;
    let appended = b"+append";
    let (append_fh, _) = a.open(
        context,
        entry.inode,
        false,
        (libc::O_WRONLY | libc::O_APPEND) as _,
    )?;
    let append_fh = append_fh.unwrap();
    assert_eq!(
        a.write(
            context,
            entry.inode,
            append_fh,
            Input(Cursor::new(appended.to_vec())),
            appended.len() as _,
            0,
            None,
            false,
            false,
            0
        )?,
        appended.len()
    );
    a.release(context, entry.inode, 0, append_fh, false, false, None)?;
    let expected = [content.as_slice(), appended.as_slice()].concat();
    let other = b.lookup(context, 1, &name).context("lookup b")?;
    let (fh, _) = b
        .open(context, other.inode, false, libc::O_RDONLY as _)
        .context("open b")?;
    let fh = fh.unwrap();
    let mut output = Output(Vec::new());
    assert_eq!(
        b.read(
            context,
            other.inode,
            fh,
            &mut output,
            expected.len() as _,
            0,
            None,
            0
        )
        .context("read b")?,
        expected.len()
    );
    assert_eq!(output.0, expected);
    b.release(context, other.inode, 0, fh, false, false, None)?;
    a.rename(context, 1, &name, 1, &renamed, 0)?;
    b.lookup(context, 1, &renamed)?;
    let (dir, _) = b.opendir(context, 1, 0)?;
    let dir = dir.unwrap();
    let mut entries = b.readdir(context, 1, dir, 4096, 0)?;
    let mut found = false;
    while let Some(entry) = entries.next() {
        if entry.name == renamed.as_c_str() {
            found = true;
            break;
        }
    }
    assert!(found);
    b.releasedir(context, 1, 0, dir)?;
    a.unlink(context, 1, &renamed)?;
    a.forget(context, entry.inode, 1);
    b.forget(context, other.inode, 1);
    Ok(())
}

#[test]
#[ignore = "requires a live CephFS cluster and dedicated client keyring"]
fn in_process_vhost_connection() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let socket = directory.path().join("cephfs.sock");
    let worker = Worker::start(&socket)?;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let frontend = loop {
        if let Ok(frontend) = Frontend::connect(&socket, 2) {
            break frontend;
        }
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "backend did not listen"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    frontend.set_owner()?;
    assert_ne!(frontend.get_features()? & (1 << 32), 0);
    drop(frontend);
    drop(worker);
    Ok(())
}

#[test]
#[ignore = "requires a live CephFS cluster and dedicated client keyring"]
fn restricted_root_stays_inside_export() -> anyhow::Result<()> {
    let fs = CephFs::connect()?;
    let ctx = Context {
        uid: 1000,
        gid: 1000,
        pid: 1,
    };
    let root = fs.getattr(ctx, 1, None)?.0.st_ino;
    match fs.lookup(ctx, 1, c"..") {
        Ok(parent) => {
            assert_eq!(parent.attr.st_ino, root, "CephFS mount escaped /vm-shared");
            fs.forget(ctx, parent.inode, 1);
        }
        Err(error) => assert!(matches!(
            error.raw_os_error(),
            Some(libc::EACCES | libc::EPERM | libc::ENOENT)
        )),
    }
    Ok(())
}
