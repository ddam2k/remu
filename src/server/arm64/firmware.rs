use crate::{api::Boot, arm64_boot as board, machine::uart::Uart, memory::Memory};
use anyhow::{Context, Result, ensure};
use kvm_bindings::{KVM_MEM_READONLY, kvm_userspace_memory_region};
use kvm_ioctls::VmFd;
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const CODE: &[u8] = include_bytes!("../../../firmware/edk2-aarch64-code.fd.gz");
const VARS: &[u8] = include_bytes!("../../../firmware/edk2-arm-vars.fd.gz");
const BLOCK_SIZE: usize = 256 << 10;

fn expand(data: &[u8]) -> Result<Vec<u8>> {
    let mut image = Vec::new();
    flate2::read::GzDecoder::new(data).read_to_end(&mut image)?;
    ensure!(
        image.len() == board::FLASH_SIZE as usize,
        "invalid ARM firmware image size"
    );
    Ok(image)
}

#[derive(Default)]
enum FlashMode {
    #[default]
    Array,
    Status,
    Id,
    Query,
    Program,
    Erase(usize),
    Lock,
    BufferCount,
    Buffer(usize, Vec<(usize, Vec<u8>)>),
}

struct Flash {
    data: Vec<u8>,
    path: PathBuf,
    mode: FlashMode,
    dirty: bool,
}

impl Flash {
    fn program(&mut self, offset: usize, bytes: &[u8]) {
        for (old, new) in self.data[offset..offset + bytes.len()]
            .iter_mut()
            .zip(bytes)
        {
            self.dirty |= *old != (*old & *new);
            *old &= *new;
        }
    }

    fn io(&mut self, offset: usize, bytes: &mut [u8], write: bool) {
        if offset + bytes.len() > self.data.len() {
            if !write {
                bytes.fill(0);
            }
            return;
        }
        if !write {
            let value = match self.mode {
                FlashMode::Array => {
                    bytes.copy_from_slice(&self.data[offset..offset + bytes.len()]);
                    return;
                }
                FlashMode::Id => match (offset % BLOCK_SIZE) / 4 {
                    0 => 0x89,
                    1 => 0x18,
                    _ => 0,
                },
                FlashMode::Query => match offset / 4 {
                    0x10 => b'Q',
                    0x11 => b'R',
                    0x12 => b'Y',
                    0x13 => 1,
                    0x27 => 25,
                    0x2a => 6,
                    0x2c => 1,
                    0x2d => 255,
                    0x2f => 0,
                    0x30 => 2,
                    _ => 0,
                },
                _ => 0x80,
            };
            for (index, byte) in bytes.iter_mut().enumerate() {
                *byte = if (offset + index) % 2 == 0 { value } else { 0 };
            }
            return;
        }
        let mode = std::mem::take(&mut self.mode);
        self.mode = match mode {
            FlashMode::Program => {
                self.program(offset, bytes);
                FlashMode::Status
            }
            FlashMode::Erase(block) => {
                if bytes[0] == 0xd0 && (offset / BLOCK_SIZE) * BLOCK_SIZE == block {
                    self.data[block..block + BLOCK_SIZE].fill(0xff);
                    self.dirty = true;
                }
                FlashMode::Status
            }
            FlashMode::Lock => FlashMode::Status,
            FlashMode::BufferCount => FlashMode::Buffer(usize::from(bytes[0]) + 1, Vec::new()),
            FlashMode::Buffer(remaining, mut buffer) => {
                if remaining == 0 {
                    if bytes[0] == 0xd0 {
                        for (offset, data) in buffer {
                            self.program(offset, &data);
                        }
                    }
                    FlashMode::Status
                } else {
                    buffer.push((offset, bytes.to_vec()));
                    FlashMode::Buffer(remaining - 1, buffer)
                }
            }
            _ => match bytes[0] {
                0x90 => FlashMode::Id,
                0x98 => FlashMode::Query,
                0x70 | 0x50 => FlashMode::Status,
                0x40 | 0x10 => FlashMode::Program,
                0x20 => FlashMode::Erase(offset / BLOCK_SIZE * BLOCK_SIZE),
                0x60 => FlashMode::Lock,
                0xe8 => FlashMode::BufferCount,
                _ => FlashMode::Array,
            },
        };
    }

    fn flush(&mut self) -> Result<()> {
        if self.dirty {
            let parent = self
                .path
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let mut temp = tempfile::NamedTempFile::new_in(parent)?;
            temp.write_all(&self.data)?;
            temp.as_file().sync_all()?;
            temp.persist(&self.path)?;
            self.dirty = false;
        }
        Ok(())
    }
}

pub(super) struct Firmware {
    code: Memory,
    vars: Flash,
    serial: [u32; 18],
    selector: u16,
    cursor: usize,
    cpus: u8,
    ram_size: u64,
    last_flush: Instant,
    rtc: Rtc,
}

struct Rtc {
    base: u32,
    start: Instant,
    alarm: u32,
    enabled: bool,
    pending: bool,
    last: u32,
}

impl Rtc {
    fn new() -> Self {
        let base = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as u32;
        Self {
            base,
            start: Instant::now(),
            alarm: 0,
            enabled: false,
            pending: false,
            last: base,
        }
    }

    fn now(&self) -> u32 {
        self.base
            .wrapping_add(self.start.elapsed().as_secs() as u32)
    }

    fn update(&mut self) -> bool {
        let now = self.now();
        if now >= self.alarm && self.last < self.alarm {
            self.pending = true;
        }
        self.last = now;
        self.enabled && self.pending
    }

    fn io(&mut self, offset: usize, bytes: &mut [u8], write: bool) {
        let mut value = [0u8; 8];
        if write {
            value[..bytes.len()].copy_from_slice(bytes);
            let value = u32::from_le_bytes(value[..4].try_into().unwrap());
            match offset {
                4 => self.alarm = value,
                8 => {
                    self.base = value;
                    self.start = Instant::now();
                    self.last = value;
                }
                0x10 => self.enabled = value & 1 != 0,
                0x1c => self.pending = false,
                _ => (),
            }
        } else {
            self.update();
            let data = match offset {
                0 => self.now(),
                4 => self.alarm,
                8 => self.base,
                0xc => 1,
                0x10 => u32::from(self.enabled),
                0x14 => u32::from(self.pending),
                0x18 => u32::from(self.pending && self.enabled),
                0xfe0..=0xffc => {
                    u32::from([0x31u8, 0x10, 0x04, 0, 0x0d, 0xf0, 0x05, 0xb1][(offset - 0xfe0) / 4])
                }
                _ => 0,
            };
            value[..4].copy_from_slice(&data.to_le_bytes());
            bytes.copy_from_slice(&value[..bytes.len()]);
        }
    }
}

impl Firmware {
    pub(super) fn new(boot: &Boot) -> Result<Self> {
        let mut code = Memory::contiguous(board::FLASH_SIZE as usize, 0)?;
        ensure!(code.write(0, &expand(CODE)?), "map ARM UEFI code");
        let path = PathBuf::from(format!("{}.arm64-uefi-vars.fd", boot.disk));
        let data = match fs::read(&path) {
            Ok(data) => data,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => expand(VARS)?,
            Err(error) => return Err(error.into()),
        };
        ensure!(
            data.len() == board::FLASH_SIZE as usize,
            "invalid ARM UEFI variable image size"
        );
        Ok(Self {
            code,
            vars: Flash {
                data,
                path,
                mode: FlashMode::Array,
                dirty: false,
            },
            serial: [0; 18],
            selector: 0,
            cursor: 0,
            cpus: boot.cpus,
            ram_size: u64::from(boot.memory_mib) << 20,
            last_flush: Instant::now(),
            rtc: Rtc::new(),
        })
    }

    pub(super) fn register(&self, vm: &VmFd) -> Result<()> {
        unsafe {
            vm.set_user_memory_region(kvm_userspace_memory_region {
                slot: 1,
                flags: KVM_MEM_READONLY,
                guest_phys_addr: 0,
                memory_size: board::FLASH_SIZE,
                userspace_addr: self.code.host(0),
            })
        }
        .context("register ARM UEFI ROM")
    }

    pub(super) fn flush(&mut self) -> Result<()> {
        self.vars.flush()?;
        self.last_flush = Instant::now();
        Ok(())
    }

    pub(super) fn poll(&mut self) -> Result<bool> {
        if self.vars.dirty && self.last_flush.elapsed() >= Duration::from_secs(2) {
            self.flush()?;
        }
        Ok(self.rtc.update())
    }

    fn serial_status(&self, uart: &Uart) -> u32 {
        (1 << 5)
            | if uart.input.is_empty() {
                0
            } else {
                (1 << 4) | (1 << 6)
            }
    }

    pub(super) fn irq(&self, uart: &Uart) -> bool {
        self.serial_status(uart) & self.serial[14] != 0
    }

    pub(super) fn io(
        &mut self,
        uart: &mut Uart,
        address: u64,
        bytes: &mut [u8],
        write: bool,
    ) -> bool {
        if (board::FLASH_SIZE..2 * board::FLASH_SIZE).contains(&address) {
            self.vars
                .io((address - board::FLASH_SIZE) as usize, bytes, write);
        } else if (board::UART_BASE..board::UART_BASE + 0x1000).contains(&address) {
            let offset = (address - board::UART_BASE) as usize;
            let mut data = [0u8; 8];
            data[..bytes.len()].copy_from_slice(bytes);
            let value = if write {
                match offset {
                    0 => uart.output.push(bytes[0]),
                    0x24..=0x38 => {
                        self.serial[offset / 4] = u32::from_le_bytes(data[..4].try_into().unwrap())
                    }
                    _ => (),
                }
                0
            } else {
                match offset {
                    0 => u32::from(uart.input.pop_front().unwrap_or(0)),
                    0x18 => 0x80 | if uart.input.is_empty() { 0x10 } else { 0 },
                    0x3c => self.serial_status(uart),
                    0x40 => self.serial_status(uart) & self.serial[14],
                    0xfe0..=0xffc => u32::from(
                        [0x11u8, 0x10, 0x14, 0, 0x0d, 0xf0, 0x05, 0xb1][(offset - 0xfe0) / 4],
                    ),
                    0x24..=0x38 => self.serial[offset / 4],
                    _ => 0,
                }
            };
            if !write {
                data.fill(0);
                data[..4].copy_from_slice(&value.to_le_bytes());
                bytes.copy_from_slice(&data[..bytes.len()]);
            }
        } else if (board::RTC_BASE..board::RTC_BASE + 0x1000).contains(&address) {
            self.rtc
                .io((address - board::RTC_BASE) as usize, bytes, write);
        } else if (board::FW_CFG_BASE..board::FW_CFG_BASE + 0x18).contains(&address) {
            let offset = address - board::FW_CFG_BASE;
            if write && offset == 8 && bytes.len() == 2 {
                self.selector = u16::from_be_bytes([bytes[0], bytes[1]]);
                self.cursor = 0;
            } else if !write {
                let cpus = u16::from(self.cpus).to_le_bytes();
                let ram = self.ram_size.to_le_bytes();
                let data: &[u8] = match self.selector {
                    0 => b"QEMU",
                    1 => &[1, 0, 0, 0],
                    3 => &ram,
                    5 | 0xf => &cpus,
                    _ => &[],
                };
                for byte in bytes {
                    *byte = data.get(self.cursor).copied().unwrap_or(0);
                    self.cursor = self.cursor.saturating_add(1);
                }
            }
        } else {
            return false;
        }
        true
    }
}
