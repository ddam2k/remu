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

    fn mode(&self) -> Option<(usize, usize, usize, usize, usize)> {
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
