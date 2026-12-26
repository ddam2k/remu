//! PCI GPU discovery and assignment through the Linux VFIO userspace ABI.
use crate::memory::Memory;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    ffi::CString,
    fs::{self, File, OpenOptions},
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::FileExt,
    },
    path::Path,
    sync::Arc,
};

pub const FIRST_SLOT: u8 = 23;
pub const MAX_DEVICES: usize = 8;
pub const MMIO64_START: u64 = 128 << 30;
pub const MMIO64_END: u64 = 512 << 30;

// Request numbers from the Linux VFIO UAPI. The same numbers are scoped to
// different descriptor types (container, group, PCI device).
const GET_API_VERSION: u64 = 0;
const CHECK_EXTENSION: u64 = 1;
const SET_IOMMU: u64 = 2;
const GROUP_GET_STATUS: u64 = 3;
const GROUP_SET_CONTAINER: u64 = 4;
const GROUP_GET_DEVICE_FD: u64 = 6;
const DEVICE_GET_INFO: u64 = 7;
const DEVICE_GET_REGION_INFO: u64 = 8;
const DEVICE_GET_IRQ_INFO: u64 = 9;
const DEVICE_SET_IRQS: u64 = 10;
const DEVICE_RESET: u64 = 11;
const IOMMU_MAP_DMA: u64 = 13;
const TYPE1V2_IOMMU: usize = 3;
const GROUP_VIABLE: u32 = 1;
const GROUP_CONTAINER_SET: u32 = 2;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Device {
    pub address: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    pub vendor: String,
    pub device: String,
    pub class: String,
    pub driver: Option<String>,
    pub iommu_group: Option<String>,
    pub group_devices: Vec<String>,
    pub available: bool,
    pub reason: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyBackend {
    Cuda,
    Dxg,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ProxyInfo {
    pub backend: ProxyBackend,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cuda: Option<CudaInventory>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CudaInventory {
    pub driver_version: u32,
    pub devices: Vec<CudaDevice>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CudaDevice {
    pub name: String,
    pub total_memory_bytes: u64,
    pub compute_capability: String,
    pub integrated: bool,
}

pub fn valid_address(address: &str) -> bool {
    let b = address.as_bytes();
    b.len() == 12
        && b[4] == b':'
        && b[7] == b':'
        && b[10] == b'.'
        && b[11].is_ascii_digit()
        && b[11] <= b'7'
        && [0, 1, 2, 3, 5, 6, 8, 9]
            .into_iter()
            .all(|i| b[i].is_ascii_hexdigit() && !b[i].is_ascii_uppercase())
        && b[8] <= b'1'
}

pub(crate) fn validate(addresses: &[String]) -> Result<()> {
    ensure!(
        addresses.len() <= MAX_DEVICES,
        "at most {MAX_DEVICES} GPUs per VM"
    );
    ensure!(
        addresses.iter().all(|address| valid_address(address)),
        "invalid GPU PCI address"
    );
    ensure!(
        addresses.iter().collect::<BTreeSet<_>>().len() == addresses.len(),
        "duplicate GPU PCI address"
    );
    Ok(())
}

fn link_name(path: &Path) -> Option<String> {
    fs::read_link(path)
        .ok()?
        .file_name()?
        .to_str()
        .map(str::to_owned)
}

fn open_rw(path: impl AsRef<Path>) -> io::Result<File> {
    OpenOptions::new().read(true).write(true).open(path)
}

// VFIO ioctls use _IO(';', 100 + n), even when they take a pointer.
fn ioctl(file: &File, number: u64, arg: impl Into<usize>) -> io::Result<i32> {
    let result = unsafe { libc::ioctl(file.as_raw_fd(), (0x3b64 + number) as _, arg.into()) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

fn query<T>(file: &File, number: u64, value: &mut T) -> io::Result<i32> {
    ioctl(file, number, value as *mut T as usize)
}

fn group_status(group: &str) -> Result<u32> {
    let container = open_rw("/dev/vfio/vfio").context("open VFIO container")?;
    ensure!(
        ioctl(&container, GET_API_VERSION, 0usize)? == 0
            && ioctl(&container, CHECK_EXTENSION, TYPE1V2_IOMMU)? > 0,
        "VFIO type1v2 IOMMU required"
    );
    let file = open_rw(format!("/dev/vfio/{group}"))?;
    let mut status = [8u32, 0];
    query(&file, GROUP_GET_STATUS, &mut status)?;
    Ok(status[1])
}

pub fn inventory() -> Vec<Device> {
    discover(Path::new("/sys/bus/pci/devices"))
}

fn discover(root: &Path) -> Vec<Device> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut devices = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let read = |name| {
            fs::read_to_string(path.join(name))
                .unwrap_or_default()
                .trim()
                .to_owned()
        };
        let address = entry.file_name().to_string_lossy().into_owned();
        let class = read("class");
        if !valid_address(&address) || !class.starts_with("0x03") {
            continue;
        }
        let driver = link_name(&path.join("driver"));
        let iommu_group = link_name(&path.join("iommu_group"));
        let mut group_devices = fs::read_dir(path.join("iommu_group/devices"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        group_devices.sort();
        let reason = match (&iommu_group, driver.as_deref()) {
            _ if !cfg!(target_arch = "x86_64") => "VM hosting requires x86-64".into(),
            (None, _) => "IOMMU group is unavailable".into(),
            (_, Some(driver)) if driver != "vfio-pci" => {
                format!("bound to {driver}; vfio-pci required")
            }
            (_, None) => "vfio-pci driver required".into(),
            (Some(group), _) => match group_status(group) {
                Ok(flags) if flags & GROUP_CONTAINER_SET != 0 => "IOMMU group is in use".into(),
                Ok(flags) if flags & GROUP_VIABLE != 0 => String::new(),
                Ok(_) => "IOMMU group is not viable".into(),
                Err(error) => format!("VFIO group unavailable: {error}"),
            },
        };
        devices.push(Device {
            address,
            name: String::new(),
            vendor: read("vendor"),
            device: read("device"),
            class,
            driver,
            iommu_group,
            group_devices,
            available: reason.is_empty(),
            reason,
        });
    }
    devices.sort_by(|a, b| a.address.cmp(&b.address));
    devices
}

pub(crate) fn available(addresses: &[String]) -> Result<Vec<Device>> {
    validate(addresses)?;
    if addresses.is_empty() {
        return Ok(Vec::new());
    }
    let inventory = inventory();
    let mut groups = BTreeSet::new();
    addresses
        .iter()
        .map(|address| {
            let device = inventory
                .iter()
                .find(|device| &device.address == address)
                .with_context(|| format!("GPU {address} not found on node"))?;
            ensure!(device.available, "GPU {address}: {}", device.reason);
            ensure!(
                groups.insert(device.iommu_group.clone()),
                "select at most one GPU per IOMMU group"
            );
            Ok(device.clone())
        })
        .collect()
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Region {
    argsz: u32,
    flags: u32,
    index: u32,
    cap_offset: u32,
    size: u64,
    offset: u64,
}

impl Region {
    fn get(file: &File, index: u32) -> Result<Self> {
        let mut region = Self {
            argsz: size_of::<Self>() as u32,
            index,
            ..Self::default()
        };
        query(file, DEVICE_GET_REGION_INFO, &mut region).context("VFIO device region")?;
        Ok(region)
    }
}

#[repr(C)]
struct DmaMap {
    argsz: u32,
    flags: u32,
    vaddr: u64,
    iova: u64,
    size: u64,
}

struct Bar {
    region: Region,
    flags: u32,
    wide: bool,
}

impl Bar {
    fn normalize(&self, address: u64) -> u64 {
        (address & !(self.region.size - 1)) | u64::from(self.flags)
    }
}

fn irq_count(file: &File, index: u32) -> u32 {
    let mut info = [16u32, 0, index, 0];
    if query(file, DEVICE_GET_IRQ_INFO, &mut info).is_ok() && info[1] & 1 != 0 {
        info[3]
    } else {
        0
    }
}

struct Mapping {
    host: usize,
    size: u64,
    guest: Option<u64>,
}

impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.host as *mut libc::c_void, self.size as usize);
        }
    }
}

struct Msix {
    cap: usize,
    table_bar: usize,
    table_offset: u64,
    pba_bar: usize,
    pba_offset: u64,
    table: Vec<u8>,
    pending: Vec<u8>,
}

struct Group {
    file: File,
    kvm: Arc<kvm_ioctls::DeviceFd>,
}

impl Group {
    fn new(file: File, kvm: Arc<kvm_ioctls::DeviceFd>) -> Result<Self> {
        let fd = file.as_raw_fd();
        kvm.set_device_attr(&kvm_bindings::kvm_device_attr {
            group: kvm_bindings::KVM_DEV_VFIO_GROUP,
            attr: u64::from(kvm_bindings::KVM_DEV_VFIO_GROUP_ADD),
            addr: (&fd as *const i32) as u64,
            flags: 0,
        })
        .context("register VFIO group with KVM")?;
        Ok(Self { file, kvm })
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        let fd = self.file.as_raw_fd();
        let _ = self.kvm.set_device_attr(&kvm_bindings::kvm_device_attr {
            group: kvm_bindings::KVM_DEV_VFIO_GROUP,
            attr: u64::from(kvm_bindings::KVM_DEV_VFIO_GROUP_DEL),
            addr: (&fd as *const i32) as u64,
            flags: 0,
        });
    }
}

pub(crate) struct Passthrough {
    // Release MMIO mappings before closing their VFIO device.
    mappings: [Option<Mapping>; 6],
    // The device and group must close before the container releases pinned RAM.
    file: File,
    _group: Group,
    _container: File,
    vm: Arc<kvm_ioctls::VmFd>,
    first_slot: u32,
    config_region: Region,
    config: [u8; 256],
    bars: [Option<Bar>; 6],
    rom: Option<Vec<u8>>,
    msi: Option<usize>,
    msix: Option<Msix>,
    irq_mode: u32,
    events: Vec<Arc<File>>,
}

fn u16_at(data: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(data[at..at + 2].try_into().unwrap())
}
fn u32_at(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
}

impl Passthrough {
    pub(crate) fn open(
        device: &Device,
        memory: &Memory,
        vm: Arc<kvm_ioctls::VmFd>,
        kvm_vfio: Arc<kvm_ioctls::DeviceFd>,
        first_slot: u32,
    ) -> Result<Self> {
        let container = open_rw("/dev/vfio/vfio").context("open VFIO container")?;
        ensure!(
            ioctl(&container, GET_API_VERSION, 0usize)? == 0,
            "unsupported VFIO API version"
        );
        ensure!(
            ioctl(&container, CHECK_EXTENSION, TYPE1V2_IOMMU)? > 0,
            "VFIO type1v2 IOMMU required"
        );
        let group = open_rw(format!(
            "/dev/vfio/{}",
            device.iommu_group.as_deref().unwrap()
        ))?;
        let mut status = [8u32, 0];
        query(&group, GROUP_GET_STATUS, &mut status)?;
        ensure!(
            status[1] & (GROUP_VIABLE | GROUP_CONTAINER_SET) == GROUP_VIABLE,
            "VFIO group is not exclusively available"
        );
        let mut fd = container.as_raw_fd();
        query(&group, GROUP_SET_CONTAINER, &mut fd).context("claim VFIO group")?;
        ioctl(&container, SET_IOMMU, TYPE1V2_IOMMU).context("enable VFIO IOMMU")?;
        let group = Group::new(group, kvm_vfio)?;
        let address = CString::new(device.address.as_str())?;
        let fd = ioctl(&group.file, GROUP_GET_DEVICE_FD, address.as_ptr() as usize)
            .context("open VFIO GPU")?;
        let file = unsafe { File::from_raw_fd(fd) };
        let mut info = [16u32, 0, 0, 0];
        query(&file, DEVICE_GET_INFO, &mut info)?;
        ensure!(info[1] & 3 == 3, "GPU requires PCI function reset support");
        ioctl(&file, DEVICE_RESET, 0usize).context("reset VFIO GPU")?;
        for (iova, offset, size, readonly) in memory.slots() {
            if readonly {
                continue;
            }
            let mut map = DmaMap {
                argsz: size_of::<DmaMap>() as u32,
                flags: 3,
                vaddr: memory.host(offset),
                iova,
                size: size as u64,
            };
            query(&container, IOMMU_MAP_DMA, &mut map)
                .context("map VM RAM for GPU DMA (check locked-memory limit)")?;
        }
        let config_region = Region::get(&file, 7)?;
        ensure!(
            config_region.size >= 256,
            "GPU PCI configuration is too short"
        );
        let mut config = [0u8; 256];
        file.read_exact_at(&mut config, config_region.offset)?;
        ensure!(
            config[0xe] & 0x7f == 0 && config[0xb] == 3,
            "VFIO device is not a GPU endpoint"
        );
        // Expose one endpoint. Physical BARs, ROM, and host interrupt routing stay private.
        config[0xe] = 0;
        config[4..6].copy_from_slice(&0x400u16.to_le_bytes());
        file.write_all_at(&0x400u16.to_le_bytes(), config_region.offset + 4)?;
        config[0x30..0x34].fill(0);
        config[0x3c..0x3e].fill(0);
        let mut bars: [Option<Bar>; 6] = Default::default();
        let mut index = 0;
        while index < 6 {
            let region = Region::get(&file, index as u32)?;
            let offset = 0x10 + index * 4;
            let original = u32_at(&config, offset);
            config[offset..offset + 4].fill(0);
            if region.size == 0 {
                index += 1;
                continue;
            }
            ensure!(
                region.size.is_power_of_two() && region.flags & 3 == 3,
                "unsupported GPU BAR {index}"
            );
            let flags = original & if original & 1 != 0 { 3 } else { 15 };
            let wide = flags & 7 == 4;
            ensure!(!wide || index < 5, "invalid 64-bit GPU BAR");
            config[offset..offset + 4].copy_from_slice(&flags.to_le_bytes());
            bars[index] = Some(Bar {
                region,
                flags,
                wide,
            });
            if wide {
                config[offset + 4..offset + 8].fill(0);
            }
            index += if wide { 2 } else { 1 };
        }
        let mut msi = None;
        let mut msix = None;
        let mut cap = usize::from(config[0x34] & !3);
        let mut previous = 0x34;
        let mut visited = BTreeSet::new();
        while (0x40..=0xfc).contains(&cap) && visited.insert(cap) {
            let next = usize::from(config[cap + 1] & !3);
            match config[cap] {
                5 if cap <= 0xf0 && irq_count(&file, 1) > 0 => {
                    let control = u16_at(&config, cap + 2) & 0x80; // one MSI vector, no per-vector masking
                    config[cap + 2..cap + 4].copy_from_slice(&control.to_le_bytes());
                    config[cap + 4..cap + if control != 0 { 14 } else { 10 }].fill(0);
                    msi = Some(cap);
                }
                0x11 if cap <= 0xf4 => {
                    let control = u16_at(&config, cap + 2) & 0x7ff;
                    let count = usize::from(control) + 1;
                    ensure!(
                        irq_count(&file, 2) as usize >= count,
                        "VFIO cannot expose the GPU MSI-X vectors"
                    );
                    let table = u32_at(&config, cap + 4);
                    let pba = u32_at(&config, cap + 8);
                    let (table_bar, pba_bar) = ((table & 7) as usize, (pba & 7) as usize);
                    let (table_offset, pba_offset) = (u64::from(table & !7), u64::from(pba & !7));
                    let pba_len = count.div_ceil(64) * 8;
                    ensure!(
                        bars.get(table_bar).and_then(Option::as_ref).is_some_and(
                            |bar| table_offset + (count * 16) as u64 <= bar.region.size
                        ) && bars
                            .get(pba_bar)
                            .and_then(Option::as_ref)
                            .is_some_and(|bar| pba_offset + pba_len as u64 <= bar.region.size),
                        "invalid MSI-X table"
                    );
                    config[cap + 2..cap + 4].copy_from_slice(&control.to_le_bytes());
                    let mut table = vec![0; count * 16];
                    for entry in table.chunks_exact_mut(16) {
                        entry[12] = 1;
                    }
                    msix = Some(Msix {
                        cap,
                        table_bar,
                        table_offset,
                        pba_bar,
                        pba_offset,
                        table,
                        pending: vec![0; pba_len],
                    });
                }
                0x10 if cap <= 0xc0 => {
                    // Device reset is performed by the VMM, not a guest FLR write.
                    config[cap + 7] &= !0x10;
                }
                _ => {
                    cap = next;
                    continue;
                }
            }
            config[previous] = cap as u8;
            previous = cap + 1;
            cap = next;
        }
        config[previous] = 0;
        ensure!(
            msi.is_some() || msix.is_some(),
            "GPU requires MSI or MSI-X support"
        );
        let rom = Region::get(&file, 6)
            .ok()
            .filter(|rom| {
                rom.size.is_power_of_two()
                    && rom.size >= 2048
                    && rom.size <= 16 << 20
                    && rom.flags & 1 != 0
            })
            .and_then(|rom| {
                let mut data = vec![0; rom.size as usize];
                file.read_exact_at(&mut data, rom.offset).ok()?;
                data.starts_with(&[0x55, 0xaa]).then_some(data)
            });
        let mappings = std::array::from_fn(|index| {
            let bar = bars[index].as_ref()?;
            // Keep registers and MSI-X table/PBA accesses mediated by the VMM.
            if !bar.wide
                || bar.flags & 8 == 0
                || bar.region.flags & 4 == 0
                || bar.region.size < 4096
                || msix
                    .as_ref()
                    .is_some_and(|msix| msix.table_bar == index || msix.pba_bar == index)
            {
                return None;
            }
            let size = usize::try_from(bar.region.size).ok()?;
            let host = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    size,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    file.as_raw_fd(),
                    bar.region.offset as libc::off_t,
                )
            };
            if host == libc::MAP_FAILED {
                return None;
            }
            Some(Mapping {
                host: host as usize,
                size: bar.region.size,
                guest: None,
            })
        });
        Ok(Self {
            file,
            _group: group,
            _container: container,
            vm,
            first_slot,
            config_region,
            config,
            bars,
            mappings,
            rom,
            msi,
            msix,
            irq_mode: 0,
            events: Vec::new(),
        })
    }

    pub(crate) fn config(&mut self, offset: usize, data: &mut [u8], write: bool) -> Result<()> {
        if offset + data.len() > self.config.len() {
            if !write {
                data.fill(0xff);
            }
            return Ok(());
        }
        if !write {
            data.copy_from_slice(&self.config[offset..offset + data.len()]);
            return Ok(());
        }
        let old_command = u16_at(&self.config, 4);
        for (i, value) in data.iter().copied().enumerate() {
            let at = offset + i;
            let mask = match at {
                4 => 7,
                5 => 0, // INTx always disabled
                0x10..=0x27 => 255,
                0x30..=0x33 if self.rom.is_some() => 255,
                _ if self.msi.is_some_and(|cap| at == cap + 2) => 1,
                _ if self.msi.is_some_and(|cap| {
                    at >= cap + 4
                        && at
                            < cap
                                + if self.config[cap + 2] & 0x80 != 0 {
                                    14
                                } else {
                                    10
                                }
                }) =>
                {
                    255
                }
                _ if self.msix.as_ref().is_some_and(|msix| at == msix.cap + 3) => 0xc0,
                _ => 0,
            };
            self.config[at] = (self.config[at] & !mask) | (value & mask);
        }
        if let Some(rom) = &self.rom {
            let address = u32_at(&self.config, 0x30) & (!(rom.len() as u32 - 1) | 1);
            self.config[0x30..0x34].copy_from_slice(&address.to_le_bytes());
        }
        let mut index = 0;
        while index < 6 {
            let at = 0x10 + 4 * index;
            if let Some(bar) = &self.bars[index] {
                let mut address = u64::from(u32_at(&self.config, at));
                if bar.wide {
                    address |= u64::from(u32_at(&self.config, at + 4)) << 32;
                }
                address = bar.normalize(address);
                self.config[at..at + 4].copy_from_slice(&(address as u32).to_le_bytes());
                if bar.wide {
                    self.config[at + 4..at + 8]
                        .copy_from_slice(&((address >> 32) as u32).to_le_bytes());
                }
                index += if bar.wide { 2 } else { 1 };
            } else {
                self.config[at..at + 4].fill(0);
                index += 1;
            }
        }
        let command = u16_at(&self.config, 4);
        if command != old_command {
            self.file
                .write_all_at(&command.to_le_bytes(), self.config_region.offset + 4)?;
        }
        self.sync_interrupts()
    }

    fn set_irqs(&self, mode: u32, events: &[Arc<File>]) -> Result<()> {
        let mut request = vec![
            20 + events.len() as u32 * 4,
            32 | if events.is_empty() { 1 } else { 4 },
            mode,
            0,
            events.len() as u32,
        ];
        request.extend(events.iter().map(|event| event.as_raw_fd() as u32));
        ioctl(&self.file, DEVICE_SET_IRQS, request.as_ptr() as usize)
            .context("configure VFIO GPU interrupts")?;
        Ok(())
    }

    fn sync_interrupts(&mut self) -> Result<()> {
        let (mode, count) = if let Some(msix) = &self.msix
            && self.config[msix.cap + 3] & 0x80 != 0
        {
            (2, msix.table.len() / 16)
        } else if self.msi.is_some_and(|cap| self.config[cap + 2] & 1 != 0) {
            (1, 1)
        } else {
            (0, 0)
        };
        if mode == self.irq_mode {
            return Ok(());
        }
        if self.irq_mode != 0 {
            self.set_irqs(self.irq_mode, &[])?;
        }
        self.irq_mode = 0;
        self.events.clear();
        let mut events = Vec::new();
        for _ in 0..count {
            let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
            if fd < 0 {
                return Err(io::Error::last_os_error().into());
            }
            events.push(Arc::new(unsafe { File::from_raw_fd(fd) }));
        }
        if mode != 0 {
            self.set_irqs(mode, &events)?;
        }
        self.events = events;
        self.irq_mode = mode;
        Ok(())
    }

    pub(crate) fn access(
        &mut self,
        address: u64,
        data: &mut [u8],
        write: bool,
        port: bool,
    ) -> Result<bool> {
        if !port
            && self.config[4] & 2 != 0
            && let Some(rom) = &self.rom
        {
            let register = u32_at(&self.config, 0x30);
            let base = u64::from(register & !1);
            if register & 1 != 0
                && base != 0
                && address >= base
                && address - base + data.len() as u64 <= rom.len() as u64
            {
                if !write {
                    let offset = (address - base) as usize;
                    data.copy_from_slice(&rom[offset..offset + data.len()]);
                }
                return Ok(true);
            }
        }
        for (index, bar) in self.bars.iter().enumerate() {
            let Some(bar) = bar else { continue };
            let is_port = bar.flags & 1 != 0;
            if port != is_port || self.config[4] & if port { 1 } else { 2 } == 0 {
                continue;
            }
            let at = 0x10 + index * 4;
            let mut base = u64::from(u32_at(&self.config, at) & if port { !3 } else { !15 });
            if bar.wide {
                base |= u64::from(u32_at(&self.config, at + 4)) << 32;
            }
            let Some(offset) = address.checked_sub(base) else {
                continue;
            };
            if base == 0 || offset + data.len() as u64 > bar.region.size {
                continue;
            }
            if let Some(msix) = &mut self.msix {
                for (which, start, bytes, readonly) in [
                    (msix.table_bar, msix.table_offset, &mut msix.table, false),
                    (msix.pba_bar, msix.pba_offset, &mut msix.pending, true),
                ] {
                    if which == index
                        && offset < start + bytes.len() as u64
                        && offset + data.len() as u64 > start
                    {
                        ensure!(
                            offset >= start
                                && offset + data.len() as u64 <= start + bytes.len() as u64,
                            "unaligned MSI-X access"
                        );
                        let pos = (offset - start) as usize;
                        if !write {
                            data.copy_from_slice(&bytes[pos..pos + data.len()]);
                        } else if !readonly {
                            bytes[pos..pos + data.len()].copy_from_slice(data);
                        }
                        return Ok(true);
                    }
                }
            }
            if write {
                self.file.write_all_at(data, bar.region.offset + offset)?;
            } else {
                self.file.read_exact_at(data, bar.region.offset + offset)?;
            }
            return Ok(true);
        }
        Ok(false)
    }

    pub(crate) fn sync_mappings(&mut self) -> Result<()> {
        for (index, mapping) in self.mappings.iter_mut().enumerate() {
            let Some(mapping) = mapping else { continue };
            let at = 0x10 + 4 * index;
            let base = u64::from(u32_at(&self.config, at) & !15)
                | (u64::from(u32_at(&self.config, at + 4)) << 32);
            let wanted = (self.config[4] & 2 != 0
                && base >= MMIO64_START
                && base
                    .checked_add(mapping.size)
                    .is_some_and(|end| end <= MMIO64_END))
            .then_some(base);
            if wanted == mapping.guest {
                continue;
            }
            let slot = self.first_slot + index as u32;
            if let Some(old) = mapping.guest.take() {
                unsafe {
                    self.vm
                        .set_user_memory_region(kvm_bindings::kvm_userspace_memory_region {
                            slot,
                            guest_phys_addr: old,
                            ..Default::default()
                        })?;
                }
            }
            if let Some(base) = wanted {
                let region = kvm_bindings::kvm_userspace_memory_region {
                    slot,
                    guest_phys_addr: base,
                    memory_size: mapping.size,
                    userspace_addr: mapping.host as u64,
                    flags: 0,
                };
                // Overlapping or unsupported KVM memslots fall back to the VFIO region interface.
                if unsafe { self.vm.set_user_memory_region(region) }.is_ok() {
                    mapping.guest = Some(base);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn irq_events(&self) -> &[Arc<File>] {
        &self.events
    }

    pub(crate) fn poll_interrupts(&mut self, vm: &kvm_ioctls::VmFd) -> Result<()> {
        for (index, event) in self.events.iter().enumerate() {
            let mut count = 0u64;
            let result =
                unsafe { libc::read(event.as_raw_fd(), (&mut count as *mut u64).cast(), 8) };
            if result < 0 && io::Error::last_os_error().kind() != io::ErrorKind::WouldBlock {
                return Err(io::Error::last_os_error().into());
            }
            let (address, data) = if self.irq_mode == 2 {
                let msix = self.msix.as_mut().unwrap();
                let entry = &msix.table[index * 16..(index + 1) * 16];
                if count != 0 {
                    msix.pending[index / 8] |= 1 << (index % 8);
                }
                if msix.pending[index / 8] & (1 << (index % 8)) == 0
                    || self.config[msix.cap + 3] & 0x40 != 0
                    || entry[12] & 1 != 0
                {
                    continue;
                }
                msix.pending[index / 8] &= !(1 << (index % 8));
                (
                    u64::from_le_bytes(entry[..8].try_into().unwrap()),
                    u32_at(entry, 8),
                )
            } else {
                if count == 0 {
                    continue;
                }
                let cap = self.msi.unwrap();
                let wide = self.config[cap + 2] & 0x80 != 0;
                let address = u64::from(u32_at(&self.config, cap + 4))
                    | if wide {
                        u64::from(u32_at(&self.config, cap + 8)) << 32
                    } else {
                        0
                    };
                (
                    address,
                    u32::from(u16_at(&self.config, cap + if wide { 12 } else { 8 })),
                )
            };
            if address & 0xfff0_0000 == 0xfee0_0000 {
                vm.signal_msi(kvm_bindings::kvm_msi {
                    address_lo: address as u32,
                    address_hi: (address >> 32) as u32,
                    data,
                    ..Default::default()
                })?;
            }
        }
        Ok(())
    }
}

impl Drop for Passthrough {
    fn drop(&mut self) {
        // Stop DMA and reset before closing the device and releasing the IOMMU mappings.
        let _ = self
            .file
            .write_all_at(&0x400u16.to_le_bytes(), self.config_region.offset + 4);
        if self.irq_mode != 0 {
            let _ = self.set_irqs(self.irq_mode, &[]);
        }
        let _ = ioctl(&self.file, DEVICE_RESET, 0usize);
        for (index, mapping) in self.mappings.iter_mut().enumerate() {
            if let Some(mapping) = mapping
                && let Some(base) = mapping.guest.take()
            {
                let _ = unsafe {
                    self.vm
                        .set_user_memory_region(kvm_bindings::kvm_userspace_memory_region {
                            slot: self.first_slot + index as u32,
                            guest_phys_addr: base,
                            ..Default::default()
                        })
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pci_addresses_are_canonical_and_unique() {
        assert!(valid_address("0000:65:00.0"));
        assert!(valid_address("ab12:ff:1f.7"));
        for invalid in [
            "65:00.0",
            "0000:65:20.0",
            "0000:65:00.8",
            "0000:AB:00.0",
            "../../vfio/0",
        ] {
            assert!(!valid_address(invalid), "{invalid}");
        }
        assert!(validate(&["0000:65:00.0".into(), "0000:65:00.0".into()]).is_err());
    }

    #[test]
    fn discovers_gpu_without_claiming_host_driver() {
        let dir = tempfile::tempdir().unwrap();
        let gpu = dir.path().join("0000:65:00.0");
        let other = dir.path().join("0000:65:00.1");
        fs::create_dir(&gpu).unwrap();
        fs::create_dir(&other).unwrap();
        fs::write(gpu.join("class"), "0x030200\n").unwrap();
        fs::write(gpu.join("vendor"), "0x10de\n").unwrap();
        fs::write(gpu.join("device"), "0x1234\n").unwrap();
        fs::write(other.join("class"), "0x040300\n").unwrap();
        std::os::unix::fs::symlink("../drivers/nvidia", gpu.join("driver")).unwrap();
        let devices = discover(dir.path());
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].address, "0000:65:00.0");
        assert_eq!(devices[0].vendor, "0x10de");
        assert_eq!(devices[0].driver.as_deref(), Some("nvidia"));
        assert!(!devices[0].available);
        assert!(devices[0].iommu_group.is_none());
    }

    #[test]
    fn bar_probe_and_alignment_preserve_64_bit_flags() {
        let bar = Bar {
            region: Region {
                size: 16 << 30,
                ..Default::default()
            },
            flags: 12,
            wide: true,
        };
        assert_eq!(bar.normalize(u64::MAX), 0xffff_fffc_0000_000c);
        assert_eq!(bar.normalize(MMIO64_START + 0x1234), MMIO64_START | 12);
        let bar = Bar {
            region: Region {
                size: 256,
                ..Default::default()
            },
            flags: 1,
            wide: false,
        };
        assert_eq!(bar.normalize(u64::from(u32::MAX)), 0xffff_ff01);
    }

    #[test]
    fn gpu_boot_requires_stable_ram_and_disables_snapshots() {
        let mut boot = crate::api::Boot {
            disk: "guest.raw".into(),
            kernel: "vmlinuz".into(),
            disk_controller: "virtio-blk".into(),
            no_network: true,
            gpu_devices: vec!["0000:65:00.0".into()],
            ..Default::default()
        };
        assert!(crate::boot::validate(&boot).is_ok());
        assert!(!crate::boot::can_snapshot(&boot));
        boot.free_page_reporting = true;
        assert!(crate::boot::validate(&boot).is_err());
    }
}
