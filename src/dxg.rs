//! Experimental VirtIO GPU transport for DXG and CUDA API proxy backends.
//!
//! The protocol carries a Dxg ioctl argument and its pointed-to buffers.
//! Pointers on the wire are offsets within the packet, never host addresses.
mod cuda;
mod worker;

use crate::{
    boot::{le32, le64, p32, p64},
    memory::Memory,
    virtio::{Kind, Virtio},
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{Read, Write},
    sync::Arc,
};
use worker::Worker;

pub(crate) const HEADER: usize = 16;
pub(crate) const MAX_MESSAGE: usize = 256 * 1024;
pub(crate) const PCI_ID: u8 = 31 << 3;
pub(crate) const VIRTIO_ID: u32 = 0xff00;
const BAR_SIZE: u32 = 32;
const VERSION: u32 = 1;
const FENCE_BASE: u64 = 128 << 30;
const FENCE_LIMIT: usize = 256;
const CREATE_DEVICE: u32 = 0xc0404702;
const CREATE_ALLOCATION: u32 = 0xc0484706;
const DESTROY_ALLOCATION: u32 = 0xc0184713;
const DESTROY_DEVICE: u32 = 0xc0044719;
const MAP_GPU_VA: u32 = 0xc068470c;
const QUERY_VIDEO_MEMORY: u32 = 0xc038470a;
const CHANGE_VIDEO_MEMORY_RESERVATION: u32 = 0xc0204716;
const MIB: u64 = 1024 * 1024;

pub(crate) fn available() -> Result<()> {
    ensure!(
        std::env::var_os("REMU_EXPERIMENTAL_DXG_PROXY").as_deref() == Some("1".as_ref()),
        "experimental DXG proxy requires REMU_EXPERIMENTAL_DXG_PROXY=1"
    );
    ensure!(std::env::var_os("REMU_CUDA_PROXY_SOCKET").is_none(),
        "REMU_CUDA_PROXY_SOCKET was removed; configure REMU_CUDA_PROXY_WORKER for local CUDA");
    if let Some(path) = cuda::worker_path() {
        cuda::available(&path)?;
    } else {
        ensure!(cfg!(target_arch = "x86_64"), "ARM64 GPU proxy requires a local CUDA worker");
        ensure!(
            std::path::Path::new("/dev/dxg").exists(),
            "WSL /dev/dxg is unavailable"
        );
    }
    Ok(())
}

pub(crate) fn proxy_info() -> Option<crate::gpu::ProxyInfo> {
    if let Some(path) = cuda::worker_path() {
        Some(crate::gpu::ProxyInfo {
            backend: crate::gpu::ProxyBackend::Cuda,
            cuda: cuda::inventory(&path),
        })
    } else if std::path::Path::new("/dev/dxg").exists() {
        Some(crate::gpu::ProxyInfo {
            backend: crate::gpu::ProxyBackend::Dxg,
            cuda: None,
        })
    } else {
        None
    }
}

pub(crate) struct Device {
    pci: [u8; 256],
    queue: Virtio,
    proxy: Backend,
}

pub(crate) fn snapshot_available() -> bool {
    cuda::snapshot_available()
}

#[derive(serde::Serialize)]
struct SnapshotRef<'a> {
    pci: &'a [u8],
    queue: &'a Virtio,
    offsets: &'a [u64],
}

#[derive(serde::Deserialize)]
struct SnapshotDevice {
    pci: Vec<u8>,
    queue: Virtio,
    offsets: Vec<u64>,
}

pub(crate) enum Backend {
    Dxg(Proxy),
    Cuda(cuda::Proxy),
}

impl Backend {
    #[cfg(target_arch = "aarch64")]
    pub(crate) fn open_cuda() -> Result<Self> {
        available()?;
        let path = cuda::worker_path().context("ARM64 GPU proxy requires a local CUDA worker")?;
        Ok(Self::Cuda(cuda::Proxy::new(path)?))
    }

    pub(crate) fn reset(&mut self) {
        if let Self::Cuda(proxy) = self {
            proxy.reset();
        }
    }

    pub(crate) fn request(&mut self, packet: &mut [u8], memory: &Memory) {
        match self {
            Self::Dxg(proxy) => proxy.request(packet, memory),
            Self::Cuda(proxy) => proxy.request(packet, memory),
        }
    }
}

impl Device {
    pub(crate) fn save_snapshot(&mut self, mut file: File) -> Result<()> {
        let Backend::Cuda(proxy) = &mut self.proxy else { anyhow::bail!("DXG snapshots are unsupported") };
        ensure!(snapshot_available(), "CUDA cold snapshots are disabled");
        let metadata = serde_json::to_vec(&SnapshotRef { pci: &self.pci, queue: &self.queue, offsets: proxy.snapshot_offsets()? })?;
        file.write_all(b"RMUGPU01")?;
        file.write_all(&(metadata.len() as u64).to_le_bytes())?;
        file.write_all(&metadata)?;
        proxy.save_snapshot(&file)?;
        file.sync_all()?;
        Ok(())
    }

    pub(crate) fn restore_snapshot(&mut self, mut file: File, memory: &Memory) -> Result<()> {
        let Backend::Cuda(proxy) = &mut self.proxy else { anyhow::bail!("DXG snapshots are unsupported") };
        ensure!(snapshot_available(), "CUDA cold snapshots are disabled");
        let mut header = [0u8; 16];
        file.read_exact(&mut header)?;
        ensure!(&header[..8] == b"RMUGPU01", "invalid GPU snapshot header");
        let len = le64(&header, 8);
        ensure!(len <= 1 << 20, "GPU snapshot metadata is too large");
        let mut metadata = vec![0; len as usize];
        file.read_exact(&mut metadata)?;
        let saved: SnapshotDevice = serde_json::from_slice(&metadata)?;
        ensure!(saved.pci.len() == 256 && le32(&saved.pci,0) == 0x103f1af4, "invalid CUDA saved PCI device");
        proxy.restore_snapshot(&file, memory, saved.offsets)?;
        self.pci.copy_from_slice(&saved.pci);
        self.queue = saved.queue;
        Ok(())
    }

    pub(crate) fn open(max_mib: u32, fixed_mib: u32) -> Result<Self> {
        available()?;
        let proxy = if let Some(path) = cuda::worker_path() {
            ensure!(
                max_mib == 0 && fixed_mib == 0,
                "CUDA API proxy does not support DXG VRAM reservation/limits"
            );
            Backend::Cuda(cuda::Proxy::new(path)?)
        } else {
            Backend::Dxg(Proxy {
                worker: Worker::open()?,
                vm: None,
                fences: Vec::new(),
                contexts: BTreeMap::new(),
                allocations: BTreeMap::new(),
                devices: BTreeMap::new(),
                max_vram: u64::from(if max_mib == 0 { fixed_mib } else { max_mib }) * MIB,
                fixed_vram: u64::from(fixed_mib) * MIB,
                reserved_adapter: None,
            })
        };
        let mut pci = [0; 256];
        p32(&mut pci, 0, 0x103f1af4);
        p32(&mut pci, 0x10, 0xc601);
        // Private experimental legacy VirtIO device type, 0xff00.
        p32(&mut pci, 0x2c, VIRTIO_ID << 16 | 0x1af4);
        pci[4] = 5;
        pci[0xb] = 0x12;
        pci[0x3c] = 10;
        pci[0x3d] = 1;
        Ok(Self {
            pci,
            queue: Virtio::default(),
            proxy,
        })
    }

    pub(crate) fn attach_vm(&mut self, vm: Arc<kvm_ioctls::VmFd>) {
        if let Backend::Dxg(proxy) = &mut self.proxy {
            proxy.vm = Some(vm);
        }
    }

    pub(crate) fn config(&mut self, offset: usize, bytes: &mut [u8], write: bool) {
        for (i, byte) in bytes.iter_mut().enumerate() {
            let offset = offset + i;
            if offset >= self.pci.len() {
                *byte = 0xff;
                continue;
            }
            if write {
                self.pci[offset] = match offset {
                    4 => *byte & 5,
                    5 => *byte & 4,
                    0x10 => *byte & !(BAR_SIZE as u8 - 1) | 1,
                    0x11..=0x13 | 0xc | 0xd => *byte,
                    _ => self.pci[offset],
                };
            }
            *byte = self.pci[offset];
        }
    }

    pub(crate) fn interrupt(&self) -> bool {
        self.queue.interrupt != 0 && self.pci[5] & 4 == 0
    }

    pub(crate) fn io(
        &mut self,
        memory: &mut Memory,
        port: u16,
        width: usize,
        value: u32,
        write: bool,
    ) -> Option<u32> {
        let base = le32(&self.pci, 0x10) & !(BAR_SIZE - 1);
        let port = u32::from(port);
        if self.pci[4] & 1 == 0 || base == 0 || port < base || port - base + width as u32 > BAR_SIZE
        {
            return None;
        }
        let offset = (port - base) as usize;
        if offset == 18
            && width == 1
            && write
            && value == 0
        {
            self.proxy.reset();
        }
        let result = self.queue.io(
            Kind::Dxg,
            offset,
            width,
            value,
            write,
            memory,
            None,
            None,
            &mut [0; 6],
            self.pci[4],
        );
        if offset == 16 && width == 2 && write && value == 0 {
            self.queue
                .dxg_requests(memory, self.pci[4], &mut self.proxy);
        }
        Some(result)
    }
}

pub(crate) struct Proxy {
    worker: Worker,
    vm: Option<Arc<kvm_ioctls::VmFd>>,
    fences: Vec<Option<Fence>>,
    contexts: BTreeMap<u32, u32>,
    allocations: BTreeMap<u32, Allocation>,
    devices: BTreeMap<u32, u32>,
    max_vram: u64,
    fixed_vram: u64,
    reserved_adapter: Option<u32>,
}

struct Fence {
    handle: u32,
    device: u32,
    context: u32,
    gpa: u64,
    slot: u32,
}

struct Allocation {
    device: u32,
    resource: u32,
    alias: Option<Alias>,
    mapped_bytes: u64,
}

fn mapping_charge(
    allocations: &BTreeMap<u32, Allocation>,
    limit: u64,
    handle: u32,
    offset: u64,
    pages: u64,
) -> Result<u64, i32> {
    let allocation = allocations.get(&handle).ok_or(-libc::EINVAL)?;
    // Existing system-memory allocations are pinned guest RAM, not VRAM.
    if allocation.alias.is_some() {
        return Ok(0);
    }
    let bytes = offset
        .checked_add(pages)
        .and_then(|end| end.checked_mul(4096))
        .ok_or(-libc::EINVAL)?;
    // An allocation can be mapped repeatedly or in pieces. Charge the mapped
    // allocation extent once, and retain the charge until its destruction.
    let mapped = allocation.mapped_bytes.max(bytes);
    let used = allocations.values().fold(0u64, |total, allocation| {
        total.saturating_add(allocation.mapped_bytes)
    });
    if used
        .saturating_sub(allocation.mapped_bytes)
        .saturating_add(mapped)
        > limit
    {
        return Err(-libc::ENOMEM);
    }
    Ok(mapped)
}

struct Alias {
    base: u64,
    len: usize,
}

impl Drop for Alias {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.base as *mut _, self.len) };
    }
}

impl Alias {
    fn open(memory: &Memory, pages: &[u8]) -> Result<Self> {
        let fd = memory
            .shared_fd()
            .context("DXG requires shared guest memory")?;
        let len = pages.len() / 8 * 4096;
        ensure!(len > 0 && len <= 128 << 20, "invalid DXG allocation size");
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error()).context("reserve DXG allocation");
        }
        let alias = Self {
            base: base as u64,
            len,
        };
        for (index, page) in pages.chunks_exact(8).enumerate() {
            let gpa = le64(page, 0);
            ensure!(gpa % 4096 == 0, "unaligned DXG guest page");
            let offset = memory
                .offset(gpa, 4096)
                .context("DXG guest page outside RAM")?;
            let mapped = unsafe {
                libc::mmap(
                    (alias.base + index as u64 * 4096) as *mut _,
                    4096,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED | libc::MAP_FIXED,
                    fd,
                    offset as libc::off_t,
                )
            };
            if mapped == libc::MAP_FAILED {
                return Err(std::io::Error::last_os_error())
                    .context("map DXG guest allocation page");
            }
        }
        Ok(alias)
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.reset();
    }
}

impl Proxy {
    fn reset(&mut self) -> i32 {
        self.release_fences();
        let status = match self.worker.reset() {
            Ok(status) => status,
            Err(error) => {
                eprintln!("DXG worker reset failed: {error}");
                self.worker.abort();
                -libc::EIO
            }
        };
        self.allocations.clear();
        self.contexts.clear();
        self.devices.clear();
        self.reserved_adapter = None;
        status
    }

    fn call_worker(&mut self, command: u32, body: &mut [u8]) -> i32 {
        match self.worker.ioctl(command, body.as_mut_ptr()) {
            Ok(status) => status,
            Err(error) => {
                eprintln!("DXG worker ioctl failed: {error}");
                self.release_fences();
                self.worker.abort();
                self.allocations.clear();
                self.contexts.clear();
                self.devices.clear();
                self.reserved_adapter = None;
                -libc::EIO
            }
        }
    }

    fn video_memory(&mut self, adapter: u32, segment: u32) -> Result<[u64; 4], i32> {
        let mut args = [0; 56];
        p32(&mut args, 8, adapter);
        p32(&mut args, 12, segment);
        let status = self.call_worker(QUERY_VIDEO_MEMORY, &mut args);
        if status < 0 {
            return Err(status);
        }
        Ok([
            le64(&args, 16),
            le64(&args, 24),
            le64(&args, 32),
            le64(&args, 40),
        ])
    }

    fn reserve_video_memory(&mut self, adapter: u32, bytes: u64) -> i32 {
        let mut args = [0; 32];
        p32(&mut args, 8, adapter);
        p64(&mut args, 16, bytes);
        self.call_worker(CHANGE_VIDEO_MEMORY_RESERVATION, &mut args)
    }

    fn observed_vram_usage(&mut self, device: u32) -> Result<u64, i32> {
        if !self.devices.contains_key(&device) {
            return Err(-libc::EINVAL);
        }
        let adapters: BTreeSet<_> = self.devices.values().copied().collect();
        let mut used = 0u64;
        for adapter in adapters {
            let local = self.video_memory(adapter, 0)?;
            let shared = self.video_memory(adapter, 1)?;
            used = used.saturating_add(local[1]).saturating_add(shared[1]);
        }
        Ok(used)
    }

    fn ensure_reservation(&mut self, adapter: u32) -> Result<(), i32> {
        if self.fixed_vram == 0 {
            return Ok(());
        }
        let info = self.video_memory(adapter, 0)?;
        // The reservation belongs to a DXG process and physical adapter.
        // Another handle for the same adapter reports the same reservation.
        if let Some(reserved) = self.reserved_adapter {
            if info[2] == self.fixed_vram {
                self.reserved_adapter = Some(adapter);
                return Ok(());
            }
            if reserved != adapter {
                return Err(-libc::ENOTSUP);
            }
        }
        if self.fixed_vram > info[3] {
            return Err(-libc::ENOMEM);
        }
        let status = self.reserve_video_memory(adapter, self.fixed_vram);
        if status < 0 {
            return Err(status);
        }
        if self.video_memory(adapter, 0).map(|info| info[2]) != Ok(self.fixed_vram) {
            self.reserve_video_memory(adapter, 0);
            return Err(-libc::ENOMEM);
        }
        self.reserved_adapter = Some(adapter);
        Ok(())
    }

    fn destroy_new_allocations(&mut self, device: u32, resource: u32, handles: &[u32]) -> i32 {
        let mut args = [0; 24];
        p32(&mut args, 0, device);
        p32(&mut args, 4, resource);
        if resource == 0 {
            p64(&mut args, 8, handles.as_ptr() as u64);
            p32(&mut args, 16, handles.len() as u32);
        }
        // The new objects have not been returned to the guest.
        p32(&mut args, 20, 3);
        self.call_worker(DESTROY_ALLOCATION, &mut args)
    }

    fn release_fences(&mut self) {
        for fence in std::mem::take(&mut self.fences).into_iter().flatten() {
            self.remove_fence(fence);
        }
    }

    pub(crate) fn request(&mut self, packet: &mut [u8], memory: &Memory) {
        let command = le32(packet, 0);
        let size = le32(packet, 4) as usize;
        let status = if le32(packet, 12) != VERSION || size > packet.len() - HEADER {
            -libc::EINVAL
        } else if command == 0 && size == 0 {
            self.reset()
        } else {
            self.ioctl(command, size, &mut packet[HEADER..], memory)
        };
        if status < 0 {
            // Never return partially relocated host addresses to a guest.
            packet[HEADER..].fill(0);
            eprintln!("DXG ioctl {command:#x}: {status}");
        }
        p32(packet, 8, status as u32);
    }

    fn ioctl(&mut self, command: u32, size: usize, body: &mut [u8], memory: &Memory) -> i32 {
        // x86-64 WSL D3DKMT UAPI. Only commands whose pointer semantics
        // are implemented may be sent to the real DXG driver.
        let pointers = match (command, size) {
            (0xc00c4701, 12)
            | (0xc0044715, 4)
            | (0xc00c4749, 12)
            | (0xc0404702, 64)
            | (0xc0044705, 4)
            | (0xc0204707, 32)
            | (0xc0484708, 72)
            | (0xc038470a, 56) // QueryVideoMemoryInfo
            | (0xc0604710, 96)
            | (0xc0044719, 4)
            | (0xc004471c, 4)
            | (0xc004471d, 4)
            | (0xc004471b, 4)
            | (0xc0184720, 24)
            | (0xc068470c, 104) => vec![],
            (0xc0104714, 16) => vec![(8, le32(body, 0) as usize * 20)],
            (0xc018473e, 24) => vec![(16, le32(body, 8) as usize * 20)],
            (0xc0184709, 24) => vec![(8, le32(body, 16) as usize)],
            (0xc0284704, 40) | (0xc020470d, 32) => vec![(16, le32(body, 24) as usize)],
            (0xc0304718, 48) => vec![(16, le32(body, 8) as usize)],
            (0xc0484706, 72) => vec![
                (16, le32(body, 24) as usize),
                (
                    32,
                    if le32(body, 56) & (1 << 16) != 0 {
                        24
                    } else {
                        le32(body, 40) as usize
                    },
                ),
                (48, le32(body, 44) as usize * 96),
            ],
            (0xc0184713, 24) => vec![(8, le32(body, 16) as usize * 4)],
            (0xc030470b, 48) => vec![
                (8, le32(body, 4) as usize * 4),
                (16, le32(body, 4) as usize * 4),
            ],
            (0xc0384734, 56) => vec![
                (32, le32(body, 28) as usize),
                (48, le32(body, 40) as usize * 4),
            ],
            (0xc0184736, 24) => vec![
                (8, le32(body, 4) as usize * 4),
                (16, le32(body, 4) as usize * 8),
            ],
            _ => return -libc::ENOTTY,
        };
        // CUDA's pinned host allocator queries the adapter's local and
        // non-local memory budgets. Only the caller's own DXG process
        // can be queried, just as in the WSL kernel interface.
        if command == 0xc038470a && (le64(body, 0) != 0 || le32(body, 12) > 1) {
            return -libc::EINVAL;
        }
        // Device creation contains legacy pointer fields unsupported in this
        // protocol. Only modern WSL contexts with these fields zero are accepted.
        if command == 0xc0404702 && [16, 32, 48].iter().any(|&field| le64(body, field) != 0) {
            return -libc::EINVAL;
        }
        if command == 0xc0604710 && (le32(body, 8) != 5 || le32(body, 12) != 0) {
            return -libc::ENOTSUP;
        }
        let map_update = if command == MAP_GPU_VA && self.max_vram != 0 {
            let handle = le32(body, 32);
            match mapping_charge(
                &self.allocations,
                self.max_vram,
                handle,
                le64(body, 40),
                le64(body, 48),
            ) {
                Ok(mapped) => {
                    let allocation = &self.allocations[&handle];
                    let increase = mapped.saturating_sub(allocation.mapped_bytes);
                    if increase != 0 {
                        let device = allocation.device;
                        let observed = match self.observed_vram_usage(device) {
                            Ok(bytes) => bytes,
                            Err(status) => return status,
                        };
                        // WDDM also charges driver allocations and page tables that
                        // are outside the guest's explicit GPU VA mappings. Budget
                        // these before permitting a larger mapped extent.
                        if observed.saturating_add(increase) > self.max_vram {
                            eprintln!("DXG GPU mapping exceeds the configured {} MiB limit ({} MiB observed, {} MiB additional mapping)", self.max_vram / MIB, observed / MIB, increase.div_ceil(MIB));
                            return -libc::ENOMEM;
                        }
                    }
                    Some((handle, mapped))
                }
                Err(status) => {
                    if status == -libc::ENOMEM {
                        eprintln!(
                            "DXG GPU mapping exceeds the configured {} MiB limit",
                            self.max_vram / MIB
                        );
                    }
                    return status;
                }
            }
        } else {
            None
        };
        // Do not allow a guest to pass an arbitrary CPU virtual address in a
        // returned fence field.
        if let Some(field) = match command {
            0xc0204707 => Some(16),
            0xc0604710 => Some(24),
            0xc0304718 => Some(32),
            _ => None,
        } {
            p64(body, field, 0);
        }
        let mut relocated = Vec::new();
        let mut regions = Vec::new();
        let mut aliases = BTreeMap::new();
        let allocation_info = if command == 0xc0484706 {
            let count = le32(body, 44) as usize;
            if count == 0 || count > 64 {
                return -libc::EINVAL;
            }
            Some((le64(body, 48) as usize, count))
        } else {
            None
        };
        for (field, len) in pointers {
            if relocate(body, size, field, len, &mut relocated, &mut regions).is_err() {
                return -libc::EINVAL;
            }
        }
        if let Some((info, count)) = allocation_info {
            if info < size
                || info
                    .checked_add(count * 96)
                    .is_none_or(|end| end > body.len())
            {
                return -libc::EINVAL;
            }
            for i in 0..count {
                let item = info + i * 96;
                let private_len = le32(body, item + 24) as usize;
                if relocate(
                    body,
                    size,
                    item + 16,
                    private_len,
                    &mut relocated,
                    &mut regions,
                )
                .is_err()
                {
                    return -libc::EINVAL;
                }
                let pages = le64(body, item + 8) as usize;
                if pages != 0 {
                    if pages < size || pages.checked_add(8).is_none_or(|end| end > body.len()) {
                        return -libc::EINVAL;
                    }
                    let count = le64(body, pages) as usize;
                    if count == 0 || count > (128 << 20) / 4096 {
                        return -libc::EINVAL;
                    }
                    let Some(end) = count
                        .checked_mul(8)
                        .and_then(|len| pages.checked_add(8 + len))
                    else {
                        return -libc::EINVAL;
                    };
                    if end > body.len() || regions.iter().any(|&(a, b)| pages < b && a < end) {
                        return -libc::EINVAL;
                    }
                    regions.push((pages, end));
                    let alias = match Alias::open(memory, &body[pages + 8..end]) {
                        Ok(alias) => alias,
                        Err(error) => {
                            eprintln!("DXG allocation mapping: {error:#}");
                            return -libc::ENOMEM;
                        }
                    };
                    relocated.push((item + 8, pages as u64));
                    p64(body, item + 8, alias.base);
                    aliases.insert(item, alias);
                }
            }
        }
        // Record identities before DXG destroys objects and their mappings.
        let destroyed = if command == 0xc0184713 {
            let count = le32(body, 16) as usize;
            let resource = le32(body, 4);
            let device = le32(body, 0);
            let list = relocated
                .iter()
                .find(|&&(field, _)| field == 8)
                .map(|&(_, off)| off as usize);
            self.allocations
                .iter()
                .filter_map(|(&handle, allocation)| {
                    (allocation.device == device
                        && ((resource != 0 && allocation.resource == resource)
                            || list.is_some_and(|off| {
                                (0..count).any(|i| le32(body, off + i * 4) == handle)
                            })))
                    .then_some(handle)
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let fence_device = match command {
            0xc0204707 | 0xc0604710 => le32(body, 0),
            0xc0304718 => self.contexts.get(&le32(body, 0)).copied().unwrap_or(0),
            _ => 0,
        };
        let fence_context = if command == 0xc0304718 {
            le32(body, 0)
        } else {
            0
        };
        if matches!(command, 0xc004471b | 0xc004471c | 0xc004471d) {
            self.unmap_handle(le32(body, 0));
        }
        if command == 0xc0044719 {
            self.unmap_device(le32(body, 0));
        }
        if command == 0xc0044705 {
            let context = le32(body, 0);
            let handles = self
                .fences
                .iter()
                .flatten()
                .filter(|f| f.context == context)
                .map(|f| f.handle)
                .collect::<Vec<_>>();
            for handle in handles {
                self.unmap_handle(handle);
            }
        }
        let resource_before = if command == CREATE_ALLOCATION {
            le32(body, 4)
        } else {
            0
        };
        let last_reserved_device = if command == DESTROY_DEVICE
            && self.devices.len() == 1
            && self.reserved_adapter.is_some()
        {
            self.devices.get(&le32(body, 0)).copied()
        } else {
            None
        };
        if let Some(adapter) = last_reserved_device {
            if self.reserve_video_memory(adapter, 0) >= 0 {
                self.reserved_adapter = None;
            }
        }
        let status = self.call_worker(command, body);
        for (field, offset) in relocated {
            p64(body, field, offset);
        }
        if status < 0 && last_reserved_device.is_some() && self.reserved_adapter.is_none() {
            if let Some(adapter) = last_reserved_device {
                let _ = self.ensure_reservation(adapter);
            }
        }
        if status >= 0 {
            if command == CREATE_DEVICE {
                let adapter = le32(body, 0);
                let device = le32(body, 12);
                if let Err(error) = self.ensure_reservation(adapter) {
                    let mut destroy = device.to_le_bytes();
                    if self.call_worker(DESTROY_DEVICE, &mut destroy) < 0 {
                        self.reset();
                    }
                    eprintln!(
                        "DXG fixed GPU memory reservation {} MiB failed: {error}",
                        self.fixed_vram / MIB
                    );
                    return error;
                }
                self.devices.insert(device, adapter);
            }
            if command == QUERY_VIDEO_MEMORY && self.max_vram != 0 {
                let budget = le64(body, 16).min(self.max_vram);
                let available = le64(body, 40).min(self.max_vram);
                p64(body, 16, budget);
                p64(body, 40, available);
            }
            if command == 0xc0284704 {
                self.contexts.insert(le32(body, 32), le32(body, 0));
            }
            if command == 0xc0044705 {
                self.contexts.remove(&le32(body, 0));
            }
            if command == 0xc0044719 {
                let device = le32(body, 0);
                self.allocations
                    .retain(|_, allocation| allocation.device != device);
                self.contexts.retain(|_, owner| *owner != device);
                self.devices.remove(&device);
                if self.devices.is_empty() {
                    self.reserved_adapter = None;
                }
            }
            for handle in destroyed {
                self.allocations.remove(&handle);
            }
            if let Some((info, count)) = allocation_info {
                let device = le32(body, 0);
                let resource = le32(body, 4);
                if self.max_vram != 0 && aliases.len() < count {
                    let usage = self.observed_vram_usage(device);
                    let error = match usage {
                        Ok(bytes) if bytes <= self.max_vram => None,
                        Ok(bytes) => {
                            eprintln!(
                                "DXG GPU allocation exceeds the configured {} MiB limit ({} MiB observed)",
                                self.max_vram / MIB,
                                bytes / MIB
                            );
                            Some(-libc::ENOMEM)
                        }
                        Err(error) => Some(error),
                    };
                    if let Some(error) = error {
                        let handles = (0..count)
                            .map(|i| le32(body, info + i * 96))
                            .collect::<Vec<_>>();
                        let rollback_resource = if resource_before == 0 { resource } else { 0 };
                        if self.destroy_new_allocations(device, rollback_resource, &handles) < 0 {
                            self.reset();
                        }
                        return error;
                    }
                }
                for i in 0..count {
                    let item = info + i * 96;
                    let alias = aliases.remove(&item);
                    if self.max_vram != 0 || alias.is_some() {
                        self.allocations.insert(
                            le32(body, item),
                            Allocation {
                                device,
                                resource,
                                alias,
                                mapped_bytes: 0,
                            },
                        );
                    }
                }
            }
            if let Some((handle, mapped)) = map_update {
                if let Some(allocation) = self.allocations.get_mut(&handle) {
                    allocation.mapped_bytes = mapped;
                }
            }
            let fence = match command {
                0xc0204707 => Some((16, 8)),
                0xc0604710 => Some((24, 88)),
                0xc0304718 => Some((32, 24)),
                _ => None,
            };
            if let Some((field, handle)) = fence {
                let host = le64(body, field);
                p64(body, field, 0);
                match self.map_fence(host, le32(body, handle), fence_device, fence_context) {
                    Ok(gpa) => p64(body, field, gpa),
                    Err(error) => {
                        eprintln!("DXG fence mapping: {error:#}");
                        return -libc::EIO;
                    }
                }
            }
        }
        status
    }

    fn map_fence(&mut self, host: u64, handle: u32, device: u32, context: u32) -> Result<u64> {
        ensure!(
            host != 0 && host % 4096 == 0 && handle != 0,
            "invalid DXG fence mapping"
        );
        let vm = self.vm.as_ref().context("DXG proxy has no KVM VM")?;
        let index = self
            .fences
            .iter()
            .position(Option::is_none)
            .unwrap_or(self.fences.len());
        ensure!(index < FENCE_LIMIT, "too many DXG fence mappings");
        let slot = 64 + index as u32;
        let gpa = FENCE_BASE + index as u64 * 4096;
        unsafe {
            vm.set_user_memory_region(kvm_bindings::kvm_userspace_memory_region {
                slot,
                guest_phys_addr: gpa,
                memory_size: 4096,
                userspace_addr: host,
                flags: 0,
            })
        }
        .context("register DXG fence in nested KVM")?;
        let fence = Some(Fence {
            handle,
            device,
            context,
            gpa,
            slot,
        });
        if index == self.fences.len() {
            self.fences.push(fence);
        } else {
            self.fences[index] = fence;
        }
        Ok(gpa)
    }

    fn unmap_handle(&mut self, handle: u32) {
        if let Some(index) = self
            .fences
            .iter()
            .position(|f| f.as_ref().is_some_and(|f| f.handle == handle))
        {
            let fence = self.fences[index].take().unwrap();
            self.remove_fence(fence);
        }
    }

    fn unmap_device(&mut self, device: u32) {
        let handles = self
            .fences
            .iter()
            .flatten()
            .filter(|f| f.device == device)
            .map(|f| f.handle)
            .collect::<Vec<_>>();
        for handle in handles {
            self.unmap_handle(handle);
        }
    }

    fn remove_fence(&self, fence: Fence) {
        if let Some(vm) = &self.vm {
            if let Err(error) = unsafe {
                vm.set_user_memory_region(kvm_bindings::kvm_userspace_memory_region {
                    slot: fence.slot,
                    guest_phys_addr: fence.gpa,
                    ..Default::default()
                })
            } {
                eprintln!("remove DXG fence: {error}");
            }
        }
    }
}

fn relocate(
    body: &mut [u8],
    size: usize,
    field: usize,
    len: usize,
    restored: &mut Vec<(usize, u64)>,
    regions: &mut Vec<(usize, usize)>,
) -> Result<()> {
    let offset = le64(body, field);
    if offset == 0 {
        return Ok(());
    }
    let index = usize::try_from(offset)?;
    let end = index.checked_add(len).context("DXG buffer size overflow")?;
    ensure!(
        index >= size && end <= body.len(),
        "DXG buffer outside packet"
    );
    ensure!(
        !regions.iter().any(|&(a, b)| index < b && a < end),
        "overlapping DXG buffers"
    );
    regions.push((index, end));
    let address = body.as_ptr().wrapping_add(index) as u64;
    p64(body, field, address);
    restored.push((field, offset));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vram_mapping_limit_counts_live_allocation_extents() {
        let mut allocations = BTreeMap::new();
        for handle in [1, 2] {
            allocations.insert(
                handle,
                Allocation {
                    device: 1,
                    resource: 0,
                    alias: None,
                    mapped_bytes: 0,
                },
            );
        }
        let limit = 8 * 4096;
        let charge = mapping_charge(&allocations, limit, 1, 0, 4).unwrap();
        allocations.get_mut(&1).unwrap().mapped_bytes = charge;
        assert_eq!(mapping_charge(&allocations, limit, 1, 0, 4), Ok(charge));
        assert_eq!(mapping_charge(&allocations, limit, 1, 4, 2), Ok(6 * 4096));
        assert_eq!(
            mapping_charge(&allocations, limit, 2, 0, 5),
            Err(-libc::ENOMEM)
        );
        assert_eq!(
            mapping_charge(&allocations, limit, 2, u64::MAX, 1),
            Err(-libc::EINVAL)
        );
        allocations.remove(&1);
        assert_eq!(mapping_charge(&allocations, limit, 2, 0, 8), Ok(limit));
    }
}
