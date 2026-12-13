use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
    ptr::NonNull,
    sync::atomic::{Ordering, compiler_fence},
};

pub const VRAM_SIZE: usize = 16 << 20;
pub const VRAM_BASE: u64 = 0xe000_0000;
pub const MMIO_BASE: u64 = 0xf000_0000;
pub const ROM_BASE: u64 = 0xf100_0000;
pub const ROM_SIZE: usize = 64 << 10;
pub(crate) type Mode = (usize, usize, usize, usize, usize);

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Registers {
    pub index: u16,
    pub vbe: [u16; 10],
}

impl Registers {
    fn get(&self, index: usize) -> u16 {
        match index {
            0 => 0xb0c5,
            10 => (VRAM_SIZE / 65536) as u16,
            1..=9 => self.vbe[index],
            _ => 0xffff,
        }
    }

    fn set(&mut self, index: usize, value: u16) {
        if (1..=9).contains(&index) {
            self.vbe[index] = value;
        }
    }

    pub fn port(&mut self, port: u16, value: u32, write: bool) -> u32 {
        match port {
            0x1ce => {
                if write {
                    self.index = value as u16;
                }
                u32::from(self.index)
            }
            0x1cf => {
                if write {
                    self.set(usize::from(self.index), value as u16);
                }
                u32::from(self.get(usize::from(self.index)))
            }
            _ => 0xffff,
        }
    }

    pub fn mmio(&mut self, offset: usize, data: &mut [u8], write: bool) {
        if (0x500..0x516).contains(&offset) && offset + data.len() <= 0x516 {
            for (i, byte) in data.iter_mut().enumerate() {
                let at = offset + i - 0x500;
                let index = at / 2;
                let shift = (at & 1) * 8;
                if write {
                    let old = self.get(index);
                    self.set(index, old & !(0xff << shift) | u16::from(*byte) << shift);
                } else {
                    *byte = (self.get(index) >> shift) as u8;
                }
            }
        } else if !write {
            data.fill(0);
            if offset == 0x600 && data.len() == 4 {
                data.copy_from_slice(&8u32.to_le_bytes());
            } else if offset == 0x604 && data.len() == 4 {
                data.copy_from_slice(&0x1e1e1e1eu32.to_le_bytes());
            }
        }
    }

    pub(crate) fn mode(&self) -> Option<Mode> {
        if self.vbe[4] & 1 == 0 {
            return None;
        }
        let width = usize::from(self.vbe[1]);
        let height = usize::from(self.vbe[2]);
        let bytes_per_pixel = match self.vbe[3] {
            16 => 2,
            32 => 4,
            _ => return None,
        };
        if !(64..=1920).contains(&width) || !(64..=1200).contains(&height) {
            return None;
        }
        let stride = usize::from(self.vbe[6])
            .max(width)
            .checked_mul(bytes_per_pixel)?;
        let offset = usize::from(self.vbe[8])
            .checked_mul(bytes_per_pixel)?
            .checked_add(usize::from(self.vbe[9]).checked_mul(stride)?)?;
        let size = height.checked_mul(stride)?;
        (offset.checked_add(size)? <= VRAM_SIZE).then_some((
            width,
            height,
            stride,
            offset,
            bytes_per_pixel,
        ))
    }
}

pub(crate) fn visible_pages_dirty(bitmap: &[u64], mode: Mode, page_size: usize) -> bool {
    let (_, height, stride, offset, _) = mode;
    let first = offset / page_size;
    let last = (offset + height * stride - 1) / page_size;
    (first..=last).any(|page| {
        bitmap
            .get(page / 64)
            .is_some_and(|word| word & (1u64 << (page % 64)) != 0)
    })
}

#[derive(Clone)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub struct Memory {
    base: NonNull<u8>,
    rom: Option<NonNull<u8>>,
}

// KVM writes to this page-aligned mapping. Volatile reads copy a frame while vCPUs run.
unsafe impl Send for Memory {}
unsafe impl Sync for Memory {}

impl Memory {
    pub fn new(rom: Option<&[u8]>) -> Result<Self> {
        if let Some(rom) = rom {
            ensure!(
                rom.len() <= ROM_SIZE && rom.len() >= 512 && rom[..2] == [0x55, 0xaa],
                "invalid video option ROM"
            );
        }
        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                VRAM_SIZE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error()).context("map video RAM");
        }
        let base: NonNull<u8> = NonNull::new(raw.cast()).context("empty video RAM")?;
        let rom_ptr = if let Some(rom) = rom {
            let raw = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    ROM_SIZE,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            if raw == libc::MAP_FAILED {
                unsafe {
                    libc::munmap(base.as_ptr().cast(), VRAM_SIZE);
                }
                return Err(std::io::Error::last_os_error()).context("map video option ROM");
            }
            let ptr = NonNull::new(raw.cast::<u8>()).context("empty video option ROM")?;
            unsafe {
                std::ptr::write_bytes(ptr.as_ptr(), 0xff, ROM_SIZE);
                std::ptr::copy_nonoverlapping(rom.as_ptr(), ptr.as_ptr(), rom.len());
            }
            Some(ptr)
        } else {
            None
        };
        Ok(Self { base, rom: rom_ptr })
    }

    pub fn host(&self) -> u64 {
        self.base.as_ptr() as u64
    }
    pub fn rom_host(&self) -> Option<u64> {
        self.rom.map(|p| p.as_ptr() as u64)
    }

    pub fn load(&mut self, file: &File) -> Result<()> {
        ensure!(
            file.metadata()?.len() == VRAM_SIZE as u64,
            "snapshot video RAM size mismatch"
        );
        let mut file = file.try_clone()?;
        file.seek(SeekFrom::Start(0))?;
        let mut chunk = [0u8; 4096];
        for offset in (0..VRAM_SIZE).step_by(chunk.len()) {
            file.read_exact(&mut chunk)?;
            unsafe {
                std::ptr::copy_nonoverlapping(
                    chunk.as_ptr(),
                    self.base.as_ptr().add(offset),
                    chunk.len(),
                );
            }
        }
        Ok(())
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let mut file = File::create(path)?;
        let mut chunk = [0u8; 4096];
        for offset in (0..VRAM_SIZE).step_by(chunk.len()) {
            for (i, byte) in chunk.iter_mut().enumerate() {
                *byte = unsafe { self.base.as_ptr().add(offset + i).read_volatile() };
            }
            file.write_all(&chunk)?;
        }
        file.sync_all()?;
        Ok(())
    }

    pub fn frame(&self, regs: &Registers) -> Option<Frame> {
        let (width, height, stride, offset, bpp) = regs.mode()?;
        let mut rgba = vec![0; width * height * 4];
        for y in 0..height {
            for x in 0..width {
                let at = offset + y * stride + x * bpp;
                let pixel = unsafe {
                    let p = self.base.as_ptr().add(at);
                    if bpp == 4 {
                        [
                            p.read_volatile(),
                            p.add(1).read_volatile(),
                            p.add(2).read_volatile(),
                            0,
                        ]
                    } else {
                        [p.read_volatile(), p.add(1).read_volatile(), 0, 0]
                    }
                };
                let out = &mut rgba[(y * width + x) * 4..][..4];
                if bpp == 4 {
                    out.copy_from_slice(&[pixel[2], pixel[1], pixel[0], 255]);
                } else {
                    let v = u16::from_le_bytes([pixel[0], pixel[1]]);
                    out.copy_from_slice(&[
                        (((v >> 11) & 31) * 255 / 31) as u8,
                        (((v >> 5) & 63) * 255 / 63) as u8,
                        ((v & 31) * 255 / 31) as u8,
                        255,
                    ]);
                }
            }
        }
        compiler_fence(Ordering::Acquire);
        Some(Frame {
            width: width as u32,
            height: height as u32,
            rgba,
        })
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.base.as_ptr().cast(), VRAM_SIZE);
            if let Some(ptr) = self.rom {
                libc::munmap(ptr.as_ptr().cast(), ROM_SIZE);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_bindings::{KVM_MEM_LOG_DIRTY_PAGES, kvm_userspace_memory_region};
    use kvm_ioctls::{Kvm, VcpuExit};
    use std::hint::black_box;

    #[test]
    fn only_visible_video_pages_trigger_capture() {
        let mode = (64, 64, 256, 4096, 4);
        let mut bitmap = [0u64; 1];
        assert!(!visible_pages_dirty(&bitmap, mode, 4096));
        bitmap[0] = (1 << 0) | (1 << 5);
        assert!(!visible_pages_dirty(&bitmap, mode, 4096));
        bitmap[0] |= 1 << 4;
        assert!(visible_pages_dirty(&bitmap, mode, 4096));
    }

    #[test]
    fn kvm_dirty_log_skips_unwritten_video_pages() {
        let Ok(kvm) = Kvm::new() else { return };
        let vm = kvm.create_vm().unwrap();
        let code = Memory::new(None).unwrap();
        let video = Memory::new(None).unwrap();
        let mut video_region = kvm_userspace_memory_region {
            slot: 10,
            flags: 0,
            guest_phys_addr: 0x2000,
            memory_size: VRAM_SIZE as u64,
            userspace_addr: video.host(),
        };
        let program = [0xc6, 0x06, 0x00, 0x20, 0x5a, 0xf4]; // mov byte [0x2000], 0x5a; hlt
        unsafe {
            std::ptr::copy_nonoverlapping(program.as_ptr(), code.base.as_ptr(), program.len());
            vm.set_user_memory_region(kvm_userspace_memory_region {
                slot: 0,
                flags: 0,
                guest_phys_addr: 0x1000,
                memory_size: 4096,
                userspace_addr: code.host(),
            })
            .unwrap();
            vm.set_user_memory_region(video_region).unwrap();
            video_region.flags = KVM_MEM_LOG_DIRTY_PAGES;
            vm.set_user_memory_region(video_region).unwrap();
        }
        let mut cpu = vm.create_vcpu(0).unwrap();
        let mut sregs = cpu.get_sregs().unwrap();
        sregs.cs.base = 0;
        sregs.cs.selector = 0;
        cpu.set_sregs(&sregs).unwrap();
        let mut regs = cpu.get_regs().unwrap();
        regs.rip = 0x1000;
        regs.rflags = 2;
        cpu.set_regs(&regs).unwrap();
        assert!(matches!(cpu.run().unwrap(), VcpuExit::Hlt));
        assert_eq!(vm.get_dirty_log(10, VRAM_SIZE).unwrap()[0] & 1, 1);
        assert!(
            vm.get_dirty_log(10, VRAM_SIZE)
                .unwrap()
                .iter()
                .all(|word| *word == 0)
        );
        video_region.flags = 0;
        unsafe { vm.set_user_memory_region(video_region) }.unwrap();
    }

    #[test]
    #[ignore = "run with cargo test --release --lib benchmark_idle_video_capture -- --ignored --nocapture"]
    fn benchmark_idle_video_capture() {
        let Ok(kvm) = Kvm::new() else { return };
        let vm = kvm.create_vm().unwrap();
        let video = Memory::new(None).unwrap();
        unsafe {
            vm.set_user_memory_region(kvm_userspace_memory_region {
                slot: 10,
                flags: KVM_MEM_LOG_DIRTY_PAGES,
                guest_phys_addr: VRAM_BASE,
                memory_size: VRAM_SIZE as u64,
                userspace_addr: video.host(),
            })
            .unwrap();
        }
        let mut regs = Registers::default();
        regs.vbe[1] = 1024;
        regs.vbe[2] = 768;
        regs.vbe[3] = 32;
        regs.vbe[4] = 1;
        regs.vbe[6] = 1024;
        let mode = regs.mode().unwrap();
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        let cpu_ns = || {
            let mut time = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            assert_eq!(
                unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) },
                0
            );
            time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
        };
        let mut dirty_samples = Vec::new();
        let mut capture_samples = Vec::new();
        for round in 0..7 {
            let dirty = || {
                let start = cpu_ns();
                for _ in 0..1000 {
                    let bitmap = black_box(vm.get_dirty_log(10, VRAM_SIZE).unwrap());
                    assert!(!visible_pages_dirty(&bitmap, mode, page_size));
                }
                (cpu_ns() - start) as f64 / 1000.0
            };
            let capture = || {
                let start = cpu_ns();
                for _ in 0..50 {
                    black_box(video.frame(black_box(&regs)).unwrap());
                }
                (cpu_ns() - start) as f64 / 50.0
            };
            if round % 2 == 0 {
                dirty_samples.push(dirty());
                capture_samples.push(capture());
            } else {
                capture_samples.push(capture());
                dirty_samples.push(dirty());
            }
        }
        dirty_samples.sort_by(f64::total_cmp);
        capture_samples.sort_by(f64::total_cmp);
        let dirty = dirty_samples[3];
        let capture = capture_samples[3];
        println!(
            "idle 1024x768: KVM dirty log {:.3} ms/check; full RGBA capture {:.3} ms/frame; capture skipped saves {:.1}% of these two stages",
            dirty / 1e6,
            capture / 1e6,
            100.0 * capture / (dirty + capture)
        );
    }

    #[test]
    fn vbe_mode_and_pixel_copy() {
        let memory = Memory::new(None).unwrap();
        let mut regs = Registers::default();
        for (index, value) in [(1, 64), (2, 64), (3, 32), (4, 1)] {
            let mut data = (value as u16).to_le_bytes();
            regs.mmio(0x500 + index * 2, &mut data, true);
        }
        unsafe {
            std::ptr::copy_nonoverlapping([3u8, 2, 1, 0].as_ptr(), memory.base.as_ptr(), 4);
        }
        let frame = memory.frame(&regs).unwrap();
        assert_eq!((frame.width, frame.height), (64, 64));
        assert_eq!(&frame.rgba[..4], &[1, 2, 3, 255]);
    }

    #[test]
    fn video_ram_survives_snapshot_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("video.raw");
        let source = Memory::new(None).unwrap();
        unsafe {
            source.base.as_ptr().add(8192).write_volatile(0xa5);
        }
        source.save(&path).unwrap();
        let mut restored = Memory::new(None).unwrap();
        restored.load(&File::open(&path).unwrap()).unwrap();
        assert_eq!(
            unsafe { restored.base.as_ptr().add(8192).read_volatile() },
            0xa5
        );
    }
}
