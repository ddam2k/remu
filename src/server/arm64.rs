//! Native ARM64 KVM execution using remu's UART, disk and network devices.
mod firmware;
mod snapshot;

use super::{Entry, Inner};
use crate::{
    api::{Request, State, VmType},
    arm64_boot as board,
    disk::{self, Disk},
    machine::uart::Uart,
    memory::Memory,
    net,
    virtio::{Kind, Virtio},
};
use anyhow::{Context, Result, bail, ensure};
use kvm_bindings::*;
use kvm_ioctls::{Cap, DeviceFd, Kvm, VcpuExit, VcpuFd, VmFd};
use serde::{Deserialize, Serialize};
use std::{
    mem::offset_of,
    path::Path,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicI32, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

fn open() -> Result<Kvm> {
    let kvm = Kvm::new().context("open /dev/kvm; enable ARM64 KVM in the host kernel")?;
    ensure!(
        kvm.get_api_version() == 12 && kvm.check_extension(Cap::ArmPsci02),
        "ARM64 KVM API 12 and PSCI 0.2 support are required"
    );
    Ok(kvm)
}

pub(super) fn available() -> Result<()> {
    open().map(|_| ())
}

pub(super) fn validate_request(request: &Request) -> Result<()> {
    ensure!(
        !request.template_disk
            && !request.snapshot_memory_clone
            && !request.service_snapshot_clone,
        "ARM64 backend does not support snapshot clones"
    );
    if request.vm_type == VmType::Container {
        ensure!(
            request.boot.as_ref().is_some_and(|boot| {
                boot.firmware == "uefi" && boot.kernel.is_empty()
                    && !boot.disk.is_empty() && boot.create_disk_gib == 0
            }),
            "ARM64 container VMs require an existing UEFI RAW disk"
        );
    }
    ensure!(
        request.snapshot_id.is_empty()
            || request.boot.as_ref().is_some_and(crate::boot::can_snapshot),
        "ARM64 snapshots require direct Linux boot, RAW disk, and no guest agent"
    );
    Ok(())
}

fn register_memory(vm: &VmFd, ram: &Memory, tracking: bool) -> Result<()> {
    for (slot, (address, offset, size, _)) in ram.slots().into_iter().enumerate() {
        let region = kvm_userspace_memory_region {
            slot: slot as u32,
            flags: if tracking { KVM_MEM_LOG_DIRTY_PAGES } else { 0 },
            guest_phys_addr: address,
            memory_size: size as u64,
            userspace_addr: ram.host(offset),
        };
        unsafe { vm.set_user_memory_region(region) }.context("register ARM64 guest RAM")?;
    }
    Ok(())
}

fn core_register(offset: usize) -> u64 {
    KVM_REG_ARM64 | KVM_REG_SIZE_U64 | u64::from(KVM_REG_ARM_CORE) | (offset / 4) as u64
}

fn set_core(cpu: &VcpuFd, offset: usize, value: u64) -> Result<()> {
    cpu.set_one_reg(core_register(offset), &value.to_ne_bytes())?;
    Ok(())
}

fn create_cpu(vm: &VmFd, index: u8, pc: u64, dtb: u64) -> Result<VcpuFd> {
    let mut init = kvm_vcpu_init::default();
    vm.get_preferred_target(&mut init)?;
    init.features[0] |= 1 << KVM_ARM_VCPU_PSCI_0_2;
    if index != 0 {
        init.features[0] |= 1 << KVM_ARM_VCPU_POWER_OFF;
    }
    let cpu = vm.create_vcpu(u64::from(index))?;
    cpu.vcpu_init(&init)?;
    if index != 0 {
        return Ok(cpu);
    }
    let base = offset_of!(kvm_regs, regs);
    set_core(&cpu, base + offset_of!(user_pt_regs, pc), pc)?;
    // EL1h with interrupts masked, as required by the ARM64 boot protocol.
    set_core(&cpu, base + offset_of!(user_pt_regs, pstate), 0x3c5)?;
    for index in 0..4 {
        set_core(
            &cpu,
            base + offset_of!(user_pt_regs, regs) + index * 8,
            if index == 0 { dtb } else { 0 },
        )?;
    }
    Ok(cpu)
}

fn create_gic(vm: &VmFd) -> Result<DeviceFd> {
    let mut config = kvm_create_device {
        type_: kvm_device_type_KVM_DEV_TYPE_ARM_VGIC_V2,
        fd: 0,
        flags: 0,
    };
    let gic = vm.create_device(&mut config).context("create ARM GICv2")?;
    for (id, address) in [
        (KVM_VGIC_V2_ADDR_TYPE_DIST, board::GIC_DIST),
        (KVM_VGIC_V2_ADDR_TYPE_CPU, board::GIC_CPU),
    ] {
        gic.set_device_attr(&kvm_device_attr {
            flags: 0,
            group: KVM_DEV_ARM_VGIC_GRP_ADDR,
            attr: u64::from(id),
            addr: &address as *const u64 as u64,
        })?;
    }
    let interrupts = 64u32;
    gic.set_device_attr(&kvm_device_attr {
        flags: 0,
        group: KVM_DEV_ARM_VGIC_GRP_NR_IRQS,
        attr: 0,
        addr: &interrupts as *const u32 as u64,
    })?;
    let init = kvm_device_attr {
        flags: 0,
        group: KVM_DEV_ARM_VGIC_GRP_CTRL,
        attr: u64::from(KVM_DEV_ARM_VGIC_CTRL_INIT),
        addr: 0,
    };
    if gic.has_device_attr(&init).is_ok() {
        gic.set_device_attr(&init)?;
    }
    Ok(gic)
}

fn update_irq(vm: &VmFd, spi: u32, level: bool, previous: &mut bool) -> Result<()> {
    if level != *previous {
        let irq = (KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT) | (spi + 32);
        vm.set_irq_line(irq, level)?;
        *previous = level;
    }
    Ok(())
}

// Legacy virtio-mmio transport backed by remu's split virtqueue device model.
#[derive(Default, Serialize, Deserialize)]
struct Transport {
    device: Virtio,
    feature_sel: u32,
    driver_sel: u32,
    page_size: u32,
    queue: u32,
    queue_size: [u32; 3],
    queue_align: [u32; 3],
    irq: bool,
}

struct Peripheral {
    kind: Kind,
    transport: Transport,
    network: Option<net::Network>,
    gpu: Option<crate::dxg::Backend>,
    mac: [u8; 6],
}

impl Peripheral {
    fn io(
        &mut self,
        ram: &mut Memory,
        disk: Option<&mut Disk>,
        offset: usize,
        bytes: &mut [u8],
        write: bool,
    ) -> Result<()> {
        let t = &mut self.transport;
        let mut value = [0; 4];
        if bytes.len() > 4 {
            ensure!(offset >= 0x100, "invalid virtio MMIO access width");
            let (low, high) = bytes.split_at_mut(4);
            let mut disk = disk;
            self.io(ram, disk.as_deref_mut(), offset, low, write)?;
            return self.io(ram, disk, offset + 4, high, write);
        }
        value[..bytes.len()].copy_from_slice(bytes);
        let value = u32::from_le_bytes(value);
        let mut legacy = |register, width, val, write| {
            t.device.io(
                self.kind,
                register,
                width,
                val,
                write,
                ram,
                disk,
                self.network.as_mut(),
                &mut self.mac,
                4,
            )
        };
        // Each access invokes at most one legacy device operation.
        let result = match offset {
            0x000 => 0x7472_6976,
            0x004 => 1,
            0x008 => {
                match self.kind {
                    Kind::Block => 2,
                    Kind::Network => 1,
                    Kind::Dxg => crate::dxg::VIRTIO_ID,
                    _ => unreachable!("unsupported ARM64 MMIO peripheral"),
                }
            }
            0x00c => 0x554d_4552,
            0x010 if t.feature_sel == 0 => legacy(0, 4, 0, false),
            0x014 => {
                if write {
                    t.feature_sel = value;
                }
                t.feature_sel
            }
            0x020 if t.driver_sel == 0 => legacy(4, 4, value, write),
            0x024 => {
                if write {
                    t.driver_sel = value;
                }
                t.driver_sel
            }
            0x028 => {
                if write {
                    t.page_size = value;
                }
                t.page_size
            }
            0x030 => {
                if write {
                    t.queue = value;
                }
                legacy(14, 2, value, write)
            }
            0x034 => legacy(12, 2, 0, false),
            0x038 if t.queue < 3 => {
                if write {
                    t.queue_size[t.queue as usize] = value;
                }
                t.queue_size[t.queue as usize]
            }
            0x03c if t.queue < 3 => {
                if write {
                    t.queue_align[t.queue as usize] = value;
                }
                t.queue_align[t.queue as usize]
            }
            0x040 => {
                if write && value != 0 {
                    let queues = if matches!(self.kind, Kind::Network) { 2 } else { 1 };
                    ensure!(
                        t.queue < queues,
                        "invalid virtio MMIO queue index {}",
                        t.queue
                    );
                    let index = t.queue as usize;
                    t.device.configure_mmio_queue(
                        index,
                        value,
                        t.queue_size[index],
                        t.queue_align[index],
                        t.page_size,
                    )?;
                    value
                } else {
                    legacy(8, 4, value, write)
                }
            }
            0x050 if write => {
                if let Some(gpu) = &mut self.gpu {
                    if value == 0 {
                        t.device.dxg_requests(ram, 4, gpu);
                    }
                    0
                } else {
                    legacy(16, 2, value, true)
                }
            }
            0x060 => u32::from(t.device.interrupt),
            0x064 if write => {
                t.device.interrupt &= !(value as u8);
                0
            }
            0x070 => {
                let result = legacy(18, 1, value, write);
                if write && value == 0 {
                    if let Some(gpu) = &mut self.gpu {
                        gpu.reset();
                    }
                    // Linux sets the guest page size when probing the MMIO
                    // transport, before registering and resetting the device.
                    *t = Transport {
                        page_size: t.page_size,
                        ..Transport::default()
                    };
                }
                result
            }
            0x100..=0x1ff => legacy(20 + offset - 0x100, bytes.len(), value, write),
            _ => 0,
        };
        if !write {
            bytes.copy_from_slice(&result.to_le_bytes()[..bytes.len()]);
        }
        Ok(())
    }
}

const KICK: libc::c_int = libc::SIGURG;
extern "C" fn kick_handler(_: libc::c_int) {}

fn setup_kick() -> Result<()> {
    static INSTALLED: OnceLock<i32> = OnceLock::new();
    let status = *INSTALLED.get_or_init(|| unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = kick_handler as *const () as usize;
        action.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut action.sa_mask);
        if libc::sigaction(KICK, &action, std::ptr::null_mut()) == 0 {
            0
        } else {
            std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EINVAL)
        }
    });
    ensure!(status == 0, "install ARM64 vCPU signal handler: {status}");
    let mut signals = unsafe { std::mem::zeroed::<libc::sigset_t>() };
    let status = unsafe {
        libc::sigemptyset(&mut signals);
        libc::sigaddset(&mut signals, KICK);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &signals, std::ptr::null_mut())
    };
    ensure!(status == 0, "unblock ARM64 vCPU interrupt signal: {status}");
    Ok(())
}

enum CpuEvent {
    Idle,
    MmioRead(u64, usize),
    MmioWrite(u64, Vec<u8>),
    Shutdown,
    Reset,
}

enum CpuCommand {
    Run([u8; 8]),
    Capture(mpsc::Sender<Result<snapshot::CpuState>>),
    Stop,
}

struct CpuWorker<'scope> {
    commands: mpsc::Sender<CpuCommand>,
    tid: &'scope AtomicI32,
    thread: thread::ScopedJoinHandle<'scope, ()>,
}

impl CpuWorker<'_> {
    fn interrupt(&self) {
        let tid = self.tid.load(Ordering::Acquire);
        if tid != 0 {
            unsafe { libc::syscall(libc::SYS_tgkill, libc::getpid(), tid, KICK) };
        }
    }
}

impl Drop for CpuWorker<'_> {
    fn drop(&mut self) {
        // A signal can arrive just before KVM_RUN. Retry until the worker
        // consumes Stop, including on partial startup and board errors.
        let _ = self.commands.send(CpuCommand::Stop);
        while !self.thread.is_finished() {
            self.interrupt();
            thread::sleep(Duration::from_millis(1));
        }
    }
}

fn next_run(cpu: &VcpuFd, commands: &mpsc::Receiver<CpuCommand>) -> Option<[u8; 8]> {
    loop {
        match commands.recv().ok()? {
            CpuCommand::Run(data) => return Some(data),
            CpuCommand::Stop => return None,
            CpuCommand::Capture(reply) => {
                let mut set = unsafe { std::mem::zeroed::<libc::sigset_t>() };
                let mut previous = unsafe { std::mem::zeroed::<libc::sigset_t>() };
                let blocked = unsafe {
                    libc::sigemptyset(&mut set);
                    libc::sigaddset(&mut set, KICK);
                    libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut previous)
                };
                let result = if blocked == 0 {
                    let saved = snapshot::capture_cpu(cpu);
                    unsafe {
                        libc::pthread_sigmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut());
                    }
                    saved
                } else {
                    Err(std::io::Error::from_raw_os_error(blocked).into())
                };
                let _ = reply.send(result);
            }
        }
    }
}

// Each vCPU runs independently. All MMIO device accesses are serialized by
// the board thread, and a vCPU waits for its next command after every exit.
fn run_cpu(
    mut cpu: VcpuFd,
    index: usize,
    events: &mpsc::Sender<(usize, Result<CpuEvent>)>,
    commands: mpsc::Receiver<CpuCommand>,
) -> Result<()> {
    setup_kick()?;
    if next_run(&cpu, &commands).is_none() {
        return Ok(());
    }
    loop {
        let mut read_buffer = None;
        let event = match cpu.run() {
            Ok(VcpuExit::MmioRead(address, bytes)) => {
                ensure!(bytes.len() <= 8, "invalid ARM64 MMIO read");
                let len = bytes.len();
                read_buffer = Some(bytes);
                CpuEvent::MmioRead(address, len)
            }
            Ok(VcpuExit::MmioWrite(address, bytes)) => {
                ensure!(bytes.len() <= 8, "invalid ARM64 MMIO write");
                CpuEvent::MmioWrite(address, bytes.to_vec())
            }
            Ok(VcpuExit::SystemEvent(KVM_SYSTEM_EVENT_SHUTDOWN, _) | VcpuExit::Shutdown) => {
                CpuEvent::Shutdown
            }
            Ok(VcpuExit::SystemEvent(KVM_SYSTEM_EVENT_RESET, _)) => CpuEvent::Reset,
            Ok(VcpuExit::Intr | VcpuExit::Hlt) => CpuEvent::Idle,
            Err(error) if error.errno() == libc::EINTR => CpuEvent::Idle,
            Err(error) if error.errno() == libc::EAGAIN => {
                thread::sleep(Duration::from_millis(1));
                CpuEvent::Idle
            }
            Ok(exit) => bail!("unexpected ARM64 KVM exit on vCPU {index}: {exit:?}"),
            Err(error) => {
                return Err(error).with_context(|| format!("ARM64 KVM_RUN on vCPU {index}"));
            }
        };
        if events.send((index, Ok(event))).is_err() {
            return Ok(());
        }
        if let Some(bytes) = read_buffer {
            match commands.recv() {
                Ok(CpuCommand::Run(reply)) => bytes.copy_from_slice(&reply[..bytes.len()]),
                Ok(CpuCommand::Capture(_)) => bail!("capture requested with unfinished MMIO read"),
                Ok(CpuCommand::Stop) | Err(_) => return Ok(()),
            }
        } else if next_run(&cpu, &commands).is_none() {
            return Ok(());
        }
    }
}

fn mmio(
    ram: &mut Memory,
    disk: Option<&mut Disk>,
    devices: &mut [Option<Peripheral>],
    uart: &mut Uart,
    rtc: &mut board::rtc::Rtc,
    firmware: Option<&mut firmware::Firmware>,
    vsock: Option<&mut crate::vsock::Device>,
    start: Instant,
    address: u64,
    bytes: &mut [u8],
    write: bool,
) -> Result<()> {
    if rtc.io(address, bytes, write)
        || firmware.is_some_and(|firmware| firmware.io(uart, address, bytes, write))
    {
        return Ok(());
    }
    if (board::VSOCK_BASE..board::VSOCK_BASE + board::VIRTIO_STRIDE).contains(&address) {
        if let Some(vsock) = vsock {
            return vsock.mmio_transport((address - board::VSOCK_BASE) as usize, bytes, write, ram);
        }
        if !write {
            bytes.fill(0);
        }
        return Ok(());
    }
    if (board::UART_BASE..board::UART_BASE + 32).contains(&address) {
        let register = ((address - board::UART_BASE) / 4) as u16;
        if write {
            uart.write(register, bytes[0], start.elapsed().as_nanos() as u64);
        } else {
            bytes.fill(0);
            bytes[0] = uart.read(register);
        }
    } else if let Some(offset) = address.checked_sub(board::VIRTIO_BASE) {
        let index = (offset / board::VIRTIO_STRIDE) as usize;
        if let Some(Some(device)) = devices.get_mut(index) {
            device.io(
                ram,
                if index == 0 { disk } else { None },
                (offset % board::VIRTIO_STRIDE) as usize,
                bytes,
                write,
            )?;
        } else if !write {
            bytes.fill(0);
        }
    } else if !write {
        bytes.fill(0);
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
    let boot = request
        .boot
        .clone()
        .context("missing ARM64 boot configuration")?;
    let volumes = inner.store.root.join("volumes");
    let vm_id = entry.state.lock().unwrap().info.id.clone();
    let mut restore = if request.snapshot_id.is_empty() {
        None
    } else {
        Some(
            inner
                .store
                .restore_manifest(&request.snapshot_id, &vm_id, &request)?,
        )
    };
    let mut disk = if boot.disk.is_empty() || restore.is_some() {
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
    let kvm = open()?;
    ensure!(
        usize::from(boot.cpus) <= kvm.get_max_vcpus(),
        "requested ARM64 vCPU count exceeds the host KVM limit"
    );
    loop {
        if entry.state.lock().unwrap().info.state == State::Stopping {
            return Ok(());
        }
        let manifest = restore.take();
        let images = manifest
            .as_ref()
            .map(|manifest| inner.store.images(&request.snapshot_id, manifest))
            .transpose()?;
        let mut saved = manifest
            .map(|manifest| {
                serde_json::from_value::<snapshot::State>(
                    manifest.arm64.context("missing ARM64 snapshot state")?,
                )
                .map_err(anyhow::Error::from)
            })
            .transpose()?;
        let mut replacement = None;
        let mut ram = if let Some(images) = &images {
            let (next, restored_disk) =
                disk::RestoreDisk::prepare(&volumes, Path::new(&boot.disk), &images.disk)?;
            replacement = Some(next);
            disk = Some(restored_disk);
            Memory::contiguous_from(
                boot.memory_mib as usize * (1 << 20),
                board::RAM_BASE,
                &images.ram,
            )?
        } else if boot.dxg_proxy {
            Memory::contiguous_shared(boot.memory_mib as usize * (1 << 20), board::RAM_BASE)?
        } else {
            Memory::contiguous(boot.memory_mib as usize * (1 << 20), board::RAM_BASE)?
        };
        let (pc, dtb) = if saved.is_some() {
            (board::RAM_BASE, board::RAM_BASE)
        } else {
            board::load(&mut ram, &boot, lans.len())?
        };
        let mut firmware = (boot.kernel.is_empty() && boot.firmware == "uefi")
            .then(|| firmware::Firmware::new(&boot))
            .transpose()?;
        let vm = kvm.create_vm()?;
        let tracking = crate::boot::can_snapshot(&boot);
        register_memory(&vm, &ram, tracking)?;
        if tracking {
            ram.start_tracking();
            if let Some(disk) = &mut disk {
                disk.set_tracking(true);
            }
        }
        if let Some(firmware) = &firmware {
            firmware.register(&vm)?;
        }
        let cpus = (0..boot.cpus)
            .map(|index| create_cpu(&vm, index, pc, dtb))
            .collect::<Result<Vec<_>>>()?;
        let gic = create_gic(&vm)?;
        let mut vsock = boot
            .guest_agent
            .then(crate::vsock::Device::new)
            .transpose()?;
        let mut vsock_irq = false;
        let mut devices = vec![disk.as_ref().map(|_| Peripheral {
            kind: Kind::Block,
            transport: Transport::default(),
            network: None,
            gpu: None,
            mac: [0; 6],
        })];
        for port in &lans {
            devices.push(Some(Peripheral {
                kind: Kind::Network,
                transport: Transport::default(),
                network: Some(net::Network::lan(port.clone())?),
                gpu: None,
                mac: port.mac(),
            }));
        }
        if boot.dxg_proxy {
            ensure!(board::VIRTIO_SPI + (devices.len() as u32) < board::VSOCK_SPI,
                "ARM64 GPU proxy exceeds the available VirtIO interrupt slots");
            devices.push(Some(Peripheral {
                kind: Kind::Dxg,
                transport: Transport::default(),
                network: None,
                gpu: Some(crate::dxg::Backend::open_cuda()?),
                mac: [0; 6],
            }));
        }
        let mut uart = Uart::default();
        let mut start = Instant::now();
        if let Some(saved) = saved.take() {
            ensure!(
                saved.cpus.len() == cpus.len(),
                "ARM64 snapshot vCPU count differs"
            );
            for (cpu, state) in cpus.iter().zip(&saved.cpus) {
                snapshot::restore_cpu(cpu, state)?;
            }
            snapshot::restore_gic(&gic, boot.cpus, &saved.gic)?;
            snapshot::restore_timer(
                &cpus[0],
                &saved.cpus[0],
                request.restore_clock.unwrap_or_default(),
                saved.wall_ns,
            )?;
            saved.block.device.validate_mmio_snapshot()?;
            let device = devices[0]
                .as_mut()
                .context("missing restored block device")?;
            device.transport = saved.block;
            device.transport.irq = false;
            ensure!(
                saved.nics.len() == lans.len(),
                "ARM64 snapshot network device count differs"
            );
            for (device, nic) in devices.iter_mut().skip(1).zip(saved.nics) {
                nic.transport.device.validate_mmio_snapshot()?;
                let device = device.as_mut().context("missing restored network device")?;
                ensure!(
                    device.mac == nic.mac,
                    "snapshot network MAC differs from LAN"
                );
                device.transport = nic.transport;
                device.transport.irq = false;
            }
            uart = saved.uart;
            start = Instant::now()
                .checked_sub(Duration::from_nanos(saved.elapsed_ns))
                .context("snapshot elapsed time exceeds host uptime")?;
        }
        if let Some(replacement) = replacement {
            ensure!(
                entry.state.lock().unwrap().info.state != State::Stopping,
                "VM stopped before restoring snapshot"
            );
            replacement.commit()?;
        }
        let mut uart_irq = false;
        let mut rtc = board::rtc::Rtc::new();
        let mut rtc_irq = false;
        {
            let mut state = entry.state.lock().unwrap();
            if state.info.state == State::Stopping {
                return Ok(());
            }
            state.info.disk_bytes = disk.as_ref().map(|disk| disk.len);
            state.info.disk_allocated_bytes = disk
                .as_ref()
                .map(Disk::allocated_bytes)
                .transpose()?
                .flatten();
            state.network_monitors = devices
                .iter()
                .flatten()
                .filter_map(|device| device.network.as_ref().map(net::Network::monitor))
                .collect();
            state.agent_cid = vsock.as_ref().map(crate::vsock::Device::cid);
            state.cpu = None;
            state.memory = None;
            state.info.can_snapshot = tracking;
            state.info.state = State::Running;
            state.log.record("vm_running", "");
            entry.changed.notify_all();
        }
        let clocks: Vec<_> = cpus.iter().map(|_| AtomicI32::new(0)).collect();
        let tids: Vec<_> = cpus.iter().map(|_| AtomicI32::new(0)).collect();
        let mut previous_cpu = None;
        let mut next_host_sample = Instant::now();
        let restart = thread::scope(|scope| -> Result<bool> {
            let (events, reports) = mpsc::channel();
            let mut workers = Vec::with_capacity(cpus.len());
            let mut waiting = vec![Some([0u8; 8]); cpus.len()];
            let mut safe = vec![true; cpus.len()];
            for (index, cpu) in cpus.into_iter().enumerate() {
                let (commands, receive) = mpsc::channel();
                let events = events.clone();
                let clock = &clocks[index];
                let tid = &tids[index];
                let thread = thread::Builder::new()
                    .name(format!("remu-arm64-vcpu-{index}"))
                    .spawn_scoped(scope, move || {
                        crate::cpu_usage::register(clock);
                        tid.store(
                            unsafe { libc::syscall(libc::SYS_gettid) } as i32,
                            Ordering::Release,
                        );
                        if let Err(error) = run_cpu(cpu, index, &events, receive) {
                            let _ = events.send((index, Err(error)));
                        }
                        tid.store(0, Ordering::Release);
                    })?;
                workers.push(CpuWorker {
                    commands,
                    tid,
                    thread,
                });
            }
            drop(events);
            loop {
                if !uart.output.is_empty() {
                    entry.output(&std::mem::take(&mut uart.output));
                }
                let quiescent = waiting
                    .iter()
                    .zip(&safe)
                    .all(|(reply, safe)| reply.is_some() && *safe);
                let (running, job) = {
                    let mut state = entry.state.lock().unwrap();
                    if state.info.state == State::Stopping {
                        return Ok(false);
                    }
                    if state.reboot_requested {
                        state.reboot_requested = false;
                        state.log.reboot("user_reboot");
                        return Ok(true);
                    }
                    if state.info.state == State::Pausing && quiescent {
                        state.info.state = State::Paused;
                        state.log.record("vm_paused", "");
                        entry.changed.notify_all();
                    }
                    if state.info.state == State::Resuming {
                        state.resumed();
                        previous_cpu = None;
                        entry.changed.notify_all();
                    }
                    let job = if quiescent {
                        state
                            .pending
                            .as_ref()
                            .and_then(|id| state.snapshots.get(id))
                            .cloned()
                    } else {
                        None
                    };
                    if state.info.state == State::Paused && job.is_none() {
                        drop(state);
                        thread::park_timeout(Duration::from_millis(10));
                        continue;
                    }
                    if state.info.state == State::Running {
                        if let Some(percent) = crate::cpu_usage::sample(&clocks, &mut previous_cpu) {
                            state.cpu = Some(super::ResourceSample { percent, at: Instant::now() });
                        }
                        if Instant::now() >= next_host_sample {
                            state.info.host_memory_resident_bytes = ram.resident_bytes().ok();
                            next_host_sample = Instant::now() + Duration::from_secs(10);
                        }
                    }
                    while state
                        .input
                        .front()
                        .is_some_and(|input| uart.input.len() + input.len() <= 4096)
                    {
                        let input = state.input.pop_front().unwrap();
                        state.input_size -= input.len();
                        uart.input.extend(input);
                    }
                    if let Some(net) = devices
                        .iter_mut()
                        .flatten()
                        .find_map(|device| device.network.as_mut())
                    {
                        while let Some(route) = state.routed.pop_front() {
                            net.route_tcp(route);
                        }
                    }
                    (
                        state.info.state == State::Running && state.pending.is_none(),
                        job,
                    )
                };
                if let Some(job) = job {
                    let paused = Instant::now();
                    let saved = (|| -> Result<crate::api::Snapshot> {
                        let mut cpu_states = Vec::with_capacity(workers.len());
                        for worker in &workers {
                            let (send, receive) = mpsc::channel();
                            worker
                                .commands
                                .send(CpuCommand::Capture(send))
                                .context("snapshot vCPU command channel closed")?;
                            cpu_states.push(
                                receive
                                    .recv_timeout(Duration::from_secs(5))
                                    .context("vCPU capture timed out")??,
                            );
                        }
                        let gic_state = snapshot::capture_gic(&gic, boot.cpus)?;
                        let block = &devices[0]
                            .as_ref()
                            .context("snapshot requires block device")?
                            .transport;
                        let nics: Vec<_> = devices.iter().skip(1).flatten().map(|device| serde_json::json!({"mac":device.mac,"transport":&device.transport})).collect();
                        let leases: Vec<_> = lans.iter().map(|port| port.lease.clone()).collect();
                        // KVM reports guest writes separately from device DMA; keep
                        // the union until a snapshot has been published successfully.
                        for (index, word) in vm.get_dirty_log(0, ram.len)?.into_iter().enumerate() {
                            for bit in 0..64 {
                                if word & (1u64 << bit) != 0 {
                                    ram.dirty.insert((index * 64 + bit) as u64);
                                }
                            }
                        }
                        let state = serde_json::json!({"cpus":cpu_states,"gic":gic_state,"uart":&uart,"block":block,"nics":nics,
                            "elapsed_ns":start.elapsed().as_nanos() as u64, "wall_ns":snapshot::wall_ns()});
                        inner.store.save_arm64(
                            &job,
                            &boot,
                            &ram,
                            disk.as_ref().context("snapshot requires disk")?,
                            &state,
                            &leases,
                            paused,
                        )
                    })();
                    let mut state = entry.state.lock().unwrap();
                    state.pending = None;
                    let completed = match saved {
                        Ok(saved) => {
                            ram.dirty.clear();
                            if let Some(disk) = &mut disk {
                                disk.dirty.clear();
                            }
                            state.info.snapshot_base = saved.id.clone();
                            saved
                        }
                        Err(error) => {
                            let mut failed = job;
                            failed.state = crate::api::SnapshotState::Failed;
                            failed.error = format!("{error:#}");
                            failed
                        }
                    };
                    let event = if completed.state == crate::api::SnapshotState::Complete {
                        "snapshot_complete"
                    } else {
                        "snapshot_failed"
                    };
                    state.log.record(event, &completed.id);
                    state.snapshots.insert(completed.id.clone(), completed);
                    entry.changed.notify_all();
                    continue;
                }
                uart.advance(start.elapsed().as_nanos() as u64);
                update_irq(
                    &vm,
                    board::UART_SPI,
                    firmware
                        .as_ref()
                        .map_or_else(|| uart.irq(), |firmware| firmware.irq(&uart)),
                    &mut uart_irq,
                )?;
                if let Some(firmware) = &mut firmware {
                    firmware.poll()?;
                }
                update_irq(&vm, board::RTC_SPI, rtc.update(), &mut rtc_irq)?;
                if let Some(vsock) = &mut vsock {
                    vsock.poll();
                    update_irq(&vm, board::VSOCK_SPI, vsock.interrupt(), &mut vsock_irq)?;
                }
                for (index, device) in devices.iter_mut().enumerate() {
                    if let Some(device) = device {
                        if let Some(network) = &mut device.network {
                            network.poll();
                            device.transport.device.rx(&mut ram, network, 4);
                        }
                        update_irq(
                            &vm,
                            board::VIRTIO_SPI + index as u32,
                            device.transport.device.interrupt != 0,
                            &mut device.transport.irq,
                        )?;
                    }
                }
                for ((worker, reply), safe) in workers.iter().zip(&mut waiting).zip(&safe) {
                    if !running && reply.is_none() {
                        // The last exit may have been MMIO. Once its reply is
                        // sent, we still need an idle exit before capture.
                        worker.interrupt();
                    } else if (running || !*safe) && let Some(reply) = reply.take() {
                        worker
                            .commands
                            .send(CpuCommand::Run(reply))
                            .context("ARM64 vCPU command channel closed")?;
                    }
                }
                let (index, event) = match reports.recv_timeout(Duration::from_millis(2)) {
                    Ok(report) => report,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(error) => return Err(error).context("ARM64 vCPU report channel closed"),
                };
                let mut reply = [0u8; 8];
                let event = event?;
                safe[index] = matches!(&event, CpuEvent::Idle);
                match event {
                    CpuEvent::MmioRead(address, len) => mmio(
                        &mut ram,
                        disk.as_mut(),
                        &mut devices,
                        &mut uart,
                        &mut rtc,
                        firmware.as_mut(),
                        vsock.as_mut(),
                        start,
                        address,
                        &mut reply[..len],
                        false,
                    )?,
                    CpuEvent::MmioWrite(address, mut bytes) => {
                        mmio(
                            &mut ram,
                            disk.as_mut(),
                            &mut devices,
                            &mut uart,
                            &mut rtc,
                            firmware.as_mut(),
                            vsock.as_mut(),
                            start,
                            address,
                            &mut bytes,
                            true,
                        )?;
                    }
                    CpuEvent::Shutdown => return Ok(false),
                    CpuEvent::Reset => {
                        let mut state = entry.state.lock().unwrap();
                        if request.exit_on_reboot {
                            state.log.stopping("exit_on_reboot");
                            return Ok(false);
                        }
                        state.log.reboot("guest_reboot");
                        return Ok(true);
                    }
                    CpuEvent::Idle => (),
                }
                waiting[index] = Some(reply);
            }
        });
        entry.state.lock().unwrap().agent_cid = None;
        if let Some(firmware) = &mut firmware {
            firmware.flush()?;
        }
        let restart = restart?;
        if !uart.output.is_empty() {
            entry.output(&uart.output);
        }
        if !restart {
            return Ok(());
        }
        let mut state = entry.state.lock().unwrap();
        state.info.snapshot_base.clear();
        state.fail_pending("guest restarted before capture");
    }
}
