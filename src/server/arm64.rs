//! Direct-boot ARM64 VMs using QEMU's virtual platform and software CPU emulation.
use super::{Entry, Inner};
use crate::{
    api::{Request, State, VmType},
    disk::{self, Disk},
    net,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    fs::{File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{net::UnixStream, process::CommandExt},
    },
    path::Path,
    process::{Child, Command, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

const QEMU: &str = "qemu-system-aarch64";

pub(super) fn available() -> Result<()> {
    ensure!(
        Command::new(QEMU)
            .arg("--version")
            .output()
            .context("install qemu-system-arm for ARM64 VM hosting")?
            .status
            .success(),
        "QEMU ARM64 backend unavailable"
    );
    Ok(())
}

pub(super) fn validate_request(request: &Request) -> Result<()> {
    ensure!(
        request.vm_type == VmType::Vm
            && request.snapshot_id.is_empty()
            && !request.template_disk
            && !request.snapshot_memory_clone
            && !request.service_snapshot_clone,
        "ARM64 backend does not support container VMs, snapshots, or template disks"
    );
    Ok(())
}

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

struct Qmp(BufReader<UnixStream>);

impl Qmp {
    fn connect(path: &Path, process: &mut Process) -> Result<Self> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let stream = loop {
            if let Ok(stream) = UnixStream::connect(path) {
                break stream;
            }
            if let Some(status) = process.0.try_wait()? {
                bail!("QEMU exited during startup: {status}");
            }
            ensure!(Instant::now() < deadline, "QEMU monitor startup timed out");
            thread::sleep(Duration::from_millis(10));
        };
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        stream.set_write_timeout(Some(Duration::from_secs(3)))?;
        let mut monitor = Self(BufReader::new(stream));
        ensure!(
            monitor.read()?.get("QMP").is_some(),
            "invalid QEMU monitor greeting"
        );
        monitor.execute("qmp_capabilities")?;
        Ok(monitor)
    }

    fn read(&mut self) -> Result<Value> {
        let mut line = String::new();
        ensure!(self.0.read_line(&mut line)? != 0, "QEMU monitor closed");
        Ok(serde_json::from_str(&line)?)
    }

    fn execute(&mut self, command: &str) -> Result<()> {
        writeln!(self.0.get_mut(), "{}", json!({"execute": command}))?;
        loop {
            let reply = self.read()?;
            if reply.get("return").is_some() {
                return Ok(());
            }
            if let Some(error) = reply.get("error") {
                bail!("QEMU {command}: {error}");
            }
        }
    }
}

fn nonblocking(file: &impl AsRawFd) -> io::Result<()> {
    let fd = file.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn drain_serial(entry: &Entry, serial: &mut impl Read) -> Result<()> {
    let mut output = [0u8; 4096];
    for _ in 0..64 {
        match serial.read(&mut output) {
            Ok(0) => break,
            Ok(n) => entry.output(&output[..n]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

pub(super) fn work(
    inner: &Inner,
    entry: &Entry,
    request: Request,
    lans: Vec<Arc<net::LanPort>>,
    _runtime: &tokio::runtime::Handle,
) -> Result<()> {
    ensure!(lans.is_empty(), "ARM64 VM networking is not implemented");
    let boot = request.boot.context("missing ARM64 boot configuration")?;
    let volumes = inner.store.root.join("volumes");
    let disk = if boot.disk.is_empty() {
        None
    } else {
        let path = Path::new(&boot.disk);
        ensure!(
            !disk::overlay::is_overlay(&volumes, path),
            "ARM64 requires a plain RAW disk"
        );
        let disk = Disk::open(path, boot.create_disk_gib)?;
        disk.protect_writable_base(&volumes)?;
        Some(disk)
    };
    if let Some(disk) = &disk {
        let mut state = entry.state.lock().unwrap();
        state.info.disk_bytes = Some(disk.len);
        state.info.disk_allocated_bytes = disk.allocated_bytes()?;
    }
    loop {
        if entry.state.lock().unwrap().info.state == State::Stopping {
            return Ok(());
        }
        let monitor_dir = tempfile::tempdir_in("/tmp")?;
        let monitor_path = monitor_dir.path().join("qmp");
        let mut command = Command::new(QEMU);
        command
            .args([
                "-machine",
                "virt,accel=tcg",
                "-cpu",
                "cortex-a57",
                "-nodefaults",
                "-display",
                "none",
                "-serial",
                "stdio",
                "-monitor",
                "none",
                "-nic",
                "none",
                "-S",
            ])
            .arg("-qmp")
            .arg(format!(
                "unix:{},server=on,wait=off",
                monitor_path.display()
            ))
            .arg("-smp")
            .arg(boot.cpus.to_string())
            .arg("-m")
            .arg(boot.memory_mib.to_string())
            .arg("-kernel")
            .arg(&boot.kernel)
            .arg("-append")
            .arg(format!("console=ttyAMA0 {}", boot.append))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        if !boot.initrd.is_empty() {
            command.arg("-initrd").arg(&boot.initrd);
        }
        if request.exit_on_reboot {
            command.arg("-no-reboot");
        }
        let disk_path = disk
            .as_ref()
            .map(|disk| format!("/proc/self/fd/{}", disk.raw_file().as_raw_fd()));
        // Reopen the locked inode for QEMU. Its OFD block locks must belong
        // to fresh file descriptions so they are released before a VM reboot.
        // QEMU also needs a read-only descriptor for its block format probe.
        let writable_disk = disk_path
            .as_ref()
            .map(|path| OpenOptions::new().read(true).write(true).open(path))
            .transpose()?;
        let readonly_disk = disk_path.as_ref().map(File::open).transpose()?;
        let disk_fd = writable_disk.as_ref().map(AsRawFd::as_raw_fd);
        let readonly_fd = readonly_disk.as_ref().map(AsRawFd::as_raw_fd);
        if let Some(fd) = disk_fd {
            command
                .arg("-add-fd")
                .arg(format!("fd={fd},set=1"))
                .arg("-add-fd")
                .arg(format!("fd={},set=1", readonly_fd.unwrap()))
                .args([
                    "-drive",
                    "file=/dev/fdset/1,format=raw,if=none,id=bootdisk",
                    "-device",
                    "virtio-blk-device,drive=bootdisk",
                ]);
        }
        let parent = unsafe { libc::getpid() };
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    return Err(io::Error::from_raw_os_error(libc::ECHILD));
                }
                for fd in [disk_fd, readonly_fd].into_iter().flatten() {
                    if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let mut process = Process(command.spawn().context("start ARM64 QEMU")?);
        let mut serial_out = process.0.stdout.take().context("missing QEMU console")?;
        let mut serial_in = process
            .0
            .stdin
            .take()
            .context("missing QEMU console input")?;
        nonblocking(&serial_out)?;
        nonblocking(&serial_in)?;
        let mut monitor =
            Qmp::connect(&monitor_path, &mut process).context("initialize QEMU monitor")?;
        {
            let mut state = entry.state.lock().unwrap();
            if state.info.state == State::Stopping {
                return Ok(());
            }
            monitor.execute("cont")?;
            state.info.state = State::Running;
            entry.changed.notify_all();
        }
        let reboot = loop {
            drain_serial(entry, &mut serial_out)?;
            if let Some(status) = process.0.try_wait()? {
                drain_serial(entry, &mut serial_out)?;
                ensure!(status.success(), "QEMU exited: {status}");
                return Ok(());
            }
            let mut state = entry.state.lock().unwrap();
            if state.info.state == State::Stopping || state.reboot_requested {
                let reboot = state.reboot_requested && state.info.state != State::Stopping;
                state.reboot_requested = false;
                drop(state);
                let _ = monitor.execute("quit");
                let deadline = Instant::now() + Duration::from_secs(3);
                while process.0.try_wait()?.is_none() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(10));
                }
                break reboot;
            }
            match state.info.state {
                State::Pausing => {
                    monitor.execute("stop")?;
                    state.info.state = State::Paused;
                    entry.changed.notify_all();
                }
                State::Resuming => {
                    monitor.execute("cont")?;
                    state.info.state = State::Running;
                    entry.changed.notify_all();
                }
                State::Running => {
                    if let Some(input) = state.input.front_mut() {
                        match serial_in.write(input) {
                            Ok(n) => {
                                input.drain(..n);
                                if input.is_empty() {
                                    state.input.pop_front();
                                }
                                state.input_size -= n;
                            }
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
                            Err(error) => return Err(error.into()),
                        }
                    }
                }
                _ => (),
            }
            drop(state);
            thread::park_timeout(Duration::from_millis(10));
        };
        drop(process);
        if !reboot {
            return Ok(());
        }
    }
}
