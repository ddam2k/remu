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
pub const MAX_WIDTH: u16 = 3840;
pub const MAX_HEIGHT: u16 = 2160;
pub const VRAM_BASE: u64 = 0xe000_0000;
pub const MMIO_BASE: u64 = 0xf000_0000;
pub const ROM_BASE: u64 = 0xf100_0000;
pub const ROM_SIZE: usize = 64 << 10;
pub(crate) type Mode = (usize, usize, usize, usize, usize);

pub const RESOLUTIONS: &[(u16, u16)] = &[
    (640, 480),
    (800, 600),
    (1024, 768),
    (1280, 720),
    (1280, 1024),
    (1600, 900),
    (1920, 1080),
    (1920, 1200),
    (2560, 1440),
    (2560, 1600),
    (3840, 2160),
];

pub fn valid_display(vram_mib: u16, width: u16, height: u16) -> bool {
    let limit = match vram_mib {
        16 => (1920, 1200),
        32 => (2560, 1600),
        64 => (MAX_WIDTH, MAX_HEIGHT),
        _ => return false,
    };
    RESOLUTIONS.contains(&(width, height)) && width <= limit.0 && height <= limit.1
}

fn default_vram_size() -> usize {
    VRAM_SIZE
}
fn default_max_width() -> u16 {
    1920
}
fn default_max_height() -> u16 {
    1200
}
fn default_edid() -> [u8; 128] {
    [0; 128]
}

// CVT reduced-blanking 60 Hz timings. The first detailed timing is the
// monitor's preferred mode; smaller modes remain available to the guest.
const TIMINGS: &[(u16, u16, u16, u16, u16, u16, u16, u16, u16)] = &[
    (640, 480, 2350, 800, 688, 720, 483, 487, 494),
    (800, 600, 3550, 960, 848, 880, 603, 607, 618),
    (1024, 768, 5600, 1184, 1072, 1104, 771, 775, 790),
    (1280, 720, 6375, 1440, 1328, 1360, 723, 728, 741),
    (1280, 1024, 9075, 1440, 1328, 1360, 1027, 1034, 1054),
    (1600, 900, 9750, 1760, 1648, 1680, 903, 908, 926),
    (1920, 1080, 13850, 2080, 1968, 2000, 1083, 1088, 1111),
    (1920, 1200, 15400, 2080, 1968, 2000, 1203, 1209, 1235),
    (2560, 1440, 24150, 2720, 2608, 2640, 1443, 1448, 1481),
    (2560, 1600, 26850, 2720, 2608, 2640, 1603, 1609, 1646),
    (3840, 2160, 53300, 4000, 3888, 3920, 2163, 2168, 2222),
];

fn make_edid(max_width: u16, max_height: u16) -> [u8; 128] {
    let mut edid = [0u8; 128];
    edid[..8].copy_from_slice(&[0, 255, 255, 255, 255, 255, 255, 0]);
    let vendor = (18u16 << 10) | (13 << 5) | 21; // RMU
    edid[8..10].copy_from_slice(&vendor.to_be_bytes());
    edid[10..12].copy_from_slice(&1u16.to_le_bytes());
    edid[12..16].copy_from_slice(&1u32.to_le_bytes());
    edid[16..20].copy_from_slice(&[1, 36, 1, 4]);
    edid[20] = 0x80; // digital input
    edid[23] = 0xff; // unspecified gamma
    edid[24] = 0x02; // preferred timing in the first detailed descriptor
    edid[21] = 51;
    edid[22] = 29;
    edid[35] = 0x20; // 640x480 at 60 Hz
    if max_width >= 800 && max_height >= 600 {
        edid[35] |= 0x01; // 800x600 at 60 Hz
    }
    if max_width >= 1024 && max_height >= 768 {
        edid[36] = 0x08; // 1024x768 at 60 Hz
    }
    edid[38..54].fill(1); // unused standard timings (01 01)
    let mut standard = 0;
    for &(width, height) in RESOLUTIONS {
        if width > max_width || height > max_height || width > 2288 || width < 640 {
            continue;
        }
        if standard == 8 {
            break;
        }
        let ratio = match (u32::from(width) * 10 / u32::from(height)) as u8 {
            12 => 2, // 5:4
            13 => 1, // 4:3
            16 => 0, // 16:10
            17 => 3, // 16:9
            _ => continue,
        };
        edid[38 + standard * 2] = (width / 8 - 31) as u8;
        edid[39 + standard * 2] = ratio << 6; // 60 Hz
        standard += 1;
    }
    let mut detailed = 0;
    for &(width, height, clock, htotal, hstart, hend, vstart, vend, vtotal) in TIMINGS.iter().rev()
    {
        if width > max_width || height > max_height || detailed == 4 {
            continue;
        }
        let offset = 54 + detailed * 18;
        let dtd = &mut edid[offset..offset + 18];
        let hblank = htotal - width;
        let vblank = vtotal - height;
        let hfront = hstart - width;
        let hsync = hend - hstart;
        let vfront = vstart - height;
        let vsync = vend - vstart;
        dtd[..2].copy_from_slice(&clock.to_le_bytes());
        dtd[2] = width as u8;
        dtd[3] = hblank as u8;
        dtd[4] = ((width >> 8) as u8) << 4 | (hblank >> 8) as u8;
        dtd[5] = height as u8;
        dtd[6] = vblank as u8;
        dtd[7] = ((height >> 8) as u8) << 4 | (vblank >> 8) as u8;
        dtd[8] = hfront as u8;
        dtd[9] = hsync as u8;
        dtd[10] = (vfront as u8) << 4 | vsync as u8;
        dtd[11] = ((hfront >> 8) as u8) << 6 | ((hsync >> 8) as u8) << 4;
        dtd[12] = 0xfe; // 510 mm virtual monitor width
        dtd[13] = 0x22; // 290 mm virtual monitor height
        dtd[14] = 0x11;
        dtd[17] = 0x1a; // digital separate sync, +H/-V
        detailed += 1;
    }
    edid[127] = 0u8.wrapping_sub(edid[..127].iter().fold(0u8, |sum, b| sum.wrapping_add(*b)));
    edid
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Registers {
    pub index: u16,
    pub vbe: [u16; 10],
    #[serde(skip, default = "default_vram_size")]
    vram_size: usize,
    #[serde(skip, default = "default_max_width")]
    max_width: u16,
    #[serde(skip, default = "default_max_height")]
    max_height: u16,
    #[serde(skip, default = "default_edid")]
    edid: [u8; 128],
}

impl Default for Registers {
    fn default() -> Self {
        Self::new(16, 1920, 1200)
    }
}

impl Registers {
    pub fn new(vram_mib: u16, max_width: u16, max_height: u16) -> Self {
        Self {
            index: 0,
            vbe: [0; 10],
            vram_size: usize::from(vram_mib) << 20,
            max_width,
            max_height,
            edid: make_edid(max_width, max_height),
        }
    }

    pub fn configure(&mut self, vram_mib: u16, max_width: u16, max_height: u16) {
        self.vram_size = usize::from(vram_mib) << 20;
        self.max_width = max_width;
        self.max_height = max_height;
        self.edid = make_edid(max_width, max_height);
    }

    pub fn vram_size(&self) -> usize {
        self.vram_size
    }

    fn get(&self, index: usize) -> u16 {
        match index {
            0 => 0xb0c5,
            10 => (self.vram_size / 65536) as u16,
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
        if offset < 0x400 && offset + data.len() <= 0x400 {
            if !write {
                for (i, byte) in data.iter_mut().enumerate() {
                    *byte = self.edid.get(offset + i).copied().unwrap_or(0);
                }
            }
        } else if (0x500..0x516).contains(&offset) && offset + data.len() <= 0x516 {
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
        if !(64..=usize::from(self.max_width)).contains(&width)
            || !(64..=usize::from(self.max_height)).contains(&height)
        {
            return None;
        }
        let stride = usize::from(self.vbe[6])
            .max(width)
            .checked_mul(bytes_per_pixel)?;
        let offset = usize::from(self.vbe[8])
            .checked_mul(bytes_per_pixel)?
            .checked_add(usize::from(self.vbe[9]).checked_mul(stride)?)?;
        let size = height.checked_mul(stride)?;
        (offset.checked_add(size)? <= self.vram_size).then_some((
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
    size: usize,
}

// KVM writes to this page-aligned mapping. Volatile reads copy a frame while vCPUs run.
unsafe impl Send for Memory {}
unsafe impl Sync for Memory {}

impl Memory {
    pub fn new(rom: Option<&[u8]>, size: usize) -> Result<Self> {
        if let Some(rom) = rom {
            ensure!(
                rom.len() <= ROM_SIZE && rom.len() >= 512 && rom[..2] == [0x55, 0xaa],
                "invalid video option ROM"
            );
        }
        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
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
                    libc::munmap(base.as_ptr().cast(), size);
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
        Ok(Self {
            base,
            rom: rom_ptr,
            size,
        })
    }

    pub fn host(&self) -> u64 {
        self.base.as_ptr() as u64
    }
    pub fn size(&self) -> usize {
        self.size
    }
    pub fn rom_host(&self) -> Option<u64> {
        self.rom.map(|p| p.as_ptr() as u64)
    }

    pub fn load(&mut self, file: &File) -> Result<()> {
        ensure!(
            file.metadata()?.len() == self.size as u64,
            "snapshot video RAM size mismatch"
        );
        let mut file = file.try_clone()?;
        file.seek(SeekFrom::Start(0))?;
        let mut chunk = [0u8; 4096];
        for offset in (0..self.size).step_by(chunk.len()) {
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
        for offset in (0..self.size).step_by(chunk.len()) {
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
            libc::munmap(self.base.as_ptr().cast(), self.size);
            if let Some(ptr) = self.rom {
                libc::munmap(ptr.as_ptr().cast(), ROM_SIZE);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_arch = "x86_64")]
    use kvm_bindings::{KVM_MEM_LOG_DIRTY_PAGES, kvm_userspace_memory_region};
    #[cfg(target_arch = "x86_64")]
    use kvm_ioctls::{Kvm, VcpuExit};
    #[cfg(target_arch = "x86_64")]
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
    fn configured_display_reports_vram_and_preferred_edid_mode() {
        for (vram, width, height) in [(16, 1920, 1080), (32, 2560, 1440), (64, 3840, 2160)] {
            assert!(valid_display(vram, width, height));
            let mut regs = Registers::new(vram, width, height);
            assert_eq!(regs.get(10), vram * 16);
            let mut edid = [0u8; 128];
            regs.mmio(0, &mut edid, false);
            assert_eq!(&edid[..8], &[0, 255, 255, 255, 255, 255, 255, 0]);
            assert_eq!(
                edid.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)),
                0
            );
            let preferred = &edid[54..72];
            assert_eq!(
                u16::from(preferred[2]) | u16::from(preferred[4] >> 4) << 8,
                width
            );
            assert_eq!(
                u16::from(preferred[5]) | u16::from(preferred[7] >> 4) << 8,
                height
            );
            regs.vbe[1] = width;
            regs.vbe[2] = height;
            regs.vbe[3] = 32;
            regs.vbe[4] = 1;
            assert!(regs.mode().is_some());
            regs.vbe[2] = height + 1;
            assert!(regs.mode().is_none());
        }
        assert!(!valid_display(16, 2560, 1440));
        assert!(!valid_display(32, 3840, 2160));
    }

    #[test]
    fn video_snapshot_requires_configured_vram_size() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("video.raw");
        let large = Memory::new(None, 32 << 20).unwrap();
        large.save(&file).unwrap();
        assert_eq!(std::fs::metadata(&file).unwrap().len(), 32 << 20);
        assert!(
            Memory::new(None, VRAM_SIZE)
                .unwrap()
                .load(&File::open(&file).unwrap())
                .is_err()
        );
        Memory::new(None, 32 << 20)
            .unwrap()
            .load(&File::open(&file).unwrap())
            .unwrap();
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn kvm_dirty_log_skips_unwritten_video_pages() {
        let Ok(kvm) = Kvm::new() else { return };
        let vm = kvm.create_vm().unwrap();
        let code = Memory::new(None, VRAM_SIZE).unwrap();
        let video = Memory::new(None, VRAM_SIZE).unwrap();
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

    #[cfg(target_arch = "x86_64")]
    #[test]
    #[ignore = "run with cargo test --release --lib benchmark_idle_video_capture -- --ignored --nocapture"]
    fn benchmark_idle_video_capture() {
        let Ok(kvm) = Kvm::new() else { return };
        let vm = kvm.create_vm().unwrap();
        let video = Memory::new(None, VRAM_SIZE).unwrap();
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
        let memory = Memory::new(None, VRAM_SIZE).unwrap();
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
        let source = Memory::new(None, VRAM_SIZE).unwrap();
        unsafe {
            source.base.as_ptr().add(8192).write_volatile(0xa5);
        }
        source.save(&path).unwrap();
        let mut restored = Memory::new(None, VRAM_SIZE).unwrap();
        restored.load(&File::open(&path).unwrap()).unwrap();
        assert_eq!(
            unsafe { restored.base.as_ptr().add(8192).read_volatile() },
            0xa5
        );
    }
}
