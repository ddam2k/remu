mod ide;
pub(crate) mod ps2;
mod rtl;
pub(crate) mod uart;
pub(crate) mod video;

use crate::{
    api::Boot,
    boot::{self, le16, le32, p16, p32},
    disk::Disk,
    memory::Memory,
    net::{Network, NetworkMonitor},
    virtio::{Kind, Virtio},
    virtiofs::VirtioFs,
};
use anyhow::{Context, Result};
use ide::Cd;
pub(crate) use ide::Channel;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::Write,
    path::Path,
    time::{Duration, Instant},
};

pub const DEFAULT_MAC: [u8; 6] = [0x52, 0x54, 0, 0x12, 0x34, 0x56];
const CONSOLE_BATCH_NS: u64 = 1_000_000;
const SERIAL_CAPACITY: usize = 4096;

const DEVS: [u8; 7] = [0, 8, 9, 24, 32, 11, 40];
pub(crate) const FIRST_EXTRA_NIC: u8 = 6;
pub(crate) const FIRST_DATA_DISK: u8 = 13;
pub(crate) const SHARE_SLOT: u8 = 20;
pub(crate) const TRANSFER_SLOT: u8 = 22;
pub(crate) const NIC_IRQ: u8 = 11;
const NIC_BAR_SIZE: u32 = 32;
const DISCARD_BLOCK_BAR_SIZE: u32 = 128;
const HOT_DISK_BAR_SIZE: u32 = 128;
const HOT_DISK_COUNT: usize = 7;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Event {
    PowerOff,
    Reset,
}

pub(crate) enum Seed<'a> {
    Boot(&'a str),
    Uki(&'a str),
    Snapshot(&'a [u8]),
}

#[derive(Serialize, Deserialize)]
struct ExtraNic {
    mac: [u8; 6],
    virtio: Virtio,
}

#[derive(Serialize, Deserialize)]
pub struct Devices {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vsock_pci: Option<Vec<u8>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    hot_disk_pci: Vec<Option<Vec<u8>>>,
    pci: Vec<Vec<u8>>,
    pci_addr: u32,
    cmos: Cmos,
    uart: uart::Uart,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    log_uart: Option<uart::Uart>,
    #[serde(default)]
    ps2: ps2::Ps2,
    pm: [u8; 12],
    reset: u8,
    irq: u16,
    elapsed: u64,
    block: Virtio,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    discard_block_bar: bool,
    nic: Virtio,
    balloon: Virtio,
    pub mac: [u8; 6],
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    extra_nics: Vec<ExtraNic>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    extra_blocks: Vec<Virtio>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    virtiofs: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    transfer: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    video: Option<video::Registers>,
}

impl Devices {
    fn share_index(&self) -> usize {
        DEVS.len()
            + self.extra_nics.len()
            + self.extra_blocks.len()
            + usize::from(self.video.is_some())
    }

    pub fn reported_pages(&self) -> u64 {
        self.balloon.reported_pages
    }

    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            self.vsock_pci.is_none() && self.hot_disk_pci.is_empty()
                && self.extra_nics.len() < crate::net::MAX_NICS
                && self.extra_blocks.len() <= 7
                && self.pci.len()
                    == DEVS.len()
                        + self.extra_nics.len()
                        + self.extra_blocks.len()
                        + usize::from(self.video.is_some())
                        + usize::from(self.virtiofs)
                        + usize::from(self.transfer)
                && self.pci.iter().all(|row| row.len() == 256)
                && self.pci[DEVS.len()..DEVS.len() + self.extra_nics.len()]
                    .iter()
                    .all(|row| le32(row, 0) == 0x10001af4)
                && self.pci[DEVS.len() + self.extra_nics.len()
                    ..DEVS.len() + self.extra_nics.len() + self.extra_blocks.len()]
                    .iter()
                    .all(|row| le32(row, 0) == 0x10011af4)
                && (!self.virtiofs || le32(&self.pci[self.share_index()], 0) == 0x105a1af4)
                && (!self.transfer || le32(self.pci.last().unwrap(), 0) == 0x105a1af4)
                && self.video.as_ref().is_none_or(|_| {
                    le32(
                        &self.pci[DEVS.len() + self.extra_nics.len() + self.extra_blocks.len()],
                        0,
                    ) == 0x11111234
                })
                && self.cmos.bytes.len() == 128
                && self.cmos.index < 128
                && self.uart.input.len() <= SERIAL_CAPACITY
                && self
                    .log_uart
                    .as_ref()
                    .is_none_or(|uart| uart.input.len() <= SERIAL_CAPACITY),
            "invalid snapshot device state"
        );
        Ok(())
    }

    pub(crate) fn network_macs(&self) -> impl Iterator<Item = [u8; 6]> + '_ {
        std::iter::once(self.mac).chain(self.extra_nics.iter().map(|nic| nic.mac))
    }
}

pub struct Machine {
    // VFIO must release DMA mappings before guest RAM is unmapped.
    gpus: Vec<crate::gpu::Passthrough>,
    vsock: Option<crate::vsock::Device>,
    dxg: Option<crate::dxg::Device>,
    pub memory: Memory,
    pub disk: Option<Disk>,
    pub extra_disks: Vec<Disk>,
    hot_disks: [Option<HotDisk>; HOT_DISK_COUNT],
    pub devices: Devices,
    pub network: Option<Network>,
    extra_networks: Vec<Network>,
    virtiofs: Option<VirtioFs>,
    transfer: Option<VirtioFs>,
    video: Option<video::Memory>,
    video_mapped: Option<u64>,
    video_dirty_logging: bool,
    video_dirty_supported: bool,
    video_rom_mapped: Option<u64>,
    ps2_retrigger: u16,
    pub event: Option<Event>,
    cfg: Boot,
    ide: [Channel; 2],
    cd: [Option<Cd>; 2],
    rtl: Option<rtl::Rtl>,
    flash: Option<Flash>,
    firmware: BTreeMap<u16, Vec<u8>>,
    fw_item: u16,
    fw_pos: usize,
    console_size: (u16, u16),
    clock: Instant,
    irq_applied: u16,
    wake_worker: bool,
    block_pending: bool,
    extra_block_pending: Vec<bool>,
    serial_at: [Option<u64>; 2],
    input_needed: usize,
    next_memory_sample: u64,
    stats_primed: bool,
    memory_sample: Option<crate::virtio::MemoryUsage>,
}

struct HotDisk {
    disk: Disk,
    block: Virtio,
    pending: bool,
}

impl Machine {
    pub(crate) fn save_cuda(&mut self, path: &Path) -> Result<()> {
        if let Some(device) = self.dxg.as_mut() {
            device.save_snapshot(std::fs::File::create(path)?)?;
        }
        Ok(())
    }

    pub(crate) fn restore_cuda(&mut self, path: &Path) -> Result<()> {
        if let Some(device) = self.dxg.as_mut() {
            device.restore_snapshot(std::fs::File::open(path)?, &self.memory)?;
        }
        Ok(())
    }

    pub(crate) fn restore_optical(&mut self, optical: Channel) {
        self.ide[1] = optical;
    }

    pub(crate) fn load_video(&mut self, file: &std::fs::File) -> Result<()> {
        self.video
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("snapshot has unexpected video memory"))?
            .load(file)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn with_networks(
        cfg: Boot,
        mut memory: Memory,
        disk: Option<Disk>,
        network: Option<Network>,
        mac: [u8; 6],
        extra_networks: Vec<(Network, [u8; 6])>,
        devices: Option<Devices>,
        seed: Seed<'_>,
        transfer: Option<std::sync::Arc<crate::file_transfer::Transfer>>,
    ) -> Result<Self> {
        let autostart = cfg
            .autostart
            .as_ref()
            .filter(|startup| startup.enabled && !startup.container && cfg.seed.is_empty());
        let seed = match seed {
            Seed::Snapshot(image) => Some(Cd::from_image(image.to_vec())),
            Seed::Boot(vm_id)
                if cfg.cloud_init.is_some()
                    || !cfg.shared_mount_path.is_empty()
                    || autostart.is_some()
                    || (cfg.file_transfer && cfg.seed.is_empty())
                    || cfg.guest_agent_install =>
            {
                Some(Cd::from_image(boot::cloud_init::image_with_transfer(
                    cfg.cloud_init.as_ref(),
                    vm_id,
                    &cfg.shared_mount_path,
                    &cfg.shared_group_users,
                    autostart,
                    cfg.file_transfer,
                    cfg.guest_agent_install,
                )?))
            }
            Seed::Uki(vm_id) if cfg.cloud_init.is_some() || autostart.is_some() => {
                Some(Cd::from_image(boot::cloud_init::image(
                    cfg.cloud_init.as_ref(),
                    vm_id,
                    "",
                    &[],
                    autostart,
                )?))
            }
            _ => Cd::open(&cfg.seed)?,
        };
        let cd = [Cd::open(&cfg.cdrom)?, seed];
        let video_rom = if cfg.graphics && cfg.kernel.is_empty() && cfg.firmware == "bios" {
            Some(std::fs::read(
                "/usr/share/seabios/vgabios-bochs-display.bin",
            )?)
        } else {
            None
        };
        if devices.is_none()
            && let Some(rom) = &video_rom
        {
            anyhow::ensure!(memory.write(0xc0000, rom), "map SeaVGABIOS option ROM");
        }
        let extra_disks = cfg
            .data_disks
            .iter()
            .map(|uri| Disk::open_rbd(uri))
            .collect::<Result<Vec<_>>>()?;
        let virtiofs = if cfg.shared_folder.is_empty() {
            None
        } else {
            Some(VirtioFs::new(&memory, &cfg.shared_folder)?)
        };
        let transfer = transfer
            .map(|transfer| VirtioFs::transfer(&memory, transfer))
            .transpose()?;
        let video = cfg
            .graphics
            .then(|| video::Memory::new(video_rom.as_deref(), usize::from(cfg.vram_mib) << 20))
            .transpose()?;
        let ide_disk = disk.is_some() && cfg.disk_controller == "ide";
        let virt_disk = disk.is_some() && !ide_disk;
        let uefi = cfg.kernel.is_empty() && cfg.firmware == "uefi";
        let flash = if uefi {
            Some(Flash {
                data: boot::read_vars(&cfg)?,
                mode: 0,
                status: 0,
                erase: 0,
                dirty: false,
            })
        } else {
            None
        };
        let mut pci = vec![
            vec![0; 256];
            DEVS.len()
                + extra_networks.len()
                + extra_disks.len()
                + usize::from(video.is_some())
                + usize::from(virtiofs.is_some())
                + usize::from(transfer.is_some())
        ];
        for (slot, id) in [(0, 0x12378086), (1, 0x70008086), (2, 0x70108086)] {
            p32(&mut pci[slot], 0, id);
            pci[slot][4] = 3;
            pci[slot][0xb] = 6;
        }
        pci[1][0xa] = 1;
        pci[1][0xe] = 0x80;
        pci[2][0xa] = 1;
        pci[2][0xb] = 1;
        pci[2][9] = 0x80;
        pci[2][0x3c] = 14;
        pci[2][0x41] = 0x80;
        pci[2][0x43] = 0x80;
        p32(&mut pci[2], 0x20, 0xc001);
        let discard_block_bar = virt_disk && disk.as_ref().is_some_and(Disk::supports_discard);
        if virt_disk {
            // Discard configuration extends past the original 64-byte BAR.
            let base = if discard_block_bar { 0xc280 } else { 0xc200 };
            virtio_block(&mut pci[4], base);
        }
        let mut rtl = None;
        if network.is_some() {
            virtio_nic(&mut pci[3], 0xc100);
            if cfg.nic == "rtl8139" {
                p32(&mut pci[3], 0, 0x813910ec);
                p32(&mut pci[3], 0x2c, 0x813910ec);
                p32(&mut pci[3], 0x14, 0xf0000000);
                pci[3][4] = 3;
                pci[3][8] = 0x10;
                rtl = Some(rtl::Rtl::new(mac));
            }
        }
        for (i, row) in pci[DEVS.len()..DEVS.len() + extra_networks.len()]
            .iter_mut()
            .enumerate()
        {
            virtio_nic(row, 0xc300 + i as u32 * NIC_BAR_SIZE);
        }
        for (i, row) in pci[DEVS.len() + extra_networks.len()
            ..DEVS.len() + extra_networks.len() + extra_disks.len()]
            .iter_mut()
            .enumerate()
        {
            virtio_block(row, 0xc400 + i as u32 * 64);
        }
        if video.is_some() {
            let slot = DEVS.len() + extra_networks.len() + extra_disks.len();
            video_pci(&mut pci[slot], video_rom.is_some());
        }
        if virtiofs.is_some() {
            let index = DEVS.len()
                + extra_networks.len()
                + extra_disks.len()
                + usize::from(video.is_some());
            virtio_fs_pci(&mut pci[index]);
        }
        if transfer.is_some() {
            let config = pci.last_mut().unwrap();
            virtio_fs_pci(config);
            p32(config, 0x10, 0xf0108000);
        }
        if cfg.free_page_reporting || cfg.memory_stats {
            p32(&mut pci[6], 0, 0x10021af4);
            p32(&mut pci[6], 0x10, 0xc241);
            p32(&mut pci[6], 0x2c, 0x00051af4);
            pci[6][4] = 1;
            pci[6][0xb] = 5;
            pci[6][0x3c] = 5;
            pci[6][0x3d] = 1;
        }
        if uefi {
            p32(&mut pci[5], 0, 0x71138086);
            p32(&mut pci[5], 0x40, 0x601);
            pci[5][4] = 1;
            pci[5][0xa] = 0x80;
            pci[5][0xb] = 6;
            pci[5][0x80] = 1;
        }
        let mut cmos = Cmos::new(memory.low, cfg.order == "cdrom");
        if ide_disk && let Some(disk) = &disk {
            let (c, h, s) = ide::geometry(disk);
            cmos.bytes[0x12] = 0xf0;
            cmos.bytes[0x19] = 47;
            cmos.bytes[0x1b..0x24].copy_from_slice(&[
                c as u8,
                (c >> 8) as u8,
                h as u8,
                255,
                255,
                0xc0,
                c as u8,
                (c >> 8) as u8,
                s as u8,
            ]);
        }
        let mut devices = devices.unwrap_or(Devices {
            vsock_pci: cfg.guest_agent.then(crate::vsock::pci_config),
            hot_disk_pci: if cfg.guest_agent { vec![None; HOT_DISK_COUNT] } else { Vec::new() },
            pci,
            pci_addr: 0,
            cmos,
            uart: uart::Uart::default(),
            log_uart: cfg.serial_log.then(uart::Uart::default),
            ps2: ps2::Ps2::default(),
            pm: [0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0],
            reset: 0,
            irq: 0,
            elapsed: 0,
            block: Virtio::default(),
            discard_block_bar,
            nic: Virtio::default(),
            balloon: Virtio::default(),
            mac,
            extra_nics: extra_networks
                .iter()
                .map(|&(_, mac)| ExtraNic {
                    mac,
                    virtio: Virtio::default(),
                })
                .collect(),
            extra_blocks: (0..extra_disks.len()).map(|_| Virtio::default()).collect(),
            virtiofs: virtiofs.is_some(),
            transfer: transfer.is_some(),
            video: video
                .as_ref()
                .map(|_| video::Registers::new(cfg.vram_mib, cfg.max_width, cfg.max_height)),
        });
        if let Some(regs) = devices.video.as_mut() {
            regs.configure(cfg.vram_mib, cfg.max_width, cfg.max_height);
        }
        anyhow::ensure!(
            devices.extra_nics.len() == extra_networks.len()
                && devices.extra_blocks.len() == extra_disks.len()
                && devices.virtiofs == virtiofs.is_some()
                && devices.transfer == transfer.is_some()
                && devices.video.is_some() == video.is_some()
                && devices.log_uart.is_some() == cfg.serial_log,
            "snapshot devices do not match the VM configuration"
        );
        let irq_applied = devices.irq;
        let vsock = cfg.guest_agent.then(crate::vsock::Device::new).transpose()?;
        let firmware = boot::firmware_data_with_nics(&cfg, &memory, extra_networks.len());
        let ide = [
            Channel::new(true, ide_disk, &cd),
            Channel::new(false, ide_disk, &cd),
        ];
        Ok(Self {
            gpus: Vec::new(),
            vsock,
            dxg: cfg.dxg_proxy
                .then(|| crate::dxg::Device::open(cfg.dxg_vram_max_mib, cfg.dxg_vram_fixed_mib))
                .transpose()?,
            memory,
            disk,
            extra_block_pending: vec![false; extra_disks.len()],
            extra_disks,
            hot_disks: std::array::from_fn(|_| None),
            devices,
            network,
            extra_networks: extra_networks
                .into_iter()
                .map(|(network, _)| network)
                .collect(),
            virtiofs,
            transfer,
            video,
            video_mapped: None,
            video_dirty_logging: false,
            video_dirty_supported: true,
            video_rom_mapped: None,
            ps2_retrigger: 0,
            event: None,
            cfg,
            ide,
            cd,
            rtl,
            flash,
            firmware,
            fw_item: 0,
            fw_pos: 0,
            console_size: (0, 0),
            clock: Instant::now(),
            irq_applied,
            wake_worker: false,
            block_pending: false,
            serial_at: [None; 2],
            input_needed: 0,
            next_memory_sample: 0,
            stats_primed: false,
            memory_sample: None,
        })
    }

    pub(crate) fn set_console_size(&mut self, rows: u16, cols: u16) {
        self.console_size = (rows, cols);
    }

    pub(crate) fn extra_nic_count(&self) -> usize {
        self.extra_networks.len()
    }

    pub(crate) fn attach_gpus(&mut self, vm: std::sync::Arc<kvm_ioctls::VmFd>) -> Result<()> {
        if let Some(dxg) = self.dxg.as_mut() {
            dxg.attach_vm(vm.clone());
        }
        let devices = crate::gpu::available(&self.cfg.gpu_devices)?;
        if devices.is_empty() { return Ok(()); }
        let kvm_vfio = std::sync::Arc::new(vm.create_device(&mut kvm_bindings::kvm_create_device {
            type_: kvm_bindings::kvm_device_type_KVM_DEV_TYPE_VFIO,
            fd: 0,
            flags: 0,
        })?);
        for (index, device) in devices.into_iter().enumerate() {
            self.gpus.push(crate::gpu::Passthrough::open(&device, &self.memory, vm.clone(), kvm_vfio.clone(), 16 + index as u32 * 6)
                .map_err(|error| anyhow::anyhow!("GPU {}: {error:#}", device.address))?);
        }
        Ok(())
    }

    pub(crate) fn frame(&self) -> Option<video::Frame> {
        self.video.as_ref()?.frame(self.devices.video.as_ref()?)
    }

    pub(crate) fn video_needs_capture(
        &self,
        vm: &kvm_ioctls::VmFd,
        previous_mode: &mut Option<video::Mode>,
    ) -> Result<bool> {
        let mode = self.devices.video.as_ref().and_then(video::Registers::mode);
        let mode_changed = *previous_mode != mode;
        *previous_mode = mode;
        let Some(mode) = mode else {
            return Ok(mode_changed);
        };
        if self.video_mapped.is_none() {
            return Ok(mode_changed);
        }
        if !self.video_dirty_logging {
            anyhow::bail!("video dirty logging unavailable");
        }
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if page_size <= 0 {
            anyhow::bail!("video dirty log page size unavailable");
        }
        let dirty = vm.get_dirty_log(10, self.video.as_ref().unwrap().size())?;
        Ok(mode_changed || video::visible_pages_dirty(&dirty, mode, page_size as usize))
    }

    pub(crate) fn video_dirty_logging_enabled(&self) -> bool {
        self.video_dirty_logging
    }

    pub(crate) fn set_video_dirty_logging(&mut self, vm: &kvm_ioctls::VmFd, enabled: bool) -> bool {
        if self.video.is_none() || !self.video_dirty_supported {
            return self.video_dirty_logging;
        }
        if self.video_dirty_logging == enabled {
            return enabled;
        }
        if let (Some(base), Some(video)) = (self.video_mapped, &self.video) {
            let region = kvm_bindings::kvm_userspace_memory_region {
                slot: 10,
                flags: if enabled {
                    kvm_bindings::KVM_MEM_LOG_DIRTY_PAGES
                } else {
                    0
                },
                guest_phys_addr: base,
                memory_size: video.size() as u64,
                userspace_addr: video.host(),
            };
            if let Err(error) = unsafe { vm.set_user_memory_region(region) } {
                eprintln!("change video dirty logging failed; using previous mode: {error}");
                self.video_dirty_supported = false;
                return self.video_dirty_logging;
            }
        }
        self.video_dirty_logging = enabled;
        enabled
    }

    pub(crate) fn save_video(&self, path: &Path) -> Result<()> {
        if let Some(video) = &self.video {
            video.save(path)?;
        }
        Ok(())
    }

    pub(crate) fn sync_video_mapping(&mut self, vm: &kvm_ioctls::VmFd) -> Result<()> {
        let Some(video) = &self.video else {
            return Ok(());
        };
        let slot = DEVS.len() + self.devices.extra_nics.len() + self.devices.extra_blocks.len();
        let pci = &self.devices.pci[slot];
        let bar_mask = !((video.size() as u32) - 1);
        let base = u64::from(le32(pci, 0x10) & bar_mask);
        let wanted =
            (pci[4] & 2 != 0 && base >= 0x8000_0000 && base + video.size() as u64 <= 0xfd00_0000)
                .then_some(base);
        if self.video_mapped != wanted {
            if let Some(old) = self.video_mapped.take() {
                unsafe {
                    vm.set_user_memory_region(kvm_bindings::kvm_userspace_memory_region {
                        slot: 10,
                        flags: 0,
                        guest_phys_addr: old,
                        memory_size: 0,
                        userspace_addr: 0,
                    })?;
                }
            }
            if let Some(base) = wanted {
                let mut region = kvm_bindings::kvm_userspace_memory_region {
                    slot: 10,
                    flags: if self.video_dirty_logging {
                        kvm_bindings::KVM_MEM_LOG_DIRTY_PAGES
                    } else {
                        0
                    },
                    guest_phys_addr: base,
                    memory_size: video.size() as u64,
                    userspace_addr: video.host(),
                };
                unsafe {
                    if let Err(error) = vm.set_user_memory_region(region) {
                        eprintln!("video dirty logging unavailable; using full capture: {error}");
                        region.flags = 0;
                        vm.set_user_memory_region(region)?;
                        self.video_dirty_logging = false;
                        self.video_dirty_supported = false;
                    }
                }
                self.video_mapped = Some(base);
            }
        }
        if let Some(host) = video.rom_host() {
            let base = u64::from(le32(pci, 0x30) & 0xffff_0000);
            let wanted =
                (pci[0x30] & 1 != 0 && (0x8000_0000..0xff00_0000).contains(&base)).then_some(base);
            if self.video_rom_mapped != wanted {
                if let Some(old) = self.video_rom_mapped.take() {
                    unsafe {
                        vm.set_user_memory_region(kvm_bindings::kvm_userspace_memory_region {
                            slot: 11,
                            flags: 0,
                            guest_phys_addr: old,
                            memory_size: 0,
                            userspace_addr: 0,
                        })?;
                    }
                }
                if let Some(base) = wanted {
                    unsafe {
                        vm.set_user_memory_region(kvm_bindings::kvm_userspace_memory_region {
                            slot: 11,
                            flags: kvm_bindings::KVM_MEM_READONLY,
                            guest_phys_addr: base,
                            memory_size: video::ROM_SIZE as u64,
                            userspace_addr: host,
                        })?;
                    }
                    self.video_rom_mapped = Some(base);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn set_cdrom(&mut self, path: &str) -> Result<()> {
        let next = Cd::open(path)?;
        self.cd[0] = next;
        self.cfg.cdrom = path.into();
        self.ide[1].change_media();
        Ok(())
    }

    pub(crate) fn snapshot_seed(&self) -> Option<(&[u8], &Channel)> {
        self.cd[1]
            .as_ref()?
            .image()
            .map(|image| (image, &self.ide[1]))
    }

    pub(crate) fn lan_leases(&self) -> impl Iterator<Item = &crate::api::LanLease> {
        self.network
            .iter()
            .chain(&self.extra_networks)
            .filter_map(Network::lease)
    }

    pub(crate) fn monitor_network(&mut self, monitors: &mut Vec<NetworkMonitor>) {
        let interfaces = self.network.iter_mut().chain(&mut self.extra_networks);
        if monitors.is_empty() {
            monitors.extend(interfaces.map(|network| network.monitor()));
        } else {
            for (network, monitor) in interfaces.zip(monitors) {
                network.continue_monitor(monitor);
            }
        }
    }

    pub fn now(&self) -> u64 {
        self.devices
            .elapsed
            .saturating_add(self.clock.elapsed().as_nanos() as u64)
    }
    pub fn freeze_clock(&mut self) {
        self.devices.elapsed = self.now();
        self.clock = Instant::now();
    }
    pub fn resume_clock(&mut self) {
        self.clock = Instant::now();
    }

    pub(crate) fn sync_rtc_from_host(&mut self) {
        let seconds = unsafe { libc::time(std::ptr::null_mut()) };
        self.devices
            .cmos
            .sync_calendar(self.devices.elapsed, seconds);
    }
    pub fn take_output(&mut self) -> Vec<u8> {
        self.serial_at[0] = None;
        std::mem::take(&mut self.devices.uart.output)
    }

    pub(crate) fn take_log_output(&mut self) -> Vec<u8> {
        self.serial_at[1] = None;
        self.devices
            .log_uart
            .as_mut()
            .map_or_else(Vec::new, |uart| std::mem::take(&mut uart.output))
    }

    pub(crate) fn ready_serial_output(&mut self) -> [Vec<u8>; 2] {
        let now = self.now();
        [
            if self.serial_at[0].is_none_or(|at| now >= at) {
                self.take_output()
            } else {
                Vec::new()
            },
            if self.serial_at[1].is_none_or(|at| now >= at) {
                self.take_log_output()
            } else {
                Vec::new()
            },
        ]
    }

    pub(crate) fn take_wakeup(&mut self) -> bool {
        std::mem::take(&mut self.wake_worker)
    }

    pub(crate) fn guest_agent_cid(&self) -> Option<u32> {
        self.vsock.as_ref().map(crate::vsock::Device::cid)
    }

    pub(crate) fn attach_hot_disk(&mut self, mut disk: Disk, serial: [u8; 20]) -> Result<u8> {
        anyhow::ensure!(self.devices.hot_disk_pci.len() == HOT_DISK_COUNT, "hotplug is disabled");
        let index = (self.extra_disks.len()..HOT_DISK_COUNT)
            .find(|&index| self.hot_disks[index].is_none())
            .context("no free data disk slot")?;
        disk.set_serial(serial);
        let mut config = vec![0; 256];
        virtio_block(&mut config, 0xc800 + index as u32 * HOT_DISK_BAR_SIZE);
        self.devices.hot_disk_pci[index] = Some(config);
        self.hot_disks[index] = Some(HotDisk { disk, block: Virtio::default(), pending: false });
        Ok(FIRST_DATA_DISK + index as u8)
    }

    pub(crate) fn detach_hot_disk(&mut self, slot: u8, serial: &[u8; 20]) -> Result<()> {
        let index = slot.checked_sub(FIRST_DATA_DISK).map(usize::from)
            .filter(|&index| index < HOT_DISK_COUNT).context("invalid hotplug slot")?;
        let hot = self.hot_disks[index].as_mut().context("disk slot is empty")?;
        anyhow::ensure!(hot.disk.serial() == serial, "disk attachment changed");
        anyhow::ensure!(!hot.pending, "disk I/O has not completed");
        hot.disk.detach().context("flush and release hotplug disk")?;
        self.devices.hot_disk_pci[index] = None;
        self.hot_disks[index] = None;
        self.refresh_irq();
        Ok(())
    }

    pub(crate) fn hot_disk_capacity(&self) -> u64 {
        self.hot_disks.iter().flatten().map(|disk| disk.disk.len).sum()
    }

    pub(crate) fn set_waker(&self, worker: &std::sync::Arc<crate::wake::Wake>) {
        for network in self.network.iter().chain(&self.extra_networks) {
            network.set_waker(worker.clone());
        }
        for fs in [&self.virtiofs, &self.transfer].into_iter().flatten() {
            fs.set_waker(worker.clone());
        }
    }

    pub(crate) fn poll_descriptors(
        &self,
        descriptors: &mut Vec<libc::pollfd>,
        gpu_events: &mut Vec<std::sync::Arc<std::fs::File>>,
    ) {
        if let Some(vsock) = &self.vsock {
            descriptors.extend(vsock.call_events().iter().map(crate::wake::readable));
        }
        // A vCPU can replace the VFIO eventfds while the board lock is released.
        gpu_events.clear();
        for gpu in &self.gpus {
            gpu_events.extend_from_slice(gpu.irq_events());
        }
        descriptors.extend(
            gpu_events.iter().map(|fd| crate::wake::readable(fd.as_ref())),
        );
    }

    pub(crate) fn sync_virtiofs_ioevents(&mut self, vm: &kvm_ioctls::VmFd) -> Result<()> {
        let share = self.devices.share_index();
        for (fs, index) in [
            (&mut self.virtiofs, share),
            (&mut self.transfer, self.devices.pci.len() - 1),
        ] {
            if let Some(fs) = fs {
                let config = &self.devices.pci[index];
                let base = u64::from(le32(config, 0x10) & !0x7fff);
                fs.sync_ioevents(vm, (config[4] & 2 != 0 && base != 0).then_some(base))?;
            }
        }
        Ok(())
    }

    pub(crate) fn attach_virtiofs_vm(&mut self, vm: std::sync::Arc<kvm_ioctls::VmFd>) {
        for fs in [&mut self.virtiofs, &mut self.transfer]
            .into_iter()
            .flatten()
        {
            fs.attach_vm(vm.clone());
        }
    }

    pub(crate) fn poll_timeout(&self) -> Option<Duration> {
        if self.block_pending || self.extra_block_pending.iter().any(|pending| *pending)
            || self.hot_disks.iter().flatten().any(|disk| disk.pending) {
            return Some(Duration::ZERO);
        }
        let now = self.now();
        let timer = self
            .devices
            .uart
            .deadline()
            .into_iter()
            .chain(
                self.devices
                    .log_uart
                    .as_ref()
                    .and_then(uart::Uart::deadline),
            )
            .chain(self.devices.cmos.deadline(now))
            .chain(self.serial_at.into_iter().flatten())
            .chain(self.cfg.memory_stats.then_some(self.next_memory_sample))
            .min()
            .map(|at| Duration::from_nanos(at.saturating_sub(now)));
        let mut timeout = timer
            .into_iter()
            .chain(self.rtl.as_ref().and_then(rtl::Rtl::timer_timeout))
            .min();
        // A batch can leave queued packets. Only retry immediately if the guest
        // has buffers, otherwise wait for the next receive-queue notification.
        if let Some(network) = &self.network
            && network.has_frames()
        {
            let cmd = self.devices.pci[3][4];
            let ready = self.rtl.as_ref().map_or_else(
                || self.devices.nic.can_receive(&self.memory, cmd),
                |rtl| rtl.can_receive(cmd & 4 != 0),
            );
            if ready {
                return Some(Duration::ZERO);
            }
        }
        for (i, network) in self.extra_networks.iter().enumerate() {
            let cmd = self.devices.pci[DEVS.len() + i][4];
            if network.has_frames() && self.devices.extra_nics[i].virtio.can_receive(&self.memory, cmd) {
                return Some(Duration::ZERO);
            }
        }
        // Only active userspace socket pumps still require periodic service.
        if self
            .network
            .iter()
            .chain(&self.extra_networks)
            .any(Network::needs_poll)
        {
            let interval = Duration::from_millis(1);
            timeout = Some(timeout.map_or(interval, |t| t.min(interval)));
        }
        timeout
    }
    pub fn input(&mut self, data: &[u8]) -> bool {
        let queue = &mut self.devices.uart.input;
        if queue.len() + data.len() > SERIAL_CAPACITY {
            self.input_needed = data.len();
            return false;
        }
        self.input_needed = 0;
        queue.extend(data);
        self.refresh_irq();
        true
    }

    pub(crate) fn graphic_input(&mut self, input: &ps2::Input) -> bool {
        let Some(_) = &self.video else {
            return false;
        };
        let accepted = match input {
            ps2::Input::Key { code, down } => self.devices.ps2.key(code, *down),
            ps2::Input::Mouse { dx, dy, buttons } => {
                self.devices.ps2.mouse(*dx, *dy, *buttons);
                true
            }
            ps2::Input::Wheel { steps } => {
                self.devices.ps2.wheel(*steps);
                true
            }
        };
        self.refresh_irq();
        accepted
    }

    pub fn update_irq(&mut self, vm: &kvm_ioctls::VmFd) -> Result<()> {
        let retrigger = std::mem::take(&mut self.ps2_retrigger) & self.irq_applied;
        for line in [1u32, 12] {
            let bit = 1u16 << line;
            if retrigger & bit != 0 {
                vm.set_irq_line(line, false)?;
                self.irq_applied &= !bit;
            }
        }
        let mut changed = self.irq_applied ^ self.devices.irq;
        while changed != 0 {
            let line = changed.trailing_zeros();
            let bit = 1 << line;
            vm.set_irq_line(line, self.devices.irq & bit != 0)?;
            self.irq_applied ^= bit;
            changed &= !bit;
        }
        Ok(())
    }

    pub(crate) fn poll_gpu_interrupts(&mut self, vm: &kvm_ioctls::VmFd) -> Result<()> {
        for gpu in &mut self.gpus {
            gpu.poll_interrupts(vm)?;
        }
        Ok(())
    }

    fn refresh_irq(&mut self) {
        let d = &mut self.devices;
        let primary_nic = self
            .rtl
            .as_ref()
            .map_or(d.nic.interrupt != 0, rtl::Rtl::irq)
            && d.pci[3][5] & 4 == 0;
        let nic = primary_nic
            || d.extra_nics
                .iter()
                .zip(&d.pci[DEVS.len()..DEVS.len() + d.extra_nics.len()])
                .any(|(nic, pci)| nic.virtio.interrupt != 0 && pci[5] & 4 == 0);
        let block = d.block.interrupt != 0 && d.pci[4][5] & 4 == 0
            || d.extra_blocks
                .iter()
                .zip(
                    &d.pci[DEVS.len() + d.extra_nics.len()
                        ..DEVS.len() + d.extra_nics.len() + d.extra_blocks.len()],
                )
                .any(|(block, pci)| block.interrupt != 0 && pci[5] & 4 == 0)
            || self.hot_disks.iter().zip(&d.hot_disk_pci).any(|(disk, pci)| {
                disk.as_ref().zip(pci.as_ref()).is_some_and(|(disk, pci)| disk.block.interrupt != 0 && pci[5] & 4 == 0)
            });
        let virtiofs = [
            (&self.virtiofs, d.share_index()),
            (&self.transfer, d.pci.len() - 1),
        ]
        .into_iter()
        .any(|(fs, index)| {
            fs.as_ref()
                .is_some_and(|v| !v.msix_enabled() && v.interrupt() && d.pci[index][5] & 4 == 0)
        });
        let rtc = d.cmos.bytes[0xc] & d.cmos.bytes[0xb] & 0x70 != 0;
        d.cmos.bytes[0xc] = d.cmos.bytes[0xc] & 0x7f | (u8::from(rtc) << 7);
        d.irq = (u16::from(d.ps2.irq_keyboard()) << 1)
            | (u16::from(d.ps2.irq_mouse()) << 12)
            | (u16::from(d.log_uart.as_ref().is_some_and(uart::Uart::irq)) << 3)
            | (u16::from(d.uart.irq()) << 4)
            | (u16::from(rtc) << 8)
            | (u16::from(nic) << NIC_IRQ)
            | (u16::from(block || virtiofs || self.vsock.as_ref().zip(d.vsock_pci.as_ref()).is_some_and(|(device,pci)| device.interrupt() && pci[5] & 4 == 0) || self.dxg.as_ref().is_some_and(crate::dxg::Device::interrupt)) << 10)
            | (u16::from(d.balloon.interrupt != 0 && d.pci[6][5] & 4 == 0) << 5)
            | (u16::from(self.ide[0].irq()) << 14)
            | (u16::from(self.ide[1].irq()) << 15);
    }

    pub(crate) fn process_block(&mut self) {
        if std::mem::take(&mut self.block_pending)
            && let Some(disk) = self.disk.as_mut()
        {
            let command = self.devices.pci[4][4];
            if command & 1 != 0 {
                self.block_pending =
                    self.devices
                        .block
                        .block(&mut self.memory, disk, command, false);
            }
            self.refresh_irq();
        }
        for i in 0..self.extra_disks.len() {
            if !std::mem::take(&mut self.extra_block_pending[i]) {
                continue;
            }
            let slot = DEVS.len() + self.extra_networks.len() + i;
            let command = self.devices.pci[slot][4];
            if command & 1 != 0 {
                self.extra_block_pending[i] = self.devices.extra_blocks[i].block(
                    &mut self.memory,
                    &mut self.extra_disks[i],
                    command,
                    false,
                );
            }
        }
        for (disk, pci) in self.hot_disks.iter_mut().zip(&self.devices.hot_disk_pci) {
            if let Some((disk, pci)) = disk.as_mut().zip(pci.as_ref())
                && std::mem::take(&mut disk.pending) && pci[4] & 1 != 0
            {
                disk.pending = disk.block.block(&mut self.memory, &mut disk.disk, pci[4], false);
            }
        }
        self.refresh_irq();
    }

    pub(crate) fn take_memory_sample(&mut self) -> Option<crate::virtio::MemoryUsage> {
        self.memory_sample.take()
    }

    pub fn poll(&mut self) {
        self.process_block();
        if let Some(vsock) = self.vsock.as_mut() {
            vsock.poll();
            self.refresh_irq();
        }
        for fs in [&mut self.virtiofs, &mut self.transfer]
            .into_iter()
            .flatten()
        {
            fs.poll();
        }
        let now = self.now();
        if self.cfg.memory_stats && now >= self.next_memory_sample {
            self.next_memory_sample = now + 1_000_000_000;
            if let Some(sample) = self
                .devices
                .balloon
                .poll_memory_stats(&mut self.memory, self.devices.pci[6][4])
            {
                // A restored queue can still contain a sample from the source VM.
                if self.stats_primed {
                    self.memory_sample = sample;
                }
                self.stats_primed = true;
            }
        }
        self.devices.cmos.poll(now);
        self.devices.uart.advance(now);
        if let Some(uart) = &mut self.devices.log_uart {
            uart.advance(now);
        }
        if let Some(network) = &mut self.network {
            network.poll();
            let cmd = self.devices.pci[3][4];
            if let Some(rtl) = &mut self.rtl {
                rtl.poll(cmd & 4 != 0, &mut self.memory, network);
            } else {
                self.devices.nic.rx(&mut self.memory, network, cmd);
            }
        }
        let extra_nic_count = self.devices.extra_nics.len();
        for ((network, nic), pci) in self
            .extra_networks
            .iter_mut()
            .zip(&mut self.devices.extra_nics)
            .zip(&self.devices.pci[DEVS.len()..DEVS.len() + extra_nic_count])
        {
            network.poll();
            nic.virtio.rx(&mut self.memory, network, pci[4]);
        }
        self.refresh_irq();
    }

    pub fn io(&mut self, port: u16, width: usize, value: u32, write: bool) -> Result<u32> {
        let mut data = value.to_le_bytes();
        let pci = self.devices.pci_addr;
        if (0xcfc..=0xcff).contains(&port) && pci & 0x80ff0000 == 0x80000000 {
            let id = (pci >> 8) as u8;
            if id == crate::dxg::PCI_ID
                && let Some(dxg) = self.dxg.as_mut()
            {
                let offset = (pci & 0xfc) as usize + usize::from(port - 0xcfc);
                dxg.config(offset, &mut data[..width], write);
                self.refresh_irq();
                return Ok(u32::from_le_bytes(data));
            }
            if id & 7 == 0 && id >> 3 >= crate::gpu::FIRST_SLOT {
                let index = usize::from((id >> 3) - crate::gpu::FIRST_SLOT);
                if let Some(gpu) = self.gpus.get_mut(index) {
                    let offset = (pci & 0xfc) as usize + usize::from(port - 0xcfc);
                    gpu.config(offset, &mut data[..width], write)?;
                    if write {
                        gpu.sync_mappings()?;
                        self.wake_worker = true;
                    }
                    return Ok(u32::from_le_bytes(data));
                }
            }
        }
        // The ordinary PC devices occupy fixed legacy and VirtIO ports.
        if port >= 0x1000 {
            for gpu in &mut self.gpus {
                if gpu.access(u64::from(port), &mut data[..width], write, true)? {
                    self.wake_worker |= write;
                    return Ok(u32::from_le_bytes(data));
                }
            }
        }
        if let Some(dxg) = self.dxg.as_mut()
            && let Some(result) = dxg.io(&mut self.memory, port, width, value, write)
        {
            self.refresh_irq();
            return Ok(result);
        }
        let result = self.port(port, width, value, write);
        let share = self.devices.share_index();
        for (fs, index) in [
            (&mut self.virtiofs, share),
            (&mut self.transfer, self.devices.pci.len() - 1),
        ] {
            if let Some(fs) = fs {
                fs.set_msix_control(le16(&self.devices.pci[index], 0x86));
            }
        }
        self.refresh_irq();
        Ok(result)
    }

    fn port(&mut self, port: u16, width: usize, value: u32, write: bool) -> u32 {
        let d = &mut self.devices;
        for (disk, config) in self.hot_disks.iter_mut().zip(&d.hot_disk_pci) {
            let Some((disk, config)) = disk.as_mut().zip(config.as_ref()) else { continue; };
            let base = le32(config, 0x10) & !(HOT_DISK_BAR_SIZE - 1);
            let port = u32::from(port);
            if config[4] & 1 == 0 || base == 0 || port < base || port - base + width as u32 > HOT_DISK_BAR_SIZE { continue; }
            let offset = (port - base) as usize;
            if offset == 16 && width == 2 && write && value == 0 && disk.block.can_defer_block(config[4]) {
                if !disk.pending {
                    disk.pending = disk.block.block(&mut self.memory, &mut disk.disk, config[4], true);
                    self.wake_worker |= disk.pending;
                }
                return 0;
            }
            return disk.block.io(Kind::Block, offset, width, value, write, &mut self.memory, Some(&mut disk.disk), None, &mut d.mac, config[4]);
        }
        if let Some(video) = &mut d.video
            && matches!(port, 0x1ce | 0x1cf)
        {
            return video.port(port, value, write);
        }
        if (0xcf8..=0xcff).contains(&port) && !(port == 0xcf9 && width == 1) {
            if write && port >= 0xcfc && d.pci_addr & 0x80ff0000 == 0x80000000 {
                let slot = ((d.pci_addr >> 11) & 31) as usize;
                self.wake_worker |= slot == 3
                    || (DEVS.len()..DEVS.len() + d.extra_nics.len()).contains(&slot);
            }
            let mut out = [0; 4];
            for (i, byte) in out[..width].iter_mut().enumerate() {
                *byte = pci_access(
                    d,
                    port + i as u16,
                    value.to_le_bytes()[i],
                    write,
                    self.rtl.is_some(),
                );
            }
            return u32::from_le_bytes(out);
        }
        if port == 0xcf9 {
            if write {
                d.reset = value as u8 & 6;
                if d.reset == 6 {
                    self.event = Some(Event::Reset);
                }
            }
            return u32::from(d.reset);
        }
        let pm = le16(&d.pci[5], 0x40) & 0xffc0;
        if (0x600..0x60c).contains(&port)
            || pm != 0 && d.pci[5][0x80] & d.pci[5][4] & 1 != 0 && port >= pm && port - pm < 12
        {
            let offset = if (0x600..0x60c).contains(&port) {
                port - 0x600
            } else {
                port - pm
            } as usize;
            return self.pm(offset, width, value, write);
        }
        for (slot, kind, size) in [
            (
                3,
                Kind::Network,
                if self.rtl.is_some() {
                    256
                } else {
                    NIC_BAR_SIZE
                },
            ),
            (4, Kind::Block, block_bar_size(d.discard_block_bar)),
            (
                6,
                Kind::Balloon {
                    reporting: self.cfg.free_page_reporting,
                    stats: self.cfg.memory_stats,
                },
                64,
            ),
        ]
        .into_iter()
        .chain(
            (DEVS.len()..DEVS.len() + d.extra_nics.len())
                .map(|slot| (slot, Kind::Network, NIC_BAR_SIZE)),
        )
        .chain(
            (DEVS.len() + d.extra_nics.len()
                ..DEVS.len() + d.extra_nics.len() + d.extra_blocks.len())
                .map(|slot| (slot, Kind::Block, 64)),
        ) {
            let config = &d.pci[slot];
            let base = le32(config, 0x10) & !(size - 1);
            let port = u32::from(port);
            if config[4] & 1 == 0 || base == 0 || port < base || port - base + width as u32 > size {
                continue;
            }
            let offset = (port - base) as usize;
            let cmd = config[4];
            if slot == 3 && self.rtl.is_some() {
                return self.rtl_io(offset, width, value, write);
            }
            if matches!(kind, Kind::Network) && write {
                // RX buffers, TX requests and device status can all unblock work.
                self.wake_worker = true;
            }
            if slot >= DEVS.len() && slot < DEVS.len() + d.extra_nics.len() {
                let i = slot - DEVS.len();
                let nic = &mut d.extra_nics[i];
                return nic.virtio.io(
                    kind,
                    offset,
                    width,
                    value,
                    write,
                    &mut self.memory,
                    None,
                    self.extra_networks.get_mut(i),
                    &mut nic.mac,
                    cmd,
                );
            }
            if slot >= DEVS.len() + d.extra_nics.len() {
                let i = slot - DEVS.len() - d.extra_nics.len();
                let v = &mut d.extra_blocks[i];
                if offset == 16 && width == 2 && write && value == 0 && v.can_defer_block(cmd) {
                    if !self.extra_block_pending[i] {
                        self.extra_block_pending[i] =
                            v.block(&mut self.memory, &mut self.extra_disks[i], cmd, true);
                        self.wake_worker |= self.extra_block_pending[i];
                    }
                    return 0;
                }
                return v.io(
                    kind,
                    offset,
                    width,
                    value,
                    write,
                    &mut self.memory,
                    Some(&mut self.extra_disks[i]),
                    None,
                    &mut d.mac,
                    cmd,
                );
            }
            let v = match kind {
                Kind::Block => &mut d.block,
                Kind::Network => &mut d.nic,
                Kind::Balloon { .. } => &mut d.balloon,
                Kind::Dxg => unreachable!("DXG has its own PCI configuration"),
            };
            if slot == 4
                && offset == 16
                && width == 2
                && write
                && value == 0
                && v.can_defer_block(cmd)
            {
                if !self.block_pending
                    && let Some(disk) = self.disk.as_mut()
                {
                    self.block_pending = v.block(&mut self.memory, disk, cmd, true);
                    self.wake_worker |= self.block_pending;
                }
                return 0;
            }
            let reported = v.reported_pages;
            let result = v.io(
                kind,
                offset,
                width,
                value,
                write,
                &mut self.memory,
                self.disk.as_mut(),
                self.network.as_mut(),
                &mut d.mac,
                cmd,
            );
            self.wake_worker |= v.reported_pages != reported;
            return result;
        }
        let ide_cmd = d.pci[2][4];
        if ide_cmd & 1 != 0 {
            let drive = match port {
                0x1f0..=0x1f7 => Some((0, port - 0x1f0)),
                0x170..=0x177 => Some((1, port - 0x170)),
                0x3f6 => Some((0, 8)),
                0x376 => Some((1, 8)),
                _ => None,
            };
            let disk = if self.cfg.disk_controller == "ide" {
                self.disk.as_mut()
            } else {
                None
            };
            if let Some((channel, reg)) = drive {
                return self.ide[channel].io(
                    reg as usize,
                    width,
                    value,
                    write,
                    disk,
                    (channel == 1).then_some(&self.cd),
                    &mut self.memory,
                    ide_cmd & 4 != 0,
                );
            }
            let base = le32(&d.pci[2], 0x20) & !15;
            let offset = u32::from(port).wrapping_sub(base);
            if base != 0 && offset < 16 {
                let channel = (offset / 8) as usize;
                return self.ide[channel].bm(
                    (offset % 8) as usize,
                    width,
                    value,
                    write,
                    disk,
                    (channel == 1).then_some(&self.cd),
                    &mut self.memory,
                    ide_cmd & 4 != 0,
                );
            }
        }
        if port == 0x510 && width == 2 {
            if write {
                self.fw_item = value as u16;
                self.fw_pos = 0;
                if self.fw_item == boot::FW_CFG_CONSOLE_SIZE {
                    let (rows, cols) = self.console_size;
                    self.firmware
                        .insert(self.fw_item, boot::console_size_data(rows, cols));
                }
            }
            return 0;
        }
        let mut out = [0; 4];
        for (i, byte) in out[..width].iter_mut().enumerate() {
            *byte = self.byte(port.wrapping_add(i as u16), value.to_le_bytes()[i], write);
        }
        u32::from_le_bytes(out)
    }

    fn byte(&mut self, port: u16, value: u8, write: bool) -> u8 {
        let now = if matches!(port, 0x3f8..=0x3ff | 0x2f8..=0x2ff | 0x71) {
            self.now()
        } else {
            0
        };
        let d = &mut self.devices;
        match port {
            0x64 if write && value == 0xfe => {
                self.event = Some(Event::Reset);
                0
            }
            0x60 | 0x64 if d.video.is_some() => {
                let result = d.ps2.io(port, value, write);
                if port == 0x60 && !write {
                    self.ps2_retrigger = (u16::from(d.ps2.irq_keyboard()) << 1)
                        | (u16::from(d.ps2.irq_mouse()) << 12);
                }
                result
            }
            0x3f8..=0x3ff | 0x2f8..=0x2ff => {
                let (index, uart) = if port >= 0x3f8 {
                    (0, &mut d.uart)
                } else if let Some(uart) = &mut d.log_uart {
                    (1, uart)
                } else {
                    return 0xff;
                };
                let old_deadline = uart.deadline();
                uart.advance(now);
                let result = if write {
                    uart.write(port & 7, value, now);
                    if self.serial_at[index].is_none() && !uart.output.is_empty() {
                        self.serial_at[index] = Some(now.saturating_add(CONSOLE_BATCH_NS));
                        self.wake_worker = true;
                    }
                    0
                } else {
                    let value = uart.read(port & 7);
                    if index == 0
                        && self.input_needed != 0
                        && uart.input.len() + self.input_needed <= SERIAL_CAPACITY
                    {
                        self.input_needed = 0;
                        self.wake_worker = true;
                    }
                    value
                };
                self.wake_worker |= uart
                    .deadline()
                    .is_some_and(|at| old_deadline.is_none_or(|old| at < old));
                result
            }
            0x70 => {
                if write {
                    d.cmos.index = value & 127;
                }
                d.cmos.index
            }
            0x71 => {
                let old_deadline = d.cmos.deadline(now);
                d.cmos.poll(now);
                let result = if write {
                    d.cmos.write(value, now);
                    0
                } else {
                    d.cmos.read(now)
                };
                self.wake_worker |= d
                    .cmos
                    .deadline(now)
                    .is_some_and(|at| old_deadline.is_none_or(|old| at < old));
                result
            }
            0x511 if !write => {
                let data = self
                    .firmware
                    .get(&self.fw_item)
                    .and_then(|data| data.get(self.fw_pos))
                    .copied()
                    .unwrap_or(0);
                self.fw_pos = self.fw_pos.saturating_add(1);
                data
            }
            0x64 if self.flash.is_none() => 0,
            0x92 => {
                if write && value & 1 != 0 {
                    self.event = Some(Event::Reset);
                }
                2
            }
            0x402 if self.cfg.debug_firmware => {
                if write {
                    let _ = std::io::stderr().write_all(&[value]);
                }
                0xe9
            }
            _ => 255,
        }
    }

    fn pm(&mut self, offset: usize, width: usize, value: u32, write: bool) -> u32 {
        let now = self.now();
        let pm = &mut self.devices.pm;
        if !write {
            p32(
                pm,
                8,
                (u128::from(now) * 3579545 / 1_000_000_000) as u32 & 0xffffff,
            );
        }
        let mut result = [0; 4];
        for (i, byte) in result[..width].iter_mut().enumerate() {
            let at = offset + i;
            if at >= pm.len() {
                break;
            }
            if write {
                let v = value.to_le_bytes()[i];
                if at < 2 {
                    pm[at] &= !v;
                } else if at < 6 {
                    pm[at] = v;
                }
            } else {
                *byte = pm[at];
            }
        }
        if write && le16(pm, 4) & 0x3c00 == 0x3400 {
            self.event = Some(Event::PowerOff);
        }
        u32::from_le_bytes(result)
    }

    fn rtl_io(&mut self, offset: usize, width: usize, value: u32, write: bool) -> u32 {
        let mut result = [0; 4];
        if let (Some(rtl), Some(network)) = (&mut self.rtl, &mut self.network) {
            self.wake_worker |= write;
            let master = self.devices.pci[3][4] & 4 != 0;
            for (i, byte) in result[..width].iter_mut().enumerate() {
                if write {
                    rtl.write(
                        offset + i,
                        value.to_le_bytes()[i],
                        master,
                        &mut self.memory,
                        network,
                    );
                } else {
                    *byte = rtl.read(offset + i);
                }
            }
        }
        u32::from_le_bytes(result)
    }

    pub fn mmio(&mut self, address: u64, data: &mut [u8], write: bool) -> Result<()> {
        if let (Some(vsock), Some(config)) = (&mut self.vsock, &self.devices.vsock_pci) {
            let size = crate::vsock::BAR_SIZE;
            let base = u64::from(le32(config, 0x10) & !(size - 1));
            if config[4] & 2 != 0 && base != 0 && address >= base
                && address - base + data.len() as u64 <= u64::from(size)
            {
                vsock.mmio((address - base) as usize, data, write, &self.memory)?;
                self.refresh_irq();
                return Ok(());
            }
        }
        if let Some(video) = &mut self.devices.video {
            let slot = DEVS.len() + self.devices.extra_nics.len() + self.devices.extra_blocks.len();
            let config = &self.devices.pci[slot];
            let base = u64::from(le32(config, 0x18) & !0xfff);
            if config[4] & 2 != 0
                && base != 0
                && address >= base
                && address - base + data.len() as u64 <= 0x1000
            {
                video.mmio((address - base) as usize, data, write);
                return Ok(());
            }
        }
        let share = self.devices.share_index();
        let mut fs_access = false;
        for (fs, index) in [
            (&mut self.virtiofs, share),
            (&mut self.transfer, self.devices.pci.len() - 1),
        ] {
            if let Some(fs) = fs {
                let config = &self.devices.pci[index];
                let base = u64::from(le32(config, 0x10) & !0x7fff);
                if config[4] & 2 != 0
                    && base != 0
                    && address >= base
                    && address - base + data.len() as u64 <= 0x8000
                {
                    fs.mmio((address - base) as usize, data, write, &self.memory)?;
                    fs_access = true;
                    break;
                }
            }
        }
        if fs_access {
            self.refresh_irq();
            return Ok(());
        }
        for gpu in &mut self.gpus {
            if gpu.access(address, data, write, false)? {
                self.wake_worker |= write;
                return Ok(());
            }
        }
        if let Some(flash) = &mut self.flash
            && address >= boot::UEFI_VAR_BASE
            && address - boot::UEFI_VAR_BASE < flash.data.len() as u64
        {
            for (i, byte) in data.iter_mut().enumerate() {
                let at = (address - boot::UEFI_VAR_BASE) as usize + i;
                if at >= flash.data.len() {
                    if !write {
                        *byte = 255;
                    }
                    continue;
                }
                if write {
                    flash.write(at, *byte);
                } else {
                    *byte = if flash.mode == 1 {
                        flash.status
                    } else {
                        flash.data[at]
                    };
                }
            }
            return Ok(());
        }
        let p = &self.devices.pci[3];
        let base = u64::from(le32(p, 0x14) & !255);
        if self.rtl.is_some()
            && base != 0
            && p[4] & 2 != 0
            && address >= base
            && address - base + data.len() as u64 <= 256
        {
            for (i, byte) in data.iter_mut().enumerate() {
                let v = self.rtl_io((address - base) as usize + i, 1, u32::from(*byte), write);
                if !write {
                    *byte = v as u8;
                }
            }
            self.refresh_irq();
        } else if !write {
            data.fill(255);
        }
        Ok(())
    }

    pub fn flush(&mut self) -> Result<()> {
        if let Some(disk) = &self.disk {
            disk.flush()?;
        }
        for disk in &self.extra_disks {
            disk.flush()?;
        }
        for disk in self.hot_disks.iter().flatten() {
            disk.disk.flush()?;
        }
        if let Some(flash) = &mut self.flash
            && flash.dirty
            && crate::rbd::is_uri(&self.cfg.disk)
        {
            boot::write_rbd_vars(&self.cfg, &flash.data)?;
            flash.dirty = false;
        }
        if let Some(flash) = &mut self.flash
            && flash.dirty
            && let Some(path) = boot::vars_path(&self.cfg)
        {
            let parent = path
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            let mut pending = tempfile::NamedTempFile::new_in(parent)?;
            pending.write_all(&flash.data)?;
            pending.as_file().sync_all()?;
            pending.persist(&path)?;
            flash.dirty = false;
        }
        Ok(())
    }
}

fn virtio_nic(config: &mut [u8], base: u32) {
    p32(config, 0, 0x10001af4);
    p32(config, 0x10, base | 1);
    p32(config, 0x2c, 0x00011af4);
    config[4] = 1;
    config[0xb] = 2;
    config[0x3c] = NIC_IRQ;
    config[0x3d] = 1;
}

fn virtio_block(config: &mut [u8], base: u32) {
    p32(config, 0, 0x10011af4);
    p32(config, 0x10, base | 1);
    p32(config, 0x2c, 0x00021af4);
    config[4] = 1;
    config[0xa] = 0x80;
    config[0xb] = 1;
    config[0x3c] = 10;
    config[0x3d] = 1;
}

fn block_bar_size(discard: bool) -> u32 {
    if discard { DISCARD_BLOCK_BAR_SIZE } else { 64 }
}

fn virtio_fs_pci(config: &mut [u8]) {
    // VirtIO device 26, modern (non-transitional) PCI transport.
    p32(config, 0, 0x105a1af4);
    p32(config, 0x10, 0xf0100000);
    p32(config, 0x2c, 0x001a1af4);
    config[4] = 6;
    config[6] = 0x10;
    config[8] = 1;
    config[0x34] = 0x40;
    config[0xb] = 0xff;
    config[0x3c] = 10;
    config[0x3d] = 1;
    config[0x84] = 0x11;
    config[0x86] = 2; // Three MSI-X vectors: config, hiprio, requests.
    p32(config, 0x88, 0x4000); // Table in BAR 0.
    p32(config, 0x8c, 0x5000); // Pending bit array in BAR 0.
    for (at, next, kind, offset, length) in [
        (0x40, 0x50, 1, 0x0000, 0x1000),
        (0x50, 0x64, 2, 0x1000, 0x1000),
        (0x64, 0x74, 3, 0x2000, 0x1000),
        (0x74, 0x84, 4, 0x3000, 0x1000),
    ] {
        config[at] = 9;
        config[at + 1] = next as u8;
        config[at + 2] = if kind == 2 { 20 } else { 16 };
        config[at + 3] = kind;
        p32(config, at + 8, offset);
        p32(config, at + 12, length);
        if kind == 2 {
            p32(config, at + 16, 4);
        }
    }
}

fn video_pci(config: &mut [u8], has_rom: bool) {
    p32(config, 0, 0x11111234);
    p32(config, 0x10, video::VRAM_BASE as u32 | 8);
    p32(config, 0x18, video::MMIO_BASE as u32);
    if has_rom {
        p32(config, 0x30, video::ROM_BASE as u32 | 1);
    }
    config[4] = 2;
    config[8] = 2;
    config[0xb] = 3;
    config[0xa] = 0x80;
}

fn pci_access(d: &mut Devices, port: u16, value: u8, write: bool, rtl: bool) -> u8 {
    if port < 0xcfc {
        let off = ((port - 0xcf8) * 8) as u32;
        if write {
            d.pci_addr = (d.pci_addr & !(255 << off) | u32::from(value) << off) & 0x80fffffc;
        }
        return (d.pci_addr >> off) as u8;
    }
    if port > 0xcff || d.pci_addr & 0x80ff0000 != 0x80000000 {
        return 255;
    }
    let id = (d.pci_addr >> 8) as u8;
    if id & 7 == 0
        && let Some(index) = (id >> 3).checked_sub(FIRST_DATA_DISK).map(usize::from)
        && let Some(Some(config)) = d.hot_disk_pci.get_mut(index)
    {
        let offset = (d.pci_addr & 0xfc) as usize + usize::from(port - 0xcfc);
        if write {
            config[offset] = match offset {
                4 => value & 5,
                5 => value & 4,
                0x10 => value & !((HOT_DISK_BAR_SIZE - 1) as u8) | 1,
                0x11..=0x13 | 0xc | 0xd => value,
                _ => config[offset],
            };
        }
        return config[offset];
    }
    if id == crate::vsock::SLOT << 3 {
        let Some(config) = d.vsock_pci.as_mut() else { return 255; };
        let offset = (d.pci_addr & 0xfc) as usize + usize::from(port - 0xcfc);
        if write {
            config[offset] = match offset {
                4 => value & 6,
                5 => value & 4,
                0x10..=0x13 => value & ((!(crate::vsock::BAR_SIZE - 1) >> (8 * (offset - 0x10))) as u8),
                0xc | 0xd => value,
                _ => config[offset],
            };
        }
        return config[offset];
    }
    let Some(slot) = DEVS.iter().position(|&dev| dev == id).or_else(|| {
        if id & 7 != 0 {
            return None;
        }
        let number = id >> 3;
        if number >= FIRST_EXTRA_NIC && usize::from(number - FIRST_EXTRA_NIC) < d.extra_nics.len() {
            Some(DEVS.len() + usize::from(number - FIRST_EXTRA_NIC))
        } else if number >= FIRST_DATA_DISK
            && usize::from(number - FIRST_DATA_DISK) < d.extra_blocks.len()
        {
            Some(DEVS.len() + d.extra_nics.len() + usize::from(number - FIRST_DATA_DISK))
        } else if number == SHARE_SLOT && d.virtiofs {
            Some(d.share_index())
        } else if number == TRANSFER_SLOT && d.transfer {
            Some(d.pci.len() - 1)
        } else if number == 21 && d.video.is_some() {
            Some(DEVS.len() + d.extra_nics.len() + d.extra_blocks.len())
        } else {
            None
        }
    }) else {
        return 255;
    };
    let virtiofs =
        (d.virtiofs && slot == d.share_index()) || (d.transfer && slot == d.pci.len() - 1);
    let video = d.video.is_some() && slot == DEVS.len() + d.extra_nics.len() + d.extra_blocks.len();
    let Some(config) = d.pci.get_mut(slot) else {
        return 255;
    };
    if config[0] == 0 {
        return 255;
    }
    let offset = (d.pci_addr & 0xfc) as usize + usize::from(port - 0xcfc);
    if write {
        let extra_nic = slot >= DEVS.len() && slot < DEVS.len() + d.extra_nics.len();
        let extra_block = slot >= DEVS.len() + d.extra_nics.len()
            && slot < DEVS.len() + d.extra_nics.len() + d.extra_blocks.len();
        let size = match slot {
            _ if virtiofs => 0x8000,
            3 if rtl => 256,
            _ if slot == 3 || extra_nic => NIC_BAR_SIZE,
            _ if extra_block => 64,
            4 => block_bar_size(d.discard_block_bar),
            6 => 64,
            _ => 0,
        };
        config[offset] = match offset {
            0x10..=0x13 if video => {
                let video_size = d.video.as_ref().map_or(video::VRAM_SIZE, |v| v.vram_size());
                let mask = !((video_size as u32) - 1) | 8;
                value & ((mask >> (8 * (offset - 0x10))) as u8)
            }
            0x18..=0x1b if video => value & ((0xffff_f000u32 >> (8 * (offset - 0x18))) as u8),
            0x30..=0x33 if video => value & ((0xffff_0001u32 >> (8 * (offset - 0x30))) as u8),
            4 => match slot {
                2 => value & 5 | 2,
                3 if rtl => value & 7,
                _ if virtiofs => value & 6,
                _ if matches!(slot, 3 | 4 | 6) || extra_nic || extra_block => value & 5,
                5 => value & 1,
                _ => value & 3,
            },
            5 if virtiofs => 0,
            0x87 if virtiofs => value & 0xc0,
            5 if matches!(slot, 3 | 4 | 6) || extra_nic || extra_block => value & 4,
            0xc | 0xd => value,
            0x10..=0x13 if size != 0 => {
                if virtiofs {
                    value & (((!(size - 1)) >> (8 * (offset - 0x10))) as u8)
                } else if offset == 0x10 {
                    value & !((size - 1) as u8) | 1
                } else {
                    value
                }
            }
            0x14..=0x17 if slot == 3 && rtl => {
                if offset == 0x14 {
                    0
                } else {
                    value
                }
            }
            0x20..=0x23 if slot == 2 => {
                if offset == 0x20 {
                    value & 0xf0 | 1
                } else {
                    value
                }
            }
            0x40..=0x43 if slot == 2 => value,
            0x40 if slot == 5 => value & 0xc0 | 1,
            0x41 | 0x80 if slot == 5 => value,
            0x3c if slot < 3 => value,
            _ => config[offset],
        };
    }
    config[offset]
}

#[cfg(test)]
mod network_tests {
    use super::*;
    use crate::{api::LanAttachment, net::Lans};

    #[test]
    fn idle_lan_waits_for_frames_and_guest_buffers() -> Result<()> {
        let lans = Lans::default();
        let lan = LanAttachment {
            name: "test".into(),
            cidr: "10.42.0.0/24".into(),
            nat: false,
        };
        let port = lans.attach(std::slice::from_ref(&lan), &[])?.remove(0);
        let peer = lans.attach(&[lan], &[])?.remove(0);
        let mac = port.mac();
        let mut board = Machine::with_networks(
            Boot { nic: "virtio-net".into(), ..Boot::default() },
            Memory::new(256 << 20, &[], None)?,
            None,
            Some(Network::lan(port)?),
            mac,
            Vec::new(),
            None,
            Seed::Boot("test"),
            None,
        )?;
        board.devices.pci[3][4] = 5;
        board.io(0xc108, 4, 1, true)?;
        board.io(0xc112, 1, 4, true)?;
        board.poll();
        board.take_wakeup();
        assert_eq!(board.poll_timeout(), None);

        let mut frame = [0; 60];
        frame[..6].copy_from_slice(&mac);
        frame[6..12].copy_from_slice(&peer.mac());
        assert!(Network::lan(peer)?.send(&frame));
        board.poll();
        assert_eq!(board.poll_timeout(), None);
        assert!(board.memory.write(8192, &[0, 0, 1, 0]));
        board.io(0xc110, 2, 0, true)?;
        assert!(board.take_wakeup());
        assert_eq!(board.poll_timeout(), Some(Duration::ZERO));
        Ok(())
    }
}

#[cfg(test)]
mod hotplug_tests {
    use super::*;

    #[test]
    fn dynamic_slots_keep_other_devices_and_serials_unchanged() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let first_path = temporary.path().join("first.raw");
        let second_path = temporary.path().join("second.raw");
        std::fs::write(&first_path, [0u8; 4096])?;
        std::fs::write(&second_path, [0u8; 4096])?;
        let mut board = Machine::with_networks(
            Boot::default(), Memory::new(256 << 20, &[], None)?, None, None,
            DEFAULT_MAC, Vec::new(), None, Seed::Boot("test"), None,
        )?;
        // Exercise the slot and device model without opening a KVM/vhost fd.
        board.devices.hot_disk_pci = vec![None; HOT_DISK_COUNT];
        let first = *b"remu-000000000000001";
        let second = *b"remu-000000000000002";
        let slot_a = board.attach_hot_disk(Disk::open(&first_path, 0)?, first)?;
        let slot_b = board.attach_hot_disk(Disk::open(&second_path, 0)?, second)?;
        assert_eq!((slot_a, slot_b), (13, 14));
        assert_eq!(board.hot_disk_capacity(), 8192);
        assert!(board.detach_hot_disk(slot_a, &second).is_err());
        board.detach_hot_disk(slot_a, &first)?;
        assert!(board.devices.hot_disk_pci[0].is_none());
        assert_eq!(board.hot_disks[1].as_ref().unwrap().disk.serial(), &second);
        board.devices.pci_addr = 0x8000_0000 | u32::from(slot_b) << 11;
        assert_eq!(pci_access(&mut board.devices, 0xcfc, 0, false, false), 0xf4);
        board.devices.pci_addr = 0x8000_0000 | u32::from(slot_a) << 11;
        assert_eq!(pci_access(&mut board.devices, 0xcfc, 0, false, false), 0xff);
        assert_eq!(board.attach_hot_disk(Disk::open(&first_path, 0)?, first)?, slot_a);
        board.detach_hot_disk(slot_a, &first)?;
        board.detach_hot_disk(slot_b, &second)?;
        assert_eq!(board.hot_disk_capacity(), 0);
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct Cmos {
    bytes: Vec<u8>,
    index: u8,
    seconds: i64,
    period: u64,
    last_second: i64,
}
impl Cmos {
    fn new(low: usize, cd: bool) -> Self {
        let mut bytes = vec![0; 128];
        bytes[0xa] = 0x26;
        bytes[0xb] = 2;
        bytes[0xd] = 0x80;
        bytes[0x14] = 2;
        let kib = low >> 10;
        p16(&mut bytes, 0x15, 640);
        p16(&mut bytes, 0x17, (kib - 1024).min(65535) as u16);
        p16(&mut bytes, 0x30, (kib - 1024).min(65535) as u16);
        p16(&mut bytes, 0x34, ((kib - 16384) / 64) as u16);
        bytes[0x38] = 1;
        bytes[0x3d] = if cd { 0x23 } else { 0x32 };
        let seconds = unsafe { libc::time(std::ptr::null_mut()) };
        Self {
            bytes,
            index: 0,
            seconds,
            period: 0,
            last_second: seconds,
        }
    }
    fn sync_calendar(&mut self, now: u64, seconds: i64) {
        // Preserve the dividers, the latched calendar during a guest write,
        // and pending interrupts. A host adjustment isn't an RTC tick.
        self.seconds = seconds - (now / 1_000_000_000) as i64;
        self.last_second = seconds;
    }

    fn encode(&self, n: i32) -> u8 {
        if self.bytes[0xb] & 4 != 0 {
            n as u8
        } else {
            (((n / 10) << 4) | (n % 10)) as u8
        }
    }
    fn decode(&self, x: u8) -> i32 {
        if self.bytes[0xb] & 4 != 0 {
            i32::from(x)
        } else {
            i32::from(x >> 4) * 10 + i32::from(x & 15)
        }
    }
    fn calendar(&self, now: u64) -> [u8; 10] {
        let time = self.seconds + (now / 1_000_000_000) as i64;
        let mut tm = unsafe { std::mem::zeroed::<libc::tm>() };
        unsafe {
            libc::gmtime_r(&time, &mut tm);
        };
        let h = if self.bytes[0xb] & 2 != 0 {
            self.encode(tm.tm_hour)
        } else {
            self.encode((tm.tm_hour + 11) % 12 + 1) | if tm.tm_hour >= 12 { 128 } else { 0 }
        };
        [
            self.encode(tm.tm_sec),
            self.bytes[1],
            self.encode(tm.tm_min),
            self.bytes[3],
            h,
            self.bytes[5],
            self.encode(tm.tm_wday + 1),
            self.encode(tm.tm_mday),
            self.encode(tm.tm_mon + 1),
            self.encode((tm.tm_year + 1900) % 100),
        ]
    }
    fn read(&mut self, now: u64) -> u8 {
        let i = usize::from(self.index);
        match i {
            0xc => std::mem::take(&mut self.bytes[0xc]),
            0..=9 if self.bytes[0xb] & 0x80 == 0 => self.calendar(now)[i],
            0x32 if self.bytes[0xb] & 0x80 == 0 => {
                let time = self.seconds + (now / 1_000_000_000) as i64;
                let mut tm = unsafe { std::mem::zeroed::<libc::tm>() };
                unsafe {
                    libc::gmtime_r(&time, &mut tm);
                };
                self.encode((tm.tm_year + 1900) / 100)
            }
            _ => self.bytes[i],
        }
    }
    fn write(&mut self, value: u8, now: u64) {
        let i = usize::from(self.index);
        if i == 0xc || i == 0xd {
            return;
        }
        if i == 0xb {
            let old = self.bytes[i];
            if old & 0x80 == 0 && value & 0x80 != 0 {
                let cal = self.calendar(now);
                let index = self.index;
                self.index = 0x32;
                self.bytes[0x32] = self.read(now);
                self.index = index;
                self.bytes[..10].copy_from_slice(&cal);
            }
            if old & 0x80 != 0 && value & 0x80 == 0 {
                let mut tm = unsafe { std::mem::zeroed::<libc::tm>() };
                let h = self.decode(self.bytes[4] & 0x7f);
                tm.tm_hour = if old & 2 != 0 {
                    h
                } else {
                    h % 12 + if self.bytes[4] & 128 != 0 { 12 } else { 0 }
                };
                tm.tm_sec = self.decode(self.bytes[0]);
                tm.tm_min = self.decode(self.bytes[2]);
                tm.tm_mday = self.decode(self.bytes[7]);
                tm.tm_mon = self.decode(self.bytes[8]) - 1;
                tm.tm_year =
                    self.decode(self.bytes[0x32]) * 100 + self.decode(self.bytes[9]) - 1900;
                let time = unsafe { libc::timegm(&mut tm) };
                if time >= 0 {
                    self.seconds = time - (now / 1_000_000_000) as i64;
                }
            }
        }
        if i == 0xa {
            self.period = 0;
            self.bytes[i] = value & 0x7f;
        } else {
            self.bytes[i] = value;
        }
    }
    fn frequency(&self) -> Option<u128> {
        let rate = self.bytes[0xa] & 15;
        let rate = if rate < 3 { rate + 7 } else { rate };
        (self.bytes[0xa] & 15 != 0).then(|| 32768u128 >> (rate - 1))
    }

    fn deadline(&self, now: u64) -> Option<u64> {
        if self.bytes[0xa] & 0x70 != 0x20 {
            return None;
        }
        let missing = self.bytes[0xb] & !self.bytes[0xc];
        let period = if missing & 0x40 != 0 {
            self.frequency().map(|hz| {
                let next = (u128::from(now) * hz / 1_000_000_000) + 1;
                (next * 1_000_000_000).div_ceil(hz) as u64
            })
        } else {
            None
        };
        let calendar = (self.bytes[0xb] & 0x80 == 0 && missing & 0x30 != 0)
            .then(|| (now / 1_000_000_000 + 1) * 1_000_000_000);
        period.into_iter().chain(calendar).min()
    }

    fn poll(&mut self, now: u64) {
        if self.bytes[0xa] & 0x70 != 0x20 {
            return;
        }
        if let Some(hz) = self.frequency() {
            let period = (u128::from(now) * hz / 1_000_000_000) as u64;
            if period != self.period {
                self.period = period;
                self.bytes[0xc] |= 0x40;
            }
        }
        let second = self.seconds + (now / 1_000_000_000) as i64;
        if second != self.last_second && self.bytes[0xb] & 0x80 == 0 {
            self.last_second = second;
            self.bytes[0xc] |= 0x10;
            let cal = self.calendar(now);
            if [1, 3, 5]
                .into_iter()
                .all(|i| self.bytes[i] & 0xc0 == 0xc0 || self.bytes[i] == cal[i - 1])
            {
                self.bytes[0xc] |= 0x20;
            }
        }
    }
}

struct Flash {
    data: Vec<u8>,
    mode: u8,
    status: u8,
    erase: usize,
    dirty: bool,
}
impl Flash {
    fn write(&mut self, off: usize, v: u8) {
        match self.mode {
            2 => {
                let old = self.data[off];
                self.data[off] &= v;
                if self.data[off] != v {
                    self.status |= 0x10;
                }
                self.dirty |= old != self.data[off];
                self.status |= 0x80;
                self.mode = 1;
            }
            3 => {
                if v == 0xd0 && off & !4095 == self.erase {
                    self.data[self.erase..self.erase + 4096].fill(255);
                    self.dirty = true;
                } else {
                    self.status |= 0x20;
                }
                self.status |= 0x80;
                self.mode = 1;
            }
            _ => match v {
                0xff => self.mode = 0,
                0x70 => self.mode = 1,
                0x50 => {
                    self.status = 0;
                    self.mode = 1;
                }
                0x10 | 0x40 => self.mode = 2,
                0x20 => {
                    self.erase = off & !4095;
                    self.mode = 3;
                }
                _ => {}
            },
        }
    }
}
