use crate::{
    api::{Boot, RestoreClock},
    boot,
    machine::{Event, Machine},
    memory::{Memory, PAGE},
};
use anyhow::{Context, Result, bail, ensure};
use kvm_bindings::*;
use kvm_ioctls::{Cap, Kvm, VcpuFd, VmFd};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    os::fd::AsRawFd,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

const CPU_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const KVM_RUN: libc::c_ulong = 0xae80;
const INTERRUPT: libc::c_int = libc::SIGURG;
const CPUID_LIMIT: usize = 256;
const MSRS: &[u32] = &[
    0x10, 0x3b, 0x48, 0x49, 0x174, 0x175, 0x176, 0x1a0, 0x1d9, 0x277, 0x6e0, 0x200, 0x201, 0x202,
    0x203, 0x204, 0x205, 0x206, 0x207, 0x208, 0x209, 0x20a, 0x20b, 0x20c, 0x20d, 0x20e, 0x20f,
    0x250, 0x258, 0x259, 0x268, 0x269, 0x26a, 0x26b, 0x26c, 0x26d, 0x26e, 0x26f, 0x2ff, 0xc0000081,
    0xc0000082, 0xc0000083, 0xc0000084, 0xc0000102, 0xc0000103, 0x11, 0x12, 0x4b564d00, 0x4b564d01,
    0x4b564d02, 0x4b564d03, 0x4b564d04, 0x4b564d06,
];

pub struct Vm {
    cpus: Vec<VcpuFd>,
    vm: Arc<VmFd>,
    pub board: Mutex<Machine>,
    map_size: usize,
    cpuid: Vec<kvm_cpuid_entry2>,
    snapshot_supported: bool,
    dirty_logging: bool,
    clock: Option<kvm_clock_data>,
    advance_clock_on_restore: bool,
    xsave_size: usize,
    xcrs: bool,
}

#[derive(Serialize, Deserialize)]
pub struct Saved {
    cpuid: Vec<kvm_cpuid_entry2>,
    clock: kvm_clock_data,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host_realtime_ns: Option<u64>,
    pit: kvm_pit_state2,
    chips: [kvm_irqchip; 3],
    cpus: Vec<CpuState>,
}

#[derive(Serialize, Deserialize)]
struct CpuState {
    regs: kvm_regs,
    sregs: kvm_sregs,
    lapic: kvm_lapic_state,
    xsave: kvm_xsave,
    extra_xsave: Vec<u32>,
    xcrs: Option<kvm_xcrs>,
    debug: kvm_debugregs,
    mp: kvm_mp_state,
    events: kvm_vcpu_events,
    tsc: Option<u32>,
    msrs: Vec<kvm_msr_entry>,
}

pub fn open() -> Result<Kvm> {
    let kvm = Kvm::new()
        .context("open /dev/kvm; hardware virtualization and device access are required")?;
    ensure!(
        kvm.get_api_version() == 12 && kvm.check_extension(Cap::ImmediateExit),
        "KVM API 12 with immediate exit is required"
    );
    Ok(kvm)
}

impl Vm {
    pub fn new(
        mut board: Machine,
        config: &Boot,
        rom_len: usize,
        saved: Option<Saved>,
        restore_clock: RestoreClock,
    ) -> Result<Self> {
        setup_signal()?;
        let backend = open()?;
        if !config.shared_folder.is_empty() || config.file_transfer || !config.gpu_devices.is_empty() {
            ensure!(
                backend.check_extension(Cap::SignalMsi),
                "KVM SIGNAL_MSI is required for assigned devices"
            );
        }
        let vm = Arc::new(backend.create_vm().context("KVM_CREATE_VM")?);
        let identity = if rom_len == boot::OVMF.len() {
            0xfeffc000
        } else {
            0xfffbc000
        };
        if backend.check_extension(Cap::SetTssAddr) {
            vm.set_tss_address((identity + 4096) as usize)?;
        }
        if backend.check_extension(Cap::SetIdentityMapAddr) {
            vm.set_identity_map_address(identity)?;
        }
        let snapshot_supported = boot::can_snapshot(config);
        let dirty_logging = saved.is_some();
        if !dirty_logging && !config.kernel.is_empty() {
            board.memory.prefer_huge_pages();
        }
        register_memory(&vm, &board.memory, dirty_logging)?;
        board.attach_gpus(Arc::clone(&vm))?;
        board.sync_video_mapping(&vm)?;
        if dirty_logging {
            board.memory.start_tracking();
        }
        if let Some(disk) = &mut board.disk {
            disk.set_tracking(dirty_logging);
        }
        for disk in &mut board.extra_disks {
            disk.set_tracking(dirty_logging);
        }
        vm.create_irq_chip()?;
        route_irqs(&vm)?;
        board.attach_virtiofs_vm(Arc::clone(&vm));
        vm.create_pit2(kvm_pit_config {
            flags: KVM_PIT_SPEAKER_DUMMY,
            ..Default::default()
        })?;
        let map_size = backend.get_vcpu_mmap_size()?;
        let model = backend.get_supported_cpuid(CPUID_LIMIT)?;
        let timing = CpuTiming::detect(
            model.as_slice(),
            vm.check_extension_raw(KVM_CAP_TSC_DEADLINE_TIMER.into()) > 0,
        );
        let (timing, cpuid) = [
            timing,
            CpuTiming {
                pv_eoi: false,
                ..timing
            },
            CpuTiming::default(),
        ]
        .into_iter()
        .find_map(|timing| {
            let cpuid = topology(model.as_slice(), config.cpus, 0, timing);
            // Resume with the CPUID model the guest already negotiated.
            saved
                .as_ref()
                .is_none_or(|saved| saved.cpuid == cpuid)
                .then_some((timing, cpuid))
        })
        .context("snapshot CPU model differs from this host")?;
        let mut cpus = Vec::new();
        for i in 0..config.cpus {
            let cpu = vm
                .create_vcpu(u64::from(i))
                .with_context(|| format!("create vCPU {i}"))?;
            cpu.set_cpuid2(&CpuId::from_entries(&topology(
                model.as_slice(),
                config.cpus,
                i,
                timing,
            ))?)?;
            cpus.push(cpu);
        }
        let xsave_size = vm.check_extension_int(Cap::Xsave2).max(4096) as usize;
        let xcrs = backend.check_extension(Cap::Xcrs);
        ensure!(
            backend.check_extension(Cap::Xsave) || !snapshot_supported,
            "KVM XSAVE is required for snapshots"
        );
        let advance_clock_on_restore = saved.is_some() && restore_clock == RestoreClock::Realtime;
        let clock = if let Some(saved) = saved {
            if advance_clock_on_restore {
                ensure!(
                    saved.host_realtime_ns.is_some(),
                    "realtime restore requires a snapshot with a host clock timestamp"
                );
                let clock_flags = vm.check_extension_raw(KVM_CAP_ADJUST_CLOCK.into());
                ensure!(
                    clock_flags > 0 && clock_flags as u32 & KVM_CLOCK_REALTIME != 0,
                    "realtime restore requires host KVM_CLOCK_REALTIME support"
                );
            }
            ensure!(
                saved.cpus.len() == cpus.len(),
                "snapshot vCPU count differs from configuration"
            );
            vm.set_clock(&saved.clock)?;
            vm.set_pit2(&saved.pit)?;
            for (id, chip) in saved.chips.iter().enumerate() {
                ensure!(chip.chip_id == id as u32, "invalid saved IRQ chip order");
                vm.set_irqchip(chip)?;
            }
            for (i, (cpu, state)) in cpus.iter().zip(saved.cpus).enumerate() {
                state
                    .restore(cpu, xsave_size, xcrs)
                    .with_context(|| format!("restore vCPU {i}"))?;
            }
            if restore_clock != RestoreClock::Snapshot {
                board.sync_rtc_from_host();
            }
            Some(kvm_clock_data {
                flags: saved.host_realtime_ns.map_or(0, |_| KVM_CLOCK_REALTIME),
                realtime: saved.host_realtime_ns.unwrap_or_default(),
                ..saved.clock
            })
        } else {
            if !config.kernel.is_empty() {
                let extra_nics = board.extra_nic_count();
                let (entry, params) = boot::linux_with_nics(&mut board.memory, config, extra_nics)?;
                direct(&cpus[0], &mut board.memory, entry, params)?;
            }
            None
        };
        Ok(Self {
            cpus,
            vm,
            board: Mutex::new(board),
            map_size,
            cpuid,
            snapshot_supported,
            dirty_logging,
            clock,
            advance_clock_on_restore,
            xsave_size,
            xcrs,
        })
    }

    pub fn run(
        &mut self,
        measure_cpu: bool,
        mut tick: impl FnMut(&mut Machine, &VmFd, Option<f64>) -> Result<bool>,
    ) -> Result<Option<Event>> {
        if let Some(mut clock) = self.clock.take() {
            clock.flags = if std::mem::take(&mut self.advance_clock_on_restore) {
                KVM_CLOCK_REALTIME
            } else {
                0
            };
            self.vm
                .set_clock(&clock)
                .context("set kvmclock before running vCPUs")?;
        }
        self.board.get_mut().unwrap().resume_clock();
        let active = AtomicBool::new(true);
        let kicks: Vec<_> = self.cpus.iter().map(|_| Kick::default()).collect();
        let (result_tx, result_rx) = mpsc::channel();
        let board = &self.board;
        let vm = &self.vm;
        let map_size = self.map_size;
        let worker = thread::current();
        self.board
            .lock()
            .unwrap()
            .set_virtiofs_waker(worker.clone());
        let clocks: Vec<_> = if measure_cpu {
            self.cpus.iter().map(|_| AtomicI32::new(0)).collect()
        } else {
            Vec::new()
        };
        let mut previous = None;
        let outcome = thread::scope(|scope| {
            for (index, (cpu, kick)) in self.cpus.iter_mut().zip(&kicks).enumerate() {
                let tx = result_tx.clone();
                let active = &active;
                let worker = &worker;
                let clock = clocks.get(index);
                let thread = thread::Builder::new()
                    .name(format!("remu-vcpu-{index}"))
                    .spawn_scoped(scope, move || {
                        if let Some(clock) = clock {
                            let mut id = 0;
                            if unsafe { libc::pthread_getcpuclockid(libc::pthread_self(), &mut id) }
                                == 0
                            {
                                clock.store(id, Ordering::Release);
                            }
                        }
                        let result = catch_unwind(AssertUnwindSafe(|| {
                            run_cpu(cpu, vm, board, active, kick, map_size, worker)
                        }))
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("worker panicked")))
                        .with_context(|| format!("vCPU {index}"));
                        let _ = tx.send(result);
                        worker.unpark();
                    });
                if let Err(error) = thread {
                    active.store(false, Ordering::Release);
                    for kick in &kicks {
                        kick.interrupt();
                    }
                    return Err(error.into());
                }
            }
            drop(result_tx);
            let result = loop {
                match result_rx.try_recv() {
                    Ok(result) => break result,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        break Err(anyhow::anyhow!("vCPU workers exited"));
                    }
                    Err(mpsc::TryRecvError::Empty) => {}
                }
                let timeout = {
                    let Ok(mut machine) = board.lock() else {
                        break Err(anyhow::anyhow!("VM device lock poisoned"));
                    };
                    if machine.event.is_some() {
                        break Ok(machine.event);
                    }
                    machine.poll();
                    if let Err(error) = machine.poll_gpu_interrupts(vm) {
                        break Err(error);
                    }
                    match tick(&mut machine, vm, cpu_sample(&clocks, &mut previous)) {
                        Ok(true) => break Ok(None),
                        Ok(false) => {}
                        Err(error) => break Err(error),
                    }
                    if let Err(error) = machine.update_irq(vm) {
                        break Err(error);
                    }
                    machine.poll_timeout()
                };
                // An unpark token survives an event arriving just before we wait.
                match timeout {
                    Some(timeout) => thread::park_timeout(timeout),
                    None => thread::park(),
                }
            };
            active.store(false, Ordering::Release);
            for kick in &kicks {
                kick.interrupt();
            }
            result
        });
        let board = self.board.get_mut().unwrap();
        // A vCPU can submit a descriptor just before the stop kick. Complete
        // the bounded queue while the vCPUs are quiescent before taking a snapshot.
        board.process_block();
        board.update_irq(&self.vm)?;
        board.freeze_clock();
        self.clock = Some(self.vm.get_clock()?);
        outcome
    }

    pub fn capture(&mut self) -> Result<Saved> {
        ensure!(
            self.snapshot_supported,
            "VM snapshot tracking is unavailable"
        );
        let mut chips = [kvm_irqchip::default(); 3];
        for (id, chip) in chips.iter_mut().enumerate() {
            chip.chip_id = id as u32;
            self.vm.get_irqchip(chip)?;
        }
        let cpus = self
            .cpus
            .iter()
            .enumerate()
            .map(|(i, cpu)| {
                CpuState::capture(cpu, self.xsave_size, self.xcrs)
                    .with_context(|| format!("save vCPU {i}"))
            })
            .collect::<Result<_>>()?;
        let clock = match self.clock {
            Some(clock) => clock,
            None => self.vm.get_clock()?,
        };
        Ok(Saved {
            cpuid: self.cpuid.clone(),
            // Keep the snapshot clock compatible with older readers, which
            // pass its flags directly to KVM_SET_CLOCK.
            clock: kvm_clock_data {
                clock: clock.clock,
                ..Default::default()
            },
            host_realtime_ns: (clock.flags & KVM_CLOCK_REALTIME != 0).then_some(clock.realtime),
            pit: self.vm.get_pit2()?,
            chips,
            cpus,
        })
    }

    pub fn prepare_snapshot(&mut self, incremental: bool) -> Result<()> {
        ensure!(self.snapshot_supported, "VM snapshots are unavailable");
        if self.dirty_logging {
            // Keep accumulated changes even when a full snapshot replaces a prior
            // parent, because the save may fail before publishing it.
            return self.collect_dirty();
        }
        ensure!(
            !incremental,
            "incremental snapshot requires a full snapshot"
        );
        let board = self.board.get_mut().unwrap();
        register_memory(&self.vm, &board.memory, true)?;
        board.memory.start_tracking();
        if let Some(disk) = &mut board.disk {
            disk.set_tracking(true);
        }
        for disk in &mut board.extra_disks {
            disk.set_tracking(true);
        }
        self.dirty_logging = true;
        Ok(())
    }

    fn collect_dirty(&mut self) -> Result<()> {
        let mem = &mut self.board.get_mut().unwrap().memory;
        for (slot, (_, offset, len, read_only)) in mem.slots().into_iter().enumerate() {
            if read_only {
                continue;
            }
            let bitmap = self.vm.get_dirty_log(slot as u32, len)?;
            for (index, mut word) in bitmap.into_iter().enumerate() {
                while word != 0 {
                    let page = index * 64 + word.trailing_zeros() as usize;
                    if page < len / PAGE {
                        mem.dirty.insert((offset / PAGE + page) as u64);
                    }
                    word &= word - 1;
                }
            }
        }
        Ok(())
    }
}

fn cpu_sample(clocks: &[AtomicI32], previous: &mut Option<(Instant, u64)>) -> Option<f64> {
    if clocks.is_empty() {
        return None;
    }
    let now = Instant::now();
    if previous.is_some_and(|(at, _)| now.duration_since(at) < CPU_SAMPLE_INTERVAL) {
        return None;
    }
    let mut cpu_ns = 0;
    for clock in clocks {
        let clock = clock.load(Ordering::Acquire);
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        if clock == 0 || unsafe { libc::clock_gettime(clock, &mut time) } != 0 {
            return None;
        }
        cpu_ns += time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64;
    }
    let (at, before) = previous.replace((now, cpu_ns))?;
    let capacity = now.duration_since(at).as_secs_f64() * 1e9 * clocks.len() as f64;
    Some((100.0 * cpu_ns.saturating_sub(before) as f64 / capacity).min(100.0))
}

pub fn ram(config: &Boot, rom: &[u8], backing: Option<&File>) -> Result<Memory> {
    let len = (config.memory_mib as usize) << 20;
    if config.shared_folder.is_empty() && !config.file_transfer && !config.dxg_proxy {
        Memory::new(len, rom, backing)
    } else {
        let memory = Memory::new_shared(len, rom)?;
        if let Some(backing) = backing {
            ensure!(config.dxg_proxy && crate::dxg::snapshot_available() && rom.is_empty(), "shared RAM snapshot restore is unsupported");
            memory.load_shared_snapshot(backing)?;
        }
        Ok(memory)
    }
}

fn register_memory(vm: &VmFd, memory: &Memory, track: bool) -> Result<()> {
    for (slot, (guest, offset, len, read_only)) in memory.slots().into_iter().enumerate() {
        let flags = if read_only {
            KVM_MEM_READONLY
        } else if track {
            KVM_MEM_LOG_DIRTY_PAGES
        } else {
            0
        };
        let region = kvm_userspace_memory_region {
            slot: slot as u32,
            flags,
            guest_phys_addr: guest,
            memory_size: len as u64,
            userspace_addr: memory.host(offset),
        };
        // Vm owns the mapping after the vCPU and VM descriptors.
        unsafe { vm.set_user_memory_region(region) }
            .with_context(|| format!("map guest RAM at {guest:#x}"))?;
    }
    Ok(())
}

fn route_irqs(vm: &VmFd) -> Result<()> {
    let mut routes = Vec::new();
    for gsi in 0..24 {
        if gsi == 2 {
            continue;
        }
        for (chip, pin) in (if gsi < 16 {
            Some((gsi / 8, gsi % 8))
        } else {
            None
        })
        .into_iter()
        .chain([(2, if gsi == 0 { 2 } else { gsi })])
        {
            routes.push(kvm_irq_routing_entry {
                gsi,
                type_: KVM_IRQ_ROUTING_IRQCHIP,
                u: kvm_irq_routing_entry__bindgen_ty_1 {
                    irqchip: kvm_irq_routing_irqchip { irqchip: chip, pin },
                },
                ..Default::default()
            });
        }
    }
    vm.set_gsi_routing(&KvmIrqRouting::from_entries(&routes)?)?;
    Ok(())
}

fn direct(cpu: &VcpuFd, memory: &mut Memory, entry: u64, params: u64) -> Result<()> {
    let mut registers = cpu.get_sregs()?;
    let data = kvm_segment {
        limit: u32::MAX,
        selector: 0x18,
        type_: 3,
        present: 1,
        db: 1,
        s: 1,
        g: 1,
        ..Default::default()
    };
    registers.cs = kvm_segment {
        selector: 0x10,
        type_: 11,
        ..data
    };
    registers.ds = data;
    registers.es = data;
    registers.fs = data;
    registers.gs = data;
    registers.ss = data;
    registers.gdt = kvm_dtable {
        base: 0x1000,
        limit: 31,
        ..Default::default()
    };
    registers.cr0 = 0x31;
    registers.cr3 = 0;
    registers.cr4 = 0;
    registers.efer = 0;
    memory.write(0x1010, &0x00cf9b000000ffffu64.to_le_bytes());
    memory.write(0x1018, &0x00cf93000000ffffu64.to_le_bytes());
    cpu.set_sregs(&registers)?;
    cpu.set_regs(&kvm_regs {
        rip: entry,
        rsi: params,
        rsp: 0x80000,
        rflags: 2,
        ..Default::default()
    })?;
    Ok(())
}

const KVM_SIGNATURE: u32 = 0x4000_0000;
const KVM_FEATURES: u32 = 0x4000_0001;
const CPUID_HYPERVISOR: u32 = 1 << 31;
const KVM_PV_EOI: u32 = 1 << 6;
const CPUID_TSC_DEADLINE: u32 = 1 << 24;
// KVM clock (both MSR ranges), stable clock indication, and no-op I/O delay.
const KVM_TIMING_FEATURES: u32 = (1 << 0) | (1 << 1) | (1 << 3) | (1 << 24);

#[derive(Clone, Copy, Default)]
struct CpuTiming {
    pv: bool,
    deadline: bool,
    pv_eoi: bool,
}

impl CpuTiming {
    fn detect(model: &[kvm_cpuid_entry2], deadline: bool) -> Self {
        let pv = model.iter().any(|entry| {
            entry.function == KVM_SIGNATURE
                && entry.eax >= KVM_FEATURES
                && (entry.ebx, entry.ecx, entry.edx) == (0x4b4d564b, 0x564b4d56, 0x4d)
        }) && model
            .iter()
            .any(|entry| entry.function == KVM_FEATURES && entry.eax & ((1 << 0) | (1 << 3)) != 0);
        let pv_eoi = pv
            && model
                .iter()
                .any(|entry| entry.function == KVM_FEATURES && entry.eax & KVM_PV_EOI != 0);
        Self {
            pv,
            deadline,
            pv_eoi,
        }
    }
}

fn topology(
    input: &[kvm_cpuid_entry2],
    cores: u8,
    id: u8,
    timing: CpuTiming,
) -> Vec<kvm_cpuid_entry2> {
    let cores = u32::from(cores);
    let id = u32::from(id);
    let shift = 32 - (cores - 1).leading_zeros();
    let mut model = input.to_vec();
    let basic = input
        .iter()
        .find(|entry| entry.function == 0)
        .map_or(0, |entry| entry.eax);
    let extended = input
        .iter()
        .find(|entry| entry.function == 0x80000000)
        .map_or(0, |entry| entry.eax);
    for (leaf, max, levels) in [(0xb, basic, 3), (0x1f, basic, 3), (0x80000026, extended, 5)] {
        if leaf <= max {
            for index in 0..levels {
                if let Some(entry) = model
                    .iter_mut()
                    .find(|entry| entry.function == leaf && entry.index == index)
                {
                    entry.flags |= 1;
                } else {
                    model.push(kvm_cpuid_entry2 {
                        function: leaf,
                        index,
                        flags: 1,
                        ..Default::default()
                    });
                }
            }
        }
    }
    for entry in &mut model {
        match entry.function {
            1 => {
                entry.ebx = entry.ebx & 0xffff | cores << 16 | id << 24;
                entry.edx = entry.edx & !(1 << 28) | if cores > 1 { 1 << 28 } else { 0 };
                // Nested virtualization is outside the virtual CPU model.
                entry.ecx &= !(1 << 5);
                if timing.pv {
                    entry.ecx |= CPUID_HYPERVISOR;
                }
                if timing.deadline {
                    entry.ecx |= CPUID_TSC_DEADLINE;
                }
            }
            KVM_FEATURES if timing.pv => {
                // Only expose the PV features whose state the VMM supports.
                let features = KVM_TIMING_FEATURES | if timing.pv_eoi { KVM_PV_EOI } else { 0 };
                entry.eax &= features;
                entry.edx = 0;
            }
            4 | 0x8000001d if entry.eax & 31 != 0 => {
                let sharing = if (entry.eax >> 5) & 7 >= 3 {
                    cores - 1
                } else {
                    0
                };
                entry.eax = entry.eax & !(0xfff << 14) | sharing << 14;
                if entry.function == 4 {
                    entry.eax = entry.eax & !(0x3f << 26) | (cores - 1) << 26;
                }
            }
            0xb | 0x1f | 0x80000026 => {
                let level = entry.index;
                entry.eax = 0;
                entry.ebx = 0;
                entry.ecx = level & 255;
                entry.edx = id;
                if level == 0 {
                    entry.ebx = 1;
                    entry.ecx |= 1 << 8;
                } else if level == 1 || entry.function == 0x80000026 && level < 4 {
                    entry.eax = shift;
                    entry.ebx = cores;
                    entry.ecx |= (level + 1) << 8;
                }
            }
            0x80000001 => entry.ecx &= !(1 << 2),
            0x80000008 => entry.ecx = entry.ecx & !0xf0ff | shift << 12 | (cores - 1),
            0x8000001e => {
                entry.eax = id;
                entry.ebx = id;
                entry.ecx = 0;
            }
            _ => {}
        }
    }
    model
}

#[derive(Default)]
struct Kick {
    tid: AtomicI32,
    exit: AtomicUsize,
}
impl Kick {
    fn interrupt(&self) {
        let tid = self.tid.load(Ordering::Acquire);
        let addr = self.exit.load(Ordering::Acquire);
        if tid != 0 && addr != 0 {
            unsafe {
                AtomicU8::from_ptr(addr as *mut u8).store(1, Ordering::Release);
                libc::syscall(libc::SYS_tgkill, libc::getpid(), tid, INTERRUPT);
            }
        }
    }
}
extern "C" fn interrupted(_: libc::c_int) {}
fn setup_signal() -> Result<()> {
    static STATUS: OnceLock<i32> = OnceLock::new();
    let status = *STATUS.get_or_init(|| {
        let mut action = unsafe { std::mem::zeroed::<libc::sigaction>() };
        action.sa_sigaction = interrupted as *const () as usize;
        unsafe {
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(INTERRUPT, &action, std::ptr::null_mut()) == 0 {
                0
            } else {
                std::io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(libc::EINVAL)
            }
        }
    });
    if status != 0 {
        return Err(std::io::Error::from_raw_os_error(status))
            .context("install vCPU interrupt signal");
    }
    Ok(())
}

fn run_cpu(
    cpu: &mut VcpuFd,
    vm: &VmFd,
    board: &Mutex<Machine>,
    active: &AtomicBool,
    kick: &Kick,
    map_size: usize,
    worker: &thread::Thread,
) -> Result<Option<Event>> {
    let raw = cpu.get_kvm_run() as *mut kvm_run as *mut u8;
    let exit = unsafe { AtomicU8::from_ptr(raw.add(1)) };
    exit.store(0, Ordering::Release);
    kick.exit
        .store(unsafe { raw.add(1) } as usize, Ordering::Release);
    kick.tid.store(
        unsafe { libc::syscall(libc::SYS_gettid) } as i32,
        Ordering::Release,
    );
    let mut pending = false;
    let run = || unsafe { libc::ioctl(cpu.as_raw_fd(), KVM_RUN, 0usize) };
    let result = (|| {
        while active.load(Ordering::Acquire) {
            if run() < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted
                    || error.raw_os_error() == Some(libc::EAGAIN)
                {
                    continue;
                }
                return Err(error).context("KVM_RUN");
            }
            let reason = unsafe { std::ptr::read_unaligned(raw.add(8).cast::<u32>()) };
            let mut info = [0; 32];
            unsafe {
                std::ptr::copy_nonoverlapping(raw.add(32), info.as_mut_ptr(), info.len());
            }
            let mut machine = board.lock().unwrap();
            pending = false;
            match reason {
                KVM_EXIT_IO => {
                    let width = usize::from(info[1]);
                    let count = boot::le32(&info, 4) as usize;
                    let port = boot::le16(&info, 2);
                    let offset = boot::le64(&info, 8) as usize;
                    ensure!(
                        matches!(width, 1 | 2 | 4)
                            && info[0] <= 1
                            && offset <= map_size
                            && count <= (map_size - offset) / width,
                        "invalid KVM I/O payload"
                    );
                    let output = info[0] == 1;
                    for i in 0..count {
                        let bytes = unsafe { raw.add(offset + i * width) };
                        let mut value = [0; 4];
                        if output {
                            unsafe {
                                std::ptr::copy_nonoverlapping(bytes, value.as_mut_ptr(), width);
                            }
                        }
                        let result = machine.io(port, width, u32::from_le_bytes(value), output)?;
                        if !output {
                            unsafe {
                                std::ptr::copy_nonoverlapping(
                                    result.to_le_bytes().as_ptr(),
                                    bytes,
                                    width,
                                );
                            }
                        }
                    }
                    pending = true;
                }
                KVM_EXIT_MMIO => {
                    let width = boot::le32(&info, 16) as usize;
                    ensure!((1..=8).contains(&width), "invalid KVM MMIO width");
                    let write = info[20] != 0;
                    machine.mmio(boot::le64(&info, 0), &mut info[8..8 + width], write)?;
                    if !write {
                        unsafe {
                            std::ptr::copy_nonoverlapping(info[8..].as_ptr(), raw.add(40), width);
                        }
                    }
                    pending = true;
                }
                KVM_EXIT_INTR | KVM_EXIT_IRQ_WINDOW_OPEN => {}
                KVM_EXIT_HLT => thread::yield_now(),
                KVM_EXIT_SYSTEM_EVENT => {
                    return match boot::le32(&info, 0) {
                        1 => Ok(Some(Event::PowerOff)),
                        2 => Ok(Some(Event::Reset)),
                        event => Err(anyhow::anyhow!("KVM system event {event}")),
                    };
                }
                KVM_EXIT_SHUTDOWN => bail!("KVM triple fault"),
                _ => bail!("KVM exit {reason}: {:02x?}", &info[..16]),
            }
            machine.sync_virtiofs_ioevents(vm)?;
            machine.sync_video_mapping(vm)?;
            machine.update_irq(vm)?;
            if machine.take_wakeup() {
                worker.unpark();
            }
            if let Some(event) = machine.event {
                return Ok(Some(event));
            }
        }
        Ok(None)
    })();
    if pending {
        // KVM completes the pending I/O without entering guest mode.
        exit.store(1, Ordering::Release);
        let _ = run();
    }
    kick.tid.store(0, Ordering::Release);
    result
}

impl CpuState {
    fn capture(cpu: &VcpuFd, xsave_size: usize, xcrs: bool) -> Result<Self> {
        let (xsave, extra_xsave) = if xsave_size > 4096 {
            let mut data = Xsave::new((xsave_size - 4096).div_ceil(4))?;
            unsafe {
                cpu.get_xsave2(&mut data)?;
            }
            (
                kvm_xsave {
                    region: data.as_fam_struct_ref().xsave.region,
                    ..Default::default()
                },
                data.as_slice().to_vec(),
            )
        } else {
            (cpu.get_xsave()?, Vec::new())
        };
        let mut msrs = Vec::new();
        for &index in MSRS {
            let mut query = Msrs::from_entries(&[kvm_msr_entry {
                index,
                ..Default::default()
            }])?;
            let n = cpu.get_msrs(&mut query)?;
            ensure!(
                n == 1 || !matches!(index, 0x10 | 0x277 | 0xc0000082),
                "required MSR {index:#x} unavailable"
            );
            if n == 1 {
                msrs.push(query.as_slice()[0]);
            }
        }
        Ok(Self {
            regs: cpu.get_regs()?,
            sregs: cpu.get_sregs()?,
            lapic: cpu.get_lapic()?,
            xsave,
            extra_xsave,
            xcrs: if xcrs { Some(cpu.get_xcrs()?) } else { None },
            debug: cpu.get_debug_regs()?,
            mp: cpu.get_mp_state()?,
            events: cpu.get_vcpu_events()?,
            tsc: cpu.get_tsc_khz().ok(),
            msrs,
        })
    }
    fn restore(self, cpu: &VcpuFd, xsave_size: usize, xcrs: bool) -> Result<()> {
        ensure!(
            self.extra_xsave.len() == (xsave_size - 4096).div_ceil(4)
                && self.xcrs.is_some() == xcrs,
            "incompatible CPU extended state"
        );
        if let Some(rate) = self.tsc
            && cpu.get_tsc_khz().ok() != Some(rate)
        {
            cpu.set_tsc_khz(rate)?;
        }
        cpu.set_sregs(&self.sregs)?;
        cpu.set_regs(&self.regs)?;
        cpu.set_lapic(&self.lapic)?;
        if self.extra_xsave.is_empty() {
            unsafe {
                cpu.set_xsave(&self.xsave)?;
            }
        } else {
            let mut data = Xsave::from_entries(&self.extra_xsave)?;
            unsafe {
                data.as_mut_fam_struct().xsave = self.xsave;
                cpu.set_xsave2(&data)?;
            }
        }
        if let Some(xcrs) = self.xcrs {
            cpu.set_xcrs(&xcrs)?;
        }
        cpu.set_debug_regs(&self.debug)?;
        cpu.set_mp_state(self.mp)?;
        cpu.set_vcpu_events(&self.events)?;
        let count = cpu.set_msrs(&Msrs::from_entries(&self.msrs)?)?;
        ensure!(
            count == self.msrs.len(),
            "KVM cannot restore MSR {:#x}",
            self.msrs.get(count).map_or(0, |entry| entry.index)
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exposes_supported_clocks_without_changing_legacy_cpu_model() {
        let input = [
            kvm_cpuid_entry2 {
                function: 1,
                ..Default::default()
            },
            kvm_cpuid_entry2 {
                function: KVM_SIGNATURE,
                eax: KVM_FEATURES,
                ebx: 0x4b4d564b,
                ecx: 0x564b4d56,
                edx: 0x4d,
                ..Default::default()
            },
            kvm_cpuid_entry2 {
                function: KVM_FEATURES,
                eax: u32::MAX,
                ..Default::default()
            },
        ];
        let legacy = topology(&input, 1, 0, CpuTiming::default());
        assert_eq!(legacy[0].ecx, 0);
        assert_eq!(legacy[2].eax, u32::MAX);
        let timing = CpuTiming::detect(&input, true);
        let modern = topology(&input, 1, 0, timing);
        assert_eq!(modern[0].ecx, CPUID_HYPERVISOR | CPUID_TSC_DEADLINE);
        assert_eq!(modern[2].eax, KVM_TIMING_FEATURES | KVM_PV_EOI);
        let before_pv_eoi = topology(
            &input,
            1,
            0,
            CpuTiming {
                pv_eoi: false,
                ..timing
            },
        );
        assert_eq!(before_pv_eoi[2].eax, KVM_TIMING_FEATURES);

        let mut without_eoi = input;
        without_eoi[2].eax &= !KVM_PV_EOI;
        let timing_without_eoi = CpuTiming::detect(&without_eoi, true);
        assert!(!timing_without_eoi.pv_eoi);

        let timing = CpuTiming::detect(&input[..1], false);
        assert!(!timing.pv && !timing.deadline);
    }
}
