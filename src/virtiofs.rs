use crate::{
    boot::{p16, p32, p64},
    memory::Memory,
};
use anyhow::{Context, Result, ensure};
use kvm_bindings::kvm_msi;
use kvm_ioctls::{IoEventAddress, NoDatamatch, VmFd};
use std::{
    fs,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use vhost::{
    VhostBackend, VhostUserMemoryRegionInfo, VringConfigData,
    vhost_user::{Frontend, VhostUserFrontend, message::VhostUserProtocolFeatures},
};
use vmm_sys_util::eventfd::EventFd;

pub const NAME: &str = "remu-share";
pub const MOUNT: &str = "/var/lib/remu/cephfs/remu-share";
pub const EXPORT: &str = "/var/lib/remu/cephfs/remu-share/vm-shared";
const DAEMON: &str = "/usr/libexec/virtiofsd";
const VERSION_1: u64 = 1 << 32;
const INDIRECT: u64 = 1 << 28;
const EVENT_IDX: u64 = 1 << 29;
const PROTOCOL: u64 = 1 << 30;
const QUEUES: usize = 2;
const QUEUE_MAX: u16 = 256;
const MSIX_VECTORS: usize = 3;

#[derive(Clone, Copy)]
struct Queue {
    size: u16,
    enabled: bool,
    desc: u64,
    avail: u64,
    used: u64,
}

impl Default for Queue {
    fn default() -> Self {
        Self {
            size: QUEUE_MAX,
            enabled: false,
            desc: 0,
            avail: 0,
            used: 0,
        }
    }
}

struct Msix {
    vm: Option<Arc<VmFd>>,
    control: u16,
    config_vector: u16,
    queue_vectors: [u16; QUEUES],
    table: [[u8; 16]; MSIX_VECTORS],
    pending: u8,
}

impl Default for Msix {
    fn default() -> Self {
        let mut table = [[0; 16]; MSIX_VECTORS];
        for entry in &mut table {
            entry[12] = 1;
        }
        Self {
            vm: None,
            control: 2,
            config_vector: u16::MAX,
            queue_vectors: [u16::MAX; QUEUES],
            table,
            pending: 0,
        }
    }
}

impl Msix {
    fn enabled(&self) -> bool {
        self.control & 0x8000 != 0
    }

    fn send(&mut self, vector: usize) {
        if vector >= MSIX_VECTORS {
            return;
        }
        if self.control & 0x4000 != 0 || self.table[vector][12] & 1 != 0 {
            self.pending |= 1 << vector;
            return;
        }
        let Some(vm) = &self.vm else {
            self.pending |= 1 << vector;
            return;
        };
        let entry = &self.table[vector];
        let msi = kvm_msi {
            address_lo: u32::from_le_bytes(entry[0..4].try_into().unwrap()),
            address_hi: u32::from_le_bytes(entry[4..8].try_into().unwrap()),
            data: u32::from_le_bytes(entry[8..12].try_into().unwrap()),
            ..Default::default()
        };
        if let Err(error) = vm.signal_msi(msi) {
            eprintln!("VirtIO-fs MSI-X vector {vector} delivery failed: {error}");
            self.pending |= 1 << vector;
        }
    }

    fn flush(&mut self) {
        if !self.enabled() {
            return;
        }
        let pending = std::mem::take(&mut self.pending);
        for vector in 0..MSIX_VECTORS {
            if pending & (1 << vector) != 0 {
                self.send(vector);
            }
        }
    }

    fn notify(&mut self, queue: usize) -> bool {
        if !self.enabled() {
            return false;
        }
        self.send(self.queue_vectors[queue] as usize);
        true
    }
}

pub struct VirtioFs {
    frontend: Frontend,
    _daemon: Daemon,
    _directory: tempfile::TempDir,
    kick: [EventFd; QUEUES],
    call: [EventFd; QUEUES],
    stop: EventFd,
    watcher: Option<thread::JoinHandle<()>>,
    wake: Arc<Mutex<Option<thread::Thread>>>,
    pending: Arc<AtomicBool>,
    msix: Arc<Mutex<Msix>>,
    backend_features: u64,
    guest_features: u64,
    feature_select: u32,
    driver_feature_select: u32,
    selected: u16,
    queues: [Queue; QUEUES],
    status: u8,
    interrupt: bool,
    active: bool,
    ioevent_base: Option<u64>,
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub fn available() -> Result<()> {
    let mounts = fs::read_to_string("/proc/self/mountinfo")?;
    ensure!(
        mounts.lines().any(|line| {
            let Some((location, fs)) = line.split_once(" - ") else {
                return false;
            };
            location.split_whitespace().nth(4) == Some(MOUNT)
                && fs.split_whitespace().next() == Some("ceph")
        }),
        "CephFS is not mounted at {MOUNT}"
    );
    ensure!(
        Path::new(EXPORT).is_dir(),
        "CephFS export {EXPORT} is unavailable"
    );
    ensure!(
        Path::new(DAEMON).exists(),
        "install the virtiofsd package on this node"
    );
    Ok(())
}

impl VirtioFs {
    pub fn new(memory: &Memory) -> Result<Self> {
        available()?;
        ensure!(
            memory.shared_fd().is_some(),
            "VirtIO-fs requires shared guest RAM"
        );
        let directory = tempfile::Builder::new().prefix("remu-vfs-").tempdir()?;
        let socket = directory.path().join("daemon.sock");
        let mut daemon = Daemon(
            Command::new(DAEMON)
                .arg("--socket-path")
                .arg(&socket)
                .arg("--shared-dir")
                .arg(EXPORT)
                .arg("--sandbox")
                .arg("none")
                .arg("--cache")
                .arg("never")
                .arg("--log-level")
                .arg("warn")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .context("start virtiofsd")?,
        );
        let frontend = connect(&socket, &mut daemon.0)?;
        frontend.set_owner().context("virtiofsd SET_OWNER")?;
        let backend_features = frontend.get_features().context("virtiofsd GET_FEATURES")?;
        ensure!(
            backend_features & VERSION_1 != 0 && backend_features & PROTOCOL != 0,
            "virtiofsd lacks modern VirtIO or vhost-user protocol features"
        );
        let kick = [
            EventFd::new(libc::EFD_NONBLOCK)?,
            EventFd::new(libc::EFD_NONBLOCK)?,
        ];
        let call = [
            EventFd::new(libc::EFD_NONBLOCK)?,
            EventFd::new(libc::EFD_NONBLOCK)?,
        ];
        let stop = EventFd::new(libc::EFD_NONBLOCK)?;
        let pending = Arc::new(AtomicBool::new(false));
        let msix = Arc::new(Mutex::new(Msix::default()));
        let wake = Arc::new(Mutex::new(None::<thread::Thread>));
        let calls = [call[0].try_clone()?, call[1].try_clone()?];
        let stop_clone = stop.try_clone()?;
        let watcher = thread::Builder::new()
            .name("remu-virtiofs-irq".into())
            .spawn({
                let pending = Arc::clone(&pending);
                let msix = Arc::clone(&msix);
                let wake = Arc::clone(&wake);
                move || watch(calls, stop_clone, pending, msix, wake)
            })?;
        Ok(Self {
            frontend,
            _daemon: daemon,
            _directory: directory,
            kick,
            call,
            stop,
            watcher: Some(watcher),
            wake,
            pending,
            msix,
            backend_features,
            guest_features: 0,
            feature_select: 0,
            driver_feature_select: 0,
            selected: 0,
            queues: [Queue::default(); QUEUES],
            status: 0,
            interrupt: false,
            active: false,
            ioevent_base: None,
        })
    }

    /// Route queue notifications directly from KVM to virtiofsd's eventfds.
    /// The PCI BAR can be moved or disabled by the guest, so keep registrations
    /// in step with the current mapping instead of pinning the first address.
    pub fn sync_ioevents(&mut self, vm: &VmFd, base: Option<u64>) -> Result<()> {
        let base = base.filter(|_| self.active);
        if self.ioevent_base == base {
            return Ok(());
        }
        if let Some(old) = self.ioevent_base.take() {
            for i in 0..QUEUES {
                vm.unregister_ioevent(
                    &self.kick[i],
                    &IoEventAddress::Mmio(old + 0x1000 + (i * 4) as u64),
                    NoDatamatch,
                )?;
            }
        }
        if let Some(base) = base {
            for i in 0..QUEUES {
                if let Err(error) = vm.register_ioevent(
                    &self.kick[i],
                    &IoEventAddress::Mmio(base + 0x1000 + (i * 4) as u64),
                    NoDatamatch,
                ) {
                    for previous in 0..i {
                        let _ = vm.unregister_ioevent(
                            &self.kick[previous],
                            &IoEventAddress::Mmio(base + 0x1000 + (previous * 4) as u64),
                            NoDatamatch,
                        );
                    }
                    return Err(error).context("register VirtIO-fs KVM ioeventfd");
                }
            }
        }
        self.ioevent_base = base;
        Ok(())
    }

    pub fn set_waker(&self, worker: thread::Thread) {
        *self.wake.lock().unwrap() = Some(worker);
    }

    pub fn attach_vm(&mut self, vm: Arc<VmFd>) {
        self.msix.lock().unwrap().vm = Some(vm);
    }

    pub fn set_msix_control(&mut self, control: u16) {
        let mut msix = self.msix.lock().unwrap();
        if msix.control == control {
            return;
        }
        msix.control = control;
        if msix.enabled() {
            self.interrupt = false;
            msix.flush();
        }
    }

    pub fn msix_enabled(&self) -> bool {
        self.msix.lock().unwrap().enabled()
    }

    pub fn poll(&mut self) {
        if self.pending.swap(false, Ordering::AcqRel) {
            self.interrupt = true;
        }
    }

    pub fn interrupt(&self) -> bool {
        self.interrupt
    }

    pub fn mmio(
        &mut self,
        offset: usize,
        data: &mut [u8],
        write: bool,
        memory: &Memory,
    ) -> Result<()> {
        match offset {
            0x0000..=0x003f => self.common(offset, data, write, memory),
            0x1000..=0x1fff => {
                if write && self.active && data.len() >= 2 {
                    let index = (offset - 0x1000) / 4;
                    if index < QUEUES {
                        self.kick[index].write(1)?;
                    }
                }
                if !write {
                    data.fill(0);
                }
                Ok(())
            }
            0x2000..=0x2fff => {
                if !write {
                    data.fill(0);
                    if offset == 0x2000 && !data.is_empty() {
                        data[0] = if self.msix_enabled() {
                            0
                        } else {
                            u8::from(std::mem::take(&mut self.interrupt))
                        };
                    }
                }
                Ok(())
            }
            0x3000..=0x3fff => {
                if !write {
                    let mut config = [0; 40];
                    config[..NAME.len()].copy_from_slice(NAME.as_bytes());
                    p32(&mut config, 36, 1);
                    for (i, byte) in data.iter_mut().enumerate() {
                        *byte = config.get(offset - 0x3000 + i).copied().unwrap_or(0);
                    }
                }
                Ok(())
            }
            0x4000..=0x5fff => {
                let mut msix = self.msix.lock().unwrap();
                for (i, byte) in data.iter_mut().enumerate() {
                    let at = offset + i;
                    if (0x4000..0x4030).contains(&at) {
                        let vector = (at - 0x4000) / 16;
                        let field = (at - 0x4000) % 16;
                        if write {
                            msix.table[vector][field] = *byte;
                        } else {
                            *byte = msix.table[vector][field];
                        }
                    } else if !write {
                        *byte = if at == 0x5000 { msix.pending } else { 0 };
                    }
                }
                if write {
                    msix.flush();
                }
                Ok(())
            }
            _ => {
                if !write {
                    data.fill(0xff);
                }
                Ok(())
            }
        }
    }

    fn common(
        &mut self,
        offset: usize,
        data: &mut [u8],
        write: bool,
        memory: &Memory,
    ) -> Result<()> {
        if write {
            let mut value = [0; 8];
            value[..data.len()].copy_from_slice(data);
            let value = u64::from_le_bytes(value);
            let queue = self.queues.get_mut(self.selected as usize);
            match (offset, data.len()) {
                (0x00, 4) => self.feature_select = value as u32,
                (0x10, 2) => self.msix.lock().unwrap().config_vector = value as u16,
                (0x08, 4) => self.driver_feature_select = value as u32,
                (0x0c, 4) if self.status & 8 == 0 => {
                    if self.driver_feature_select < 2 {
                        let shift = self.driver_feature_select * 32;
                        self.guest_features =
                            self.guest_features & !(0xffff_ffffu64 << shift) | value << shift;
                    }
                }
                (0x14, 1) => {
                    let status = value as u8;
                    if status == 0 {
                        if self.active {
                            for i in 0..QUEUES {
                                let _ = self.frontend.set_vring_enable(i, false);
                            }
                        }
                        self.status = 0;
                        self.active = false;
                        self.interrupt = false;
                        self.guest_features = 0;
                        self.queues = [Queue::default(); QUEUES];
                        let mut msix = self.msix.lock().unwrap();
                        msix.config_vector = u16::MAX;
                        msix.queue_vectors = [u16::MAX; QUEUES];
                        msix.pending = 0;
                    } else {
                        self.status = status;
                        if status & 8 != 0 && self.guest_features & !self.features() != 0 {
                            self.status &= !8;
                        }
                        if status & 4 != 0 && !self.active {
                            self.activate(memory)?;
                        }
                    }
                }
                (0x16, 2) => self.selected = value as u16,
                (0x1a, 2) => {
                    if (self.selected as usize) < QUEUES {
                        self.msix.lock().unwrap().queue_vectors[self.selected as usize] =
                            value as u16;
                    }
                }
                (0x18, 2) if !self.active => {
                    if let Some(queue) = queue {
                        queue.size = value as u16;
                    }
                }
                (0x1c, 2) if !self.active => {
                    if let Some(queue) = queue {
                        queue.enabled = value & 1 != 0;
                    }
                }
                (0x20..=0x37, 4 | 8) if !self.active => {
                    if let Some(queue) = queue {
                        let address = match offset {
                            0x20 | 0x24 => &mut queue.desc,
                            0x28 | 0x2c => &mut queue.avail,
                            _ => &mut queue.used,
                        };
                        if data.len() == 8 {
                            *address = value;
                        } else if offset & 4 == 0 {
                            *address = *address & !0xffff_ffff | value;
                        } else {
                            *address = *address & 0xffff_ffff | value << 32;
                        }
                    }
                }
                _ => {}
            }
            return Ok(());
        }
        let mut common = [0; 0x40];
        let features = self.features();
        p32(
            &mut common,
            0x04,
            (features >> (self.feature_select.min(1) * 32)) as u32,
        );
        p32(
            &mut common,
            0x0c,
            (self.guest_features >> (self.driver_feature_select.min(1) * 32)) as u32,
        );
        let msix = self.msix.lock().unwrap();
        p16(&mut common, 0x10, msix.config_vector);
        p16(&mut common, 0x12, QUEUES as u16);
        common[0x14] = self.status;
        p16(&mut common, 0x16, self.selected);
        if let Some(queue) = self.queues.get(self.selected as usize) {
            p16(&mut common, 0x18, QUEUE_MAX);
            p16(
                &mut common,
                0x1a,
                msix.queue_vectors
                    .get(self.selected as usize)
                    .copied()
                    .unwrap_or(u16::MAX),
            );
            p16(&mut common, 0x1c, u16::from(queue.enabled));
            p16(&mut common, 0x1e, self.selected);
            p64(&mut common, 0x20, queue.desc);
            p64(&mut common, 0x28, queue.avail);
            p64(&mut common, 0x30, queue.used);
        }
        for (i, byte) in data.iter_mut().enumerate() {
            *byte = common.get(offset + i).copied().unwrap_or(0);
        }
        Ok(())
    }

    fn features(&self) -> u64 {
        self.backend_features & (VERSION_1 | INDIRECT | EVENT_IDX)
    }

    fn activate(&mut self, memory: &Memory) -> Result<()> {
        ensure!(
            self.status & 8 != 0 && self.guest_features & VERSION_1 != 0,
            "VirtIO-fs guest did not negotiate modern VirtIO"
        );
        let features = self.guest_features | PROTOCOL;
        self.frontend
            .set_features(features)
            .context("virtiofsd SET_FEATURES")?;
        let protocol = self.frontend.get_protocol_features()?;
        self.frontend.set_protocol_features(
            protocol & (VhostUserProtocolFeatures::MQ | VhostUserProtocolFeatures::REPLY_ACK),
        )?;
        let fd = memory
            .shared_fd()
            .context("VirtIO-fs requires shared guest RAM")?;
        let regions: Vec<_> = memory
            .slots()
            .into_iter()
            .filter(|(_, _, _, ro)| !ro)
            .map(|(guest, offset, len, _)| VhostUserMemoryRegionInfo {
                guest_phys_addr: guest,
                memory_size: len as u64,
                userspace_addr: memory.host(offset),
                mmap_offset: offset as u64,
                mmap_handle: fd,
                ..Default::default()
            })
            .collect();
        self.frontend
            .set_mem_table(&regions)
            .context("virtiofsd SET_MEM_TABLE")?;
        for (i, queue) in self.queues.iter().enumerate() {
            ensure!(
                queue.enabled
                    && queue.size > 0
                    && queue.size <= QUEUE_MAX
                    && queue.size.is_power_of_two(),
                "VirtIO-fs queue {i} is invalid"
            );
            let host = |address, size| {
                memory
                    .offset(address, size)
                    .map(|offset| memory.host(offset))
                    .with_context(|| format!("VirtIO-fs queue {i} address outside RAM"))
            };
            let desc = host(queue.desc, 16 * queue.size as usize)?;
            let avail = host(queue.avail, 6 + 2 * queue.size as usize)?;
            let used = host(queue.used, 6 + 8 * queue.size as usize)?;
            self.frontend.set_vring_num(i, queue.size)?;
            self.frontend.set_vring_addr(
                i,
                &VringConfigData {
                    queue_max_size: QUEUE_MAX,
                    queue_size: queue.size,
                    flags: 0,
                    desc_table_addr: desc,
                    avail_ring_addr: avail,
                    used_ring_addr: used,
                    log_addr: None,
                },
            )?;
            self.frontend.set_vring_base(i, 0)?;
            self.frontend.set_vring_call(i, &self.call[i])?;
            self.frontend.set_vring_kick(i, &self.kick[i])?;
            self.frontend.set_vring_enable(i, true)?;
        }
        self.active = true;
        Ok(())
    }
}

impl Drop for VirtioFs {
    fn drop(&mut self) {
        let _ = self.stop.write(1);
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
    }
}

fn connect(socket: &PathBuf, daemon: &mut Child) -> Result<Frontend> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if socket.exists() {
            if let Ok(frontend) = Frontend::connect(socket, QUEUES as u64) {
                return Ok(frontend);
            }
        }
        if let Some(status) = daemon.try_wait()? {
            let stderr = daemon
                .stderr
                .take()
                .map(|mut pipe| {
                    use std::io::Read;
                    let mut text = String::new();
                    let _ = pipe.read_to_string(&mut text);
                    text
                })
                .unwrap_or_default();
            anyhow::bail!("virtiofsd exited {status}: {stderr}");
        }
        ensure!(
            Instant::now() < deadline,
            "virtiofsd socket did not become ready"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn watch(
    calls: [EventFd; QUEUES],
    stop: EventFd,
    pending: Arc<AtomicBool>,
    msix: Arc<Mutex<Msix>>,
    wake: Arc<Mutex<Option<thread::Thread>>>,
) {
    let mut descriptors = [
        libc::pollfd {
            fd: calls[0].as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: calls[1].as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: stop.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    loop {
        if unsafe { libc::poll(descriptors.as_mut_ptr(), descriptors.len() as _, -1) } <= 0 {
            continue;
        }
        if descriptors[2].revents & libc::POLLIN != 0 {
            break;
        }
        for i in 0..QUEUES {
            if descriptors[i].revents & libc::POLLIN != 0 {
                let _ = calls[i].read();
                if !msix.lock().unwrap().notify(i) {
                    pending.store(true, Ordering::Release);
                    if let Some(worker) = wake.lock().unwrap().as_ref() {
                        worker.unpark();
                    }
                }
            }
        }
    }
}
