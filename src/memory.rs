use crate::virtio::BLOCK_SEGMENTS;
use anyhow::{Context, Result, ensure};
use std::collections::BTreeSet;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::ptr::NonNull;

pub const HIGH_RAM: u64 = 1 << 32;
pub const LOW_LIMIT: usize = 2 << 30;
pub const PAGE: usize = 4096;

pub struct Memory {
    base: NonNull<u8>,
    guest_base: Option<u64>,
    pub len: usize,
    pub low: usize,
    rom_len: usize,
    backed: bool,
    shared: Option<File>,
    tracking: bool,
    pub dirty: BTreeSet<u64>,
}

// The device mutex serializes host access. KVM also accesses this mapping;
// no Rust references to its contents are created while the guest can run.
unsafe impl Send for Memory {}

impl Memory {
    /// Resident guest RAM pages on this host. This is host physical residency,
    /// not the amount of memory used by processes inside the guest.
    pub(crate) fn resident_bytes(&self) -> io::Result<u64> {
        const CHUNK: usize = 64 << 20;
        let mut residency = vec![0u8; CHUNK / PAGE];
        let mut pages = 0u64;
        for offset in (0..self.len).step_by(CHUNK) {
            let len = (self.len - offset).min(CHUNK);
            let count = len.div_ceil(PAGE);
            let result = unsafe {
                libc::mincore(
                    self.base.as_ptr().wrapping_add(offset).cast(),
                    len,
                    residency.as_mut_ptr(),
                )
            };
            if result != 0 {
                return Err(io::Error::last_os_error());
            }
            pages += residency[..count]
                .iter()
                .filter(|page| **page & 1 != 0)
                .count() as u64;
        }
        Ok(pages.saturating_mul(PAGE as u64))
    }

    /// Linux reports the anonymous CoW pages and proportional share of the
    /// resident pages for each VMA. A VM's RSS alone double-counts the base.
    pub(crate) fn cow_usage(&self) -> Option<(u64, u64)> {
        if !self.backed { return None; }
        let start = self.base.as_ptr() as usize;
        let end = start.checked_add(self.len)?;
        let smaps = std::fs::read_to_string("/proc/self/smaps").ok()?;
        let mut selected = false;
        let mut covered = 0usize;
        let mut private = 0u64;
        let mut proportional = 0u64;
        for line in smaps.lines() {
            let mut words = line.split_ascii_whitespace();
            let Some(first) = words.next() else { continue; };
            if let Some((low, high)) = first.split_once('-')
                && let (Ok(low), Ok(high)) = (usize::from_str_radix(low,16),usize::from_str_radix(high,16))
            {
                selected = low >= start && high <= end;
                if selected { covered = covered.checked_add(high - low)?; }
            } else if selected && matches!(first,"Anonymous:"|"Pss:") {
                let bytes = words.next()?.parse::<u64>().ok()?.checked_mul(1024)?;
                if first == "Anonymous:" { private = private.checked_add(bytes)?; }
                else { proportional = proportional.checked_add(bytes)?; }
            }
        }
        (covered == self.len).then_some((private, proportional))
    }

    pub fn new(len: usize, rom: &[u8], backing: Option<&File>) -> Result<Self> {
        Self::create(len, rom, backing, false)
    }

    pub fn new_shared(len: usize, rom: &[u8]) -> Result<Self> {
        Self::create(len, rom, None, true)
    }

    #[cfg(any(target_arch = "aarch64", test))]
    pub(crate) fn contiguous(len: usize, guest_base: u64) -> Result<Self> {
        ensure!(guest_base.checked_add(len as u64).is_some(), "guest RAM address overflow");
        let mut memory = Self::new(len, &[], None)?;
        memory.guest_base = Some(guest_base);
        Ok(memory)
    }

    #[cfg(any(target_arch = "aarch64", test))]
    pub(crate) fn contiguous_shared(len: usize, guest_base: u64) -> Result<Self> {
        ensure!(guest_base.checked_add(len as u64).is_some(), "guest RAM address overflow");
        let mut memory = Self::new_shared(len, &[])?;
        memory.guest_base = Some(guest_base);
        Ok(memory)
    }

    #[cfg(target_arch = "aarch64")]
    pub(crate) fn contiguous_from(len: usize, guest_base: u64, source: &File) -> Result<Self> {
        ensure!(guest_base.checked_add(len as u64).is_some(), "guest RAM address overflow");
        let mut memory = Self::new(len, &[], Some(source))?;
        memory.guest_base = Some(guest_base);
        Ok(memory)
    }

    fn create(len: usize, rom: &[u8], backing: Option<&File>, shared: bool) -> Result<Self> {
        ensure!(
            (backing.is_none() || rom.is_empty()) && !(backing.is_some() && shared),
            "firmware snapshots are unsupported"
        );
        if let Some(file) = backing {
            ensure!(
                file.metadata()?.len() == len as u64,
                "snapshot RAM length differs from VM configuration"
            );
        }
        let shared_file = if shared {
            let fd =
                unsafe { libc::memfd_create(c"remu-virtiofs-ram".as_ptr(), libc::MFD_CLOEXEC) };
            if fd < 0 {
                return Err(io::Error::last_os_error()).context("create shared VM RAM");
            }
            let file = unsafe { File::from_raw_fd(fd) };
            file.set_len((len + rom.len()) as u64)?;
            Some(file)
        } else {
            None
        };
        let flags = if shared {
            libc::MAP_SHARED
        } else {
            libc::MAP_PRIVATE
        } | libc::MAP_NORESERVE
            | if backing.is_none() && !shared {
                libc::MAP_ANONYMOUS
            } else {
                0
            };
        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len + rom.len(),
                libc::PROT_READ | libc::PROT_WRITE,
                flags,
                shared_file
                    .as_ref()
                    .or(backing)
                    .map_or(-1, AsRawFd::as_raw_fd),
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error()).context("map VM memory");
        }
        let mut memory = Self {
            base: NonNull::new(raw.cast()).context("empty VM memory mapping")?,
            guest_base: None,
            len,
            low: len.min(LOW_LIMIT),
            rom_len: rom.len(),
            backed: backing.is_some(),
            shared: shared_file,
            tracking: false,
            dirty: BTreeSet::new(),
        };
        if !rom.is_empty() {
            unsafe {
                std::ptr::copy_nonoverlapping(
                    rom.as_ptr(),
                    memory.base.as_ptr().add(len),
                    rom.len(),
                )
            };
            let alias = if rom.len() > 256 << 10 {
                128 << 10
            } else {
                rom.len()
            };
            memory.write(0x100000 - alias as u64, &rom[rom.len() - alias..]);
        }
        Ok(memory)
    }

    pub(crate) fn shared_fd(&self) -> Option<i32> {
        self.shared.as_ref().map(AsRawFd::as_raw_fd)
    }

    pub(crate) fn load_shared_snapshot(&self, source: &File) -> Result<()> {
        use std::os::unix::fs::FileExt;
        ensure!(source.metadata()?.len() == self.len as u64, "snapshot RAM length differs from VM configuration");
        let target = self.shared.as_ref().context("restore requires shared VM RAM")?;
        let mut buffer = vec![0u8; 2 << 20];
        for offset in (0..self.len).step_by(buffer.len()) {
            let size = buffer.len().min(self.len - offset);
            let chunk = &mut buffer[..size];
            source.read_exact_at(chunk, offset as u64)?;
            if chunk.iter().any(|byte| *byte != 0) {
                target.write_all_at(chunk, offset as u64)?;
            }
        }
        Ok(())
    }

    pub(crate) fn prefer_huge_pages(&self) {
        const HUGE_PAGE: usize = 2 << 20;
        let len = self.len / HUGE_PAGE * HUGE_PAGE;
        if self.backed
            || self.shared.is_some()
            || self.rom_len != 0
            || len == 0
            || !self.base.addr().get().is_multiple_of(HUGE_PAGE)
        {
            return;
        }
        // Preserve the guest/host alignment needed for large KVM mappings.
        // This is advisory, so the VM can still use ordinary pages.
        unsafe {
            libc::madvise(self.base.as_ptr().cast(), len, libc::MADV_HUGEPAGE);
        }
    }

    pub fn slots(&self) -> Vec<(u64, usize, usize, bool)> {
        if let Some(base) = self.guest_base {
            return vec![(base, 0, self.len, false)];
        }
        let mut slots = vec![
            (0, 0, 0xa0000, false),
            (0xc0000, 0xc0000, self.low - 0xc0000, false),
        ];
        if self.len > self.low {
            slots.push((HIGH_RAM, self.low, self.len - self.low, false));
        }
        if self.rom_len != 0 {
            slots.push((HIGH_RAM - self.rom_len as u64, self.len, self.rom_len, true));
        }
        slots
    }

    pub fn host(&self, offset: usize) -> u64 {
        self.base.as_ptr().wrapping_add(offset) as u64
    }

    pub fn offset(&self, addr: u64, size: usize) -> Option<usize> {
        let end = addr.checked_add(size as u64)?;
        if let Some(base) = self.guest_base {
            return (addr >= base && end <= base + self.len as u64)
                .then(|| (addr - base) as usize);
        }
        if addr >= HIGH_RAM && end <= HIGH_RAM + (self.len - self.low) as u64 {
            return Some(self.low + (addr - HIGH_RAM) as usize);
        }
        if end <= self.low as u64 && (end <= 0xa0000 || addr >= 0xc0000) {
            return Some(addr as usize);
        }
        None
    }

    pub fn read(&self, addr: u64, data: &mut [u8]) -> bool {
        let Some(offset) = self.offset(addr, data.len()) else {
            return false;
        };
        self.read_at(offset, data);
        true
    }

    pub fn read_at(&self, offset: usize, data: &mut [u8]) {
        assert!(offset <= self.len && data.len() <= self.len - offset);
        unsafe {
            std::ptr::copy_nonoverlapping(
                self.base.as_ptr().add(offset),
                data.as_mut_ptr(),
                data.len(),
            )
        };
    }

    pub fn write(&mut self, addr: u64, data: &[u8]) -> bool {
        let Some(offset) = self.offset(addr, data.len()) else {
            return false;
        };
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), self.base.as_ptr().add(offset), data.len())
        };
        self.mark(offset, data.len());
        true
    }

    pub(crate) fn start_tracking(&mut self) {
        self.tracking = true;
    }

    fn mark(&mut self, offset: usize, len: usize) {
        if self.tracking && len != 0 {
            self.dirty
                .extend((offset / PAGE..=(offset + len - 1) / PAGE).map(|page| page as u64));
        }
    }

    pub(crate) fn file_io(
        &mut self,
        file: &File,
        mut offset: u64,
        ranges: impl ExactSizeIterator<Item = (u64, usize)>,
        read: bool,
    ) -> io::Result<usize> {
        // The VirtIO block queue reserves two descriptors for header and status.
        let mut vectors = [libc::iovec {
            iov_base: std::ptr::null_mut(),
            iov_len: 0,
        }; BLOCK_SEGMENTS];
        let count = self.io_vectors(ranges, read, &mut vectors)?;

        let mut pending = &mut vectors[..count];
        let mut transferred = 0;
        while !pending.is_empty() {
            // The checked mappings stay alive and the device mutex excludes reclamation.
            // KVM can access the same memory, so this passes raw pointers to the kernel.
            let n = unsafe {
                if read {
                    libc::preadv(
                        file.as_raw_fd(),
                        pending.as_ptr(),
                        pending.len() as i32,
                        offset as i64,
                    )
                } else {
                    libc::pwritev(
                        file.as_raw_fd(),
                        pending.as_ptr(),
                        pending.len() as i32,
                        offset as i64,
                    )
                }
            };
            if n < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if transferred == 0 {
                    return Err(error);
                }
                break;
            }
            if n == 0 {
                break;
            }
            let mut consumed = n as usize;
            transferred += consumed;
            offset += n as u64;
            while pending
                .first()
                .is_some_and(|entry| consumed >= entry.iov_len)
            {
                consumed -= pending[0].iov_len;
                pending = &mut pending[1..];
            }
            if let Some(entry) = pending.first_mut() {
                entry.iov_base = entry.iov_base.cast::<u8>().wrapping_add(consumed).cast();
                entry.iov_len -= consumed;
            }
        }
        Ok(transferred)
    }

    pub(crate) fn io_vectors(
        &mut self,
        ranges: impl ExactSizeIterator<Item = (u64, usize)>,
        read: bool,
        vectors: &mut [libc::iovec],
    ) -> io::Result<usize> {
        if ranges.len() > vectors.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "too many disk I/O segments",
            ));
        }
        let mut count = 0;
        for (address, len) in ranges {
            if len == 0 {
                continue;
            }
            let guest_offset = self.offset(address, len).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "disk buffer outside guest RAM")
            })?;
            if read {
                self.mark(guest_offset, len);
            }
            vectors[count] = libc::iovec {
                iov_base: self.host(guest_offset) as *mut _,
                iov_len: len,
            };
            count += 1;
        }
        Ok(count)
    }

    pub fn load_ring(&self, addr: u64) -> Option<u32> {
        let offset = self.offset(addr, 4)?;
        if offset % 4 != 0 {
            return None;
        }
        let raw = self.host(offset) as *const std::sync::atomic::AtomicU32;
        Some(unsafe { (*raw).load(std::sync::atomic::Ordering::Acquire) })
    }

    pub(crate) fn load_event_index(&self, addr: u64) -> Option<u16> {
        let offset = self.offset(addr, 2)?;
        if offset % 2 != 0 {
            return None;
        }
        let raw = self.host(offset) as *const std::sync::atomic::AtomicU16;
        Some(unsafe { (*raw).load(std::sync::atomic::Ordering::Acquire) })
    }

    pub(crate) fn store_event_index(&mut self, addr: u64, value: u16) {
        if let Some(offset) = self.offset(addr, 2).filter(|offset| offset % 2 == 0) {
            let raw = self.host(offset) as *const std::sync::atomic::AtomicU16;
            unsafe { (*raw).store(value, std::sync::atomic::Ordering::Release) };
            self.mark(offset, 2);
        }
    }

    pub fn store_ring(&mut self, addr: u64, value: u32) {
        if let Some(offset) = self.offset(addr, 4).filter(|offset| offset % 4 == 0) {
            let raw = self.host(offset) as *const std::sync::atomic::AtomicU32;
            unsafe { (*raw).store(value, std::sync::atomic::Ordering::Release) };
            self.mark(offset, 4);
        }
    }

    pub fn reclaim(&mut self, addr: u64, len: usize) -> Result<()> {
        ensure!(
            addr >= 0x100000
                && addr.is_multiple_of(PAGE as u64)
                && len != 0
                && len.is_multiple_of(PAGE),
            "invalid balloon page alignment"
        );
        let offset = self
            .offset(addr, len)
            .context("invalid balloon page region")?;
        let raw = self.host(offset) as *mut libc::c_void;
        let failed = unsafe {
            if self.backed {
                libc::mmap(
                    raw,
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED,
                    -1,
                    0,
                ) == libc::MAP_FAILED
            } else {
                libc::madvise(raw, len, libc::MADV_DONTNEED) != 0
            }
        };
        if failed {
            return Err(std::io::Error::last_os_error()).context("reclaim guest memory");
        }
        self.mark(offset, len);
        Ok(())
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.base.as_ptr().cast(), self.len + self.rom_len) };
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileExt;

    #[test]
    fn file_backed_replicas_keep_private_writes() -> Result<()> {
        let backing = tempfile::tempfile()?;
        backing.set_len((2 * PAGE) as u64)?;
        backing.write_all_at(&[7], 0)?;
        let mut first = Memory::new(2 * PAGE, &[], Some(&backing))?;
        let second = Memory::new(2 * PAGE, &[], Some(&backing))?;
        assert!(first.write(0, &[9]));
        let mut value = [0];
        assert!(second.read(0, &mut value));
        assert_eq!(value, [7]);
        backing.read_exact_at(&mut value, 0)?;
        assert_eq!(value, [7]);
        let (private, _) = first.cow_usage().unwrap();
        assert!(private >= PAGE as u64);
        Ok(())
    }

    #[test]
    fn resident_bytes_counts_touched_guest_pages() -> io::Result<()> {
        let mut memory = Memory::new(2 * PAGE, &[], None).unwrap();
        let before = memory.resident_bytes()?;
        assert!(memory.write(0, &[1]));
        assert!(memory.resident_bytes()? >= before + PAGE as u64);
        Ok(())
    }

    #[test]
    fn disk_io_scatters_and_gathers_with_snapshot_tracking() -> io::Result<()> {
        let file = tempfile::tempfile()?;
        let mut mem = Memory::new(256 << 20, &[], None).unwrap();
        let ranges = [(0x100000, 3), (0x200000, 4)];

        file.write_all_at(b"ABCDEFG", 128)?;
        assert_eq!(mem.file_io(&file, 128, ranges.into_iter(), true)?, 7);
        assert!(mem.dirty.is_empty());
        mem.start_tracking();
        // EOF partway through the second descriptor reports the transferred length.
        assert_eq!(mem.file_io(&file, 130, ranges.into_iter(), true)?, 5);
        assert_eq!(mem.dirty, BTreeSet::from([0x100, 0x200]));

        let mut first = [0; 3];
        let mut second = [0; 4];
        assert!(mem.read(ranges[0].0, &mut first));
        assert!(mem.read(ranges[1].0, &mut second));
        assert_eq!(&first, b"CDE");
        assert_eq!(&second, b"FGFG");

        assert_eq!(mem.file_io(&file, 256, ranges.into_iter(), false)?, 7);
        let mut combined = [0; 7];
        file.read_exact_at(&mut combined, 256)?;
        assert_eq!(&combined, b"CDEFGFG");

        let invalid = [(0x100000, 3), (0xa0000, 4)];
        assert_eq!(
            mem.file_io(&file, 256, invalid.into_iter(), true)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        Ok(())
    }
}
