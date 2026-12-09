use anyhow::{Context, Result, ensure};
use std::collections::BTreeSet;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::ptr::NonNull;

pub const HIGH_RAM: u64 = 1 << 32;
pub const LOW_LIMIT: usize = 2 << 30;
pub const PAGE: usize = 4096;

pub struct Memory {
    base: NonNull<u8>,
    pub len: usize,
    pub low: usize,
    rom_len: usize,
    backed: bool,
    pub dirty: BTreeSet<u64>,
}

// The device mutex serializes host access. KVM also accesses this mapping;
// no Rust references to its contents are created while the guest can run.
unsafe impl Send for Memory {}

impl Memory {
    pub fn new(len: usize, rom: &[u8], backing: Option<&File>) -> Result<Self> {
        ensure!(
            backing.is_none() || rom.is_empty(),
            "firmware snapshots are unsupported"
        );
        if let Some(file) = backing {
            ensure!(
                file.metadata()?.len() == len as u64,
                "snapshot RAM length differs from VM configuration"
            );
        }
        let flags = libc::MAP_PRIVATE
            | libc::MAP_NORESERVE
            | if backing.is_none() {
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
                backing.map_or(-1, AsRawFd::as_raw_fd),
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error()).context("map VM memory");
        }
        let mut memory = Self {
            base: NonNull::new(raw.cast()).context("empty VM memory mapping")?,
            len,
            low: len.min(LOW_LIMIT),
            rom_len: rom.len(),
            backed: backing.is_some(),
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

    pub fn slots(&self) -> Vec<(u64, usize, usize, bool)> {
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

    fn mark(&mut self, offset: usize, len: usize) {
        if len != 0 {
            self.dirty
                .extend((offset / PAGE..=(offset + len - 1) / PAGE).map(|page| page as u64));
        }
    }

    pub fn load_ring(&self, addr: u64) -> Option<u32> {
        let offset = self.offset(addr, 4)?;
        if offset % 4 != 0 {
            return None;
        }
        let raw = self.host(offset) as *const std::sync::atomic::AtomicU32;
        Some(unsafe { (*raw).load(std::sync::atomic::Ordering::Acquire) })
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
