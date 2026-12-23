//! Local CUDA worker transport. The guest pins a staging region in its normal
//! RAM. The worker maps the same pages in a contiguous host virtual range.
use super::{HEADER, MAX_MESSAGE};
use crate::{
    boot::{le32, le64, p32},
    memory::Memory,
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeSet,
    fs::File,
    io::{Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd, RawFd},
        unix::{fs::PermissionsExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Mutex, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const CUDA_VERSION: u32 = 4;
const STAGING_SETUP: u32 = 22;
const HOST_SAVE: u32 = 0x10000;
const HOST_RESTORE: u32 = 0x10001;
const STAGING_SIZE: usize = (32 << 20) + (64 << 10);
const PAGE: usize = 4096;
const STAGING_PAGES: usize = STAGING_SIZE / PAGE;

pub(super) fn worker_path() -> Option<PathBuf> {
    std::env::var_os("REMU_CUDA_PROXY_WORKER").map(PathBuf::from)
}

pub(super) fn snapshot_available() -> bool {
    worker_path().is_some() && std::env::var_os("REMU_CUDA_COLD_SNAPSHOT").as_deref() == Some("1".as_ref())
}

pub(super) fn available(path: &Path) -> Result<()> {
    let meta = path
        .metadata()
        .with_context(|| format!("CUDA worker {}", path.display()))?;
    ensure!(
        meta.is_file() && meta.permissions().mode() & 0o111 != 0,
        "CUDA worker must be an executable file"
    );
    match probe(path) {
        Probe::Failed(reason) => anyhow::bail!("CUDA device discovery: {reason}"),
        _ => Ok(()),
    }
}

#[derive(Clone)]
enum Probe {
    Legacy,
    Available(crate::gpu::CudaInventory),
    Failed(String),
}

static PROBE: Mutex<Option<(PathBuf, Instant, Probe)>> = Mutex::new(None);

fn probe(path: &Path) -> Probe {
    let mut cached = PROBE.lock().unwrap();
    if let Some((cached_path, observed, result)) = cached.as_ref()
        && cached_path == path
        && (!matches!(result, Probe::Failed(_)) || observed.elapsed() < Duration::from_secs(30))
    {
        return result.clone();
    }
    let result = probe_worker(path).unwrap_or_else(|error| Probe::Failed(format!("{error:#}")));
    *cached = Some((path.to_owned(), Instant::now(), result.clone()));
    result
}

fn probe_worker(path: &Path) -> Result<Probe> {
    let output = tempfile::tempfile()?;
    let mut child = Command::new(path)
        .arg("--probe")
        .stdin(Stdio::null())
        .stdout(Stdio::from(output.try_clone()?))
        .stderr(Stdio::null())
        .spawn()
        .context("start CUDA worker probe")?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("worker probe timed out");
        }
        thread::sleep(Duration::from_millis(20));
    };
    // Existing worker releases only accept --worker and exit with code 2.
    if status.code() == Some(2) {
        return Ok(Probe::Legacy);
    }
    ensure!(status.success(), "worker probe failed: {status}");
    use std::io::{Seek, SeekFrom};
    let mut output = output;
    output.seek(SeekFrom::Start(0))?;
    let inventory: crate::gpu::CudaInventory = serde_json::from_reader(output.take(64 << 10))?;
    ensure!(!inventory.devices.is_empty(), "no CUDA devices");
    Ok(Probe::Available(inventory))
}

pub(super) fn inventory(path: &Path) -> Option<crate::gpu::CudaInventory> {
    match probe(path) {
        Probe::Available(inventory) => Some(inventory),
        _ => None,
    }
}

/// Translate guest page addresses into offsets of the RAM memfd. Only ordinary
/// RAM, page-aligned offsets and distinct pages are accepted.
fn staging_offsets(memory: &Memory, body: &[u8]) -> Result<Vec<u64>> {
    ensure!(
        body.len() == 8 + STAGING_PAGES * 8 && le64(body, 0) == STAGING_SIZE as u64,
        "invalid CUDA staging page list"
    );
    let mut offsets = Vec::with_capacity(STAGING_PAGES);
    let mut seen = BTreeSet::new();
    for page in body[8..].chunks_exact(8) {
        let gpa = le64(page, 0);
        ensure!(
            gpa.is_multiple_of(PAGE as u64),
            "unaligned CUDA staging page"
        );
        let offset = memory
            .offset(gpa, PAGE)
            .context("CUDA staging page outside RAM")?;
        ensure!(
            offset.is_multiple_of(PAGE) && seen.insert(offset),
            "invalid CUDA staging page offset"
        );
        offsets.push(offset as u64);
    }
    Ok(offsets)
}

/// Pass the guest RAM memfd over the child's private AF_UNIX socketpair.
fn send_fd(stream: &UnixStream, fd: RawFd) -> Result<()> {
    let mut byte = 0u8;
    let mut iov = libc::iovec {
        iov_base: (&mut byte as *mut u8).cast(),
        iov_len: 1,
    };
    let mut control = [0usize; 8];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = unsafe { libc::CMSG_SPACE(size_of::<libc::c_int>() as u32) } as usize;
    unsafe {
        let header = libc::CMSG_FIRSTHDR(&msg);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(size_of::<libc::c_int>() as u32) as usize;
        libc::CMSG_DATA(header)
            .cast::<libc::c_int>()
            .write_unaligned(fd);
        if libc::sendmsg(stream.as_raw_fd(), &msg, libc::MSG_NOSIGNAL) != 1 {
            return Err(std::io::Error::last_os_error()).context("pass VM RAM to CUDA worker");
        }
    }
    Ok(())
}

struct Worker {
    stream: UnixStream,
    lifetime: Option<mpsc::Sender<()>>,
    supervisor: Option<JoinHandle<()>>,
}

impl Worker {
    fn start(path: &Path, ram: RawFd, offsets: &[u64]) -> Result<Self> {
        let (stream, child_socket) =
            UnixStream::pair().context("create local CUDA worker channel")?;
        stream.set_read_timeout(Some(Duration::from_secs(120)))?;
        stream.set_write_timeout(Some(Duration::from_secs(120)))?;
        let input: OwnedFd = child_socket.into();
        // KVM vCPU threads are recreated after a pause. Launch from a session
        // supervisor that survives those pauses so the worker's parent-death
        // signal cannot destroy live GPU state during a VM snapshot.
        let (started, startup) = mpsc::sync_channel(1);
        let (lifetime, shutdown) = mpsc::channel();
        let path = path.to_owned();
        let supervisor = thread::Builder::new().name("remu-cuda-worker".into()).spawn(move || {
            match Command::new(path).arg("--worker").stdin(Stdio::from(input)).stdout(Stdio::null()).spawn() {
                Ok(mut child) => {
                    if started.send(Ok(())).is_ok() { let _ = shutdown.recv(); }
                    let _ = child.kill();
                    let _ = child.wait();
                }
                Err(error) => { let _ = started.send(Err(error)); }
            }
        }).context("start CUDA session supervisor")?;
        let mut worker = Self { stream, lifetime: Some(lifetime), supervisor: Some(supervisor) };
        startup.recv().context("CUDA supervisor startup")?.context("spawn local CUDA worker")?;
        send_fd(&worker.stream, ram)?;
        let mut pages = Vec::with_capacity(offsets.len() * 8);
        for offset in offsets {
            pages.extend_from_slice(&offset.to_le_bytes());
        }
        worker
            .stream
            .write_all(&pages)
            .context("send CUDA staging page offsets")?;
        let mut ready = [0xff];
        worker
            .stream
            .read_exact(&mut ready)
            .context("initialize local CUDA worker")?;
        ensure!(ready == [0], "CUDA worker failed to initialize");
        Ok(worker)
    }

    fn exchange(&mut self, packet: &mut [u8]) -> Result<()> {
        let command = le32(packet, 0);
        let size = le32(packet, 4);
        self.stream.write_all(packet)?;
        self.stream.read_exact(packet)?;
        ensure!(
            le32(packet, 0) == command
                && le32(packet, 4) == size
                && le32(packet, 12) == CUDA_VERSION,
            "invalid CUDA worker reply"
        );
        Ok(())
    }

    fn snapshot(&mut self, command: u32, file: &File) -> Result<()> {
        let mut packet = [0u8; HEADER];
        p32(&mut packet, 0, command);
        p32(&mut packet, 12, CUDA_VERSION);
        self.stream.write_all(&packet)?;
        send_fd(&self.stream, file.as_raw_fd())?;
        self.stream.read_exact(&mut packet)?;
        ensure!(le32(&packet, 0) == command && le32(&packet, 4) == 0 && le32(&packet, 12) == CUDA_VERSION,
            "invalid CUDA snapshot reply");
        ensure!(le32(&packet, 8) == 0, "CUDA snapshot command {command:#x} failed: {}", le32(&packet, 8));
        Ok(())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
        // A timed-out CUDA call might still be running. Reap it before the
        // guest driver unpins the staging pages.
        self.lifetime.take();
        if let Some(supervisor) = self.supervisor.take() { let _ = supervisor.join(); }
    }
}

pub(crate) struct Proxy {
    path: PathBuf,
    worker: Option<Worker>,
    failed: bool,
    offsets: Vec<u64>,
}

impl Proxy {
    pub(super) fn new(path: PathBuf) -> Result<Self> {
        Ok(Self {
            path: path.canonicalize()?,
            worker: None,
            failed: false,
            offsets: Vec::new(),
        })
    }

    pub(super) fn reset(&mut self) {
        self.worker = None;
        self.failed = false;
        self.offsets.clear();
    }

    pub(super) fn snapshot_offsets(&self) -> Result<&[u64]> {
        ensure!(!self.failed, "CUDA worker failed before snapshot");
        Ok(&self.offsets)
    }

    pub(super) fn save_snapshot(&mut self, file: &File) -> Result<()> {
        if let Some(worker) = self.worker.as_mut() {
            worker.snapshot(HOST_SAVE, file)?;
        }
        Ok(())
    }

    pub(super) fn restore_snapshot(&mut self, file: &File, memory: &Memory, offsets: Vec<u64>) -> Result<()> {
        ensure!(self.worker.is_none() && !self.failed, "CUDA worker already initialized");
        if offsets.is_empty() { return Ok(()); }
        ensure!(offsets.len() == STAGING_PAGES, "invalid CUDA snapshot staging page count");
        let mut seen = BTreeSet::new();
        for offset in &offsets {
            ensure!(*offset % PAGE as u64 == 0 && *offset <= (memory.len - PAGE) as u64 && seen.insert(*offset),
                "invalid CUDA snapshot staging offset");
        }
        let fd = memory.shared_fd().context("CUDA restore requires shared guest RAM")?;
        let mut worker = Worker::start(&self.path, fd, &offsets)?;
        worker.snapshot(HOST_RESTORE, file)?;
        self.worker = Some(worker);
        self.offsets = offsets;
        Ok(())
    }

    pub(super) fn request(&mut self, packet: &mut [u8], memory: &Memory) {
        let command = le32(packet, 0);
        let size = le32(packet, 4) as usize;
        let version = le32(packet, 12);
        let status = if command == 0
            && size == 0
            && packet.len() == HEADER
            && (version == 1 || version == CUDA_VERSION)
        {
            self.reset();
            0
        } else if command >= HOST_SAVE || version != CUDA_VERSION
            || packet.len() > MAX_MESSAGE
            || size != packet.len() - HEADER
        {
            -libc::EINVAL
        } else if self.failed {
            -libc::EIO
        } else if command == STAGING_SETUP {
            if self.worker.is_some() {
                -libc::EBUSY
            } else {
                match staging_offsets(memory, &packet[HEADER..]) {
                    Ok(offsets) => {
                        let worker = memory
                            .shared_fd()
                            .context("CUDA requires shared guest RAM")
                            .and_then(|fd| Worker::start(&self.path, fd, &offsets));
                        match worker {
                            Ok(worker) => {
                                self.worker = Some(worker);
                                self.offsets = offsets;
                                0
                            }
                            Err(error) => {
                                eprintln!("CUDA worker setup: {error:#}");
                                self.failed = true;
                                -libc::EIO
                            }
                        }
                    }
                    Err(error) => {
                        eprintln!("CUDA staging setup: {error:#}");
                        -libc::EINVAL
                    }
                }
            }
        } else if let Some(worker) = self.worker.as_mut() {
            match worker.exchange(packet) {
                Ok(()) => return,
                Err(error) => {
                    eprintln!("CUDA worker transport: {error:#}");
                    self.worker = None;
                    self.failed = true;
                    -libc::EIO
                }
            }
        } else {
            -libc::ENODEV
        };
        packet[HEADER..].fill(0);
        p32(packet, 0, command);
        p32(packet, 4, size as u32);
        p32(packet, 8, status as u32);
        p32(packet, 12, version);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boot::p64;

    #[test]
    fn worker_probe_supports_inventory_and_legacy_workers() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let worker = dir.path().join("worker");
        let script = r#"#!/bin/sh
printf '%s\n' '{"driver_version":10020,"devices":[{"name":"NVIDIA Tegra X1","total_memory_bytes":4154986496,"compute_capability":"5.3","integrated":true}]}'
"#;
        std::fs::write(&worker, script)?;
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o700))?;
        match probe_worker(&worker)? {
            Probe::Available(inventory) => {
                assert_eq!(inventory.driver_version, 10020);
                assert_eq!(inventory.devices[0].name, "NVIDIA Tegra X1");
                assert!(inventory.devices[0].integrated);
            }
            _ => panic!("expected CUDA inventory"),
        }
        std::fs::write(&worker, "#!/bin/sh\nexit 2\n")?;
        assert!(matches!(probe_worker(&worker)?, Probe::Legacy));
        std::fs::write(&worker, "#!/bin/sh\nexit 1\n")?;
        assert!(probe_worker(&worker).is_err());
        Ok(())
    }

    #[test]
    fn staging_requires_distinct_valid_ram_pages() -> Result<()> {
        let memory = Memory::new_shared(64 << 20, &[])?;
        let mut body = vec![0; 8 + STAGING_PAGES * 8];
        p64(&mut body, 0, STAGING_SIZE as u64);
        for i in 0..STAGING_PAGES {
            p64(&mut body, 8 + i * 8, (2 << 20) + (i * PAGE) as u64);
        }
        let offsets = staging_offsets(&memory, &body)?;
        assert_eq!(offsets[0], 2 << 20);
        p64(&mut body, 16, 2 << 20);
        assert!(staging_offsets(&memory, &body).is_err());
        p64(&mut body, 16, 128 << 30);
        assert!(staging_offsets(&memory, &body).is_err());
        Ok(())
    }
}
