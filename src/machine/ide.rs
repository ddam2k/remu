use crate::{
    boot::{le16, le32, p16, p32, p64},
    disk::Disk,
    memory::Memory,
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    os::{fd::AsRawFd, unix::fs::FileExt},
    path::Path,
};

pub struct Cd {
    media: CdMedia,
    sectors: u32,
}

enum CdMedia {
    File(File),
    Image(Vec<u8>),
}

impl Cd {
    pub fn open(path: &str) -> Result<Option<Self>> {
        if path.is_empty() {
            return Ok(None);
        }
        let file = File::open(Path::new(path))?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let info = file.metadata()?;
        ensure!(
            info.is_file() && info.len() >= 2048 && info.len() % 2048 == 0,
            "invalid ISO image"
        );
        Ok(Some(Self {
            media: CdMedia::File(file),
            sectors: u32::try_from(info.len() / 2048)?,
        }))
    }

    pub(super) fn from_image(image: Vec<u8>) -> Self {
        Self {
            sectors: (image.len() / 2048) as u32,
            media: CdMedia::Image(image),
        }
    }

    pub(super) fn image(&self) -> Option<&[u8]> {
        match &self.media {
            CdMedia::Image(image) => Some(image),
            CdMedia::File(_) => None,
        }
    }

    fn read(&self, at: u64, data: &mut [u8]) -> bool {
        match &self.media {
            CdMedia::File(file) => file.read_exact_at(data, at).is_ok(),
            CdMedia::Image(image) => {
                let Some(contents) = image
                    .get(at as usize..)
                    .and_then(|rest| rest.get(..data.len()))
                else {
                    return false;
                };
                data.copy_from_slice(contents);
                true
            }
        }
    }
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Serialize)]
enum Phase {
    #[default]
    Idle,
    Reply,
    CdReply,
    Read,
    Write,
    Packet,
    CdRead,
    DmaRead,
    DmaWrite,
    CdDma,
    ReplyDma,
}

#[derive(Default, Deserialize, Serialize)]
struct Drive {
    regs: [u8; 8],
    high: [u8; 6],
    pending: bool,
    phase: Phase,
    buffer: Vec<u8>,
    cursor: usize,
    lba: u64,
    remaining: u32,
    chunk: u32,
    multiple: u8,
    limit: usize,
    sense: [u8; 3],
    ejected: bool,
    locked: bool,
    unit_attention: bool,
    cd: bool,
}

impl Drive {
    fn new(cd: bool, present: bool) -> Self {
        let mut d = Self {
            cd,
            ..Self::default()
        };
        if present {
            d.regs[1..4].copy_from_slice(&[1, 1, 1]);
            if cd {
                d.regs[4..6].copy_from_slice(&[0x14, 0xeb]);
            } else {
                d.regs[7] = 0x50;
            }
        }
        d
    }
    fn error(&mut self, error: u8) {
        self.regs[1] = error;
        self.regs[7] = if self.cd { 0x41 } else { 0x51 };
        self.phase = Phase::Idle;
        self.pending = true;
        if self.cd {
            self.regs[2] = 3;
        }
    }
    fn finish(&mut self) {
        self.phase = Phase::Idle;
        self.regs[7] = if self.cd { 0x40 } else { 0x50 };
        if self.cd {
            self.regs[2] = 3;
            self.regs[4] = 0;
            self.regs[5] = 0;
        }
        self.pending = true;
    }
    fn data(&mut self, phase: Phase, bytes: Vec<u8>, irq: bool) {
        self.phase = phase;
        self.buffer = bytes;
        self.cursor = 0;
        self.regs[7] = if self.cd { 0x48 } else { 0x58 };
        self.pending = irq;
        if self.cd && phase != Phase::Packet {
            self.regs[2] = 2;
            self.regs[4..6].copy_from_slice(&(self.buffer.len() as u16).to_le_bytes());
        }
    }
}

#[derive(Default, Deserialize, Serialize)]
pub struct Channel {
    drives: [Drive; 2],
    pub selected: usize,
    control: u8,
    command: u8,
    bm_status: u8,
    prd: u32,
}

pub fn geometry(disk: &Disk) -> (u32, u32, u32) {
    let sectors = disk.len / 512;
    (
        u32::try_from((sectors / (16 * 63)).clamp(1, 16383)).unwrap(),
        16,
        63,
    )
}

impl Channel {
    pub(crate) fn validate_optical(&self) -> Result<()> {
        ensure!(
            self.selected < self.drives.len()
                && self.drives.iter().all(|drive| {
                    drive.cd
                        && drive.buffer.len() <= u16::MAX as usize
                        && (!matches!(drive.phase, Phase::Reply | Phase::CdReply | Phase::CdRead)
                            || drive.cursor < drive.buffer.len())
                        && drive.limit <= u16::MAX as usize
                        && drive.lba <= (u64::from(u32::MAX) + 1) * 2048
                        && matches!(
                            drive.phase,
                            Phase::Idle
                                | Phase::Reply
                                | Phase::CdReply
                                | Phase::Packet
                                | Phase::CdRead
                                | Phase::CdDma
                                | Phase::ReplyDma
                        )
                        && (drive.phase != Phase::Packet
                            || (drive.buffer.len() == 12 && drive.cursor < 12))
                }),
            "invalid snapshot optical drive state"
        );
        Ok(())
    }

    pub fn new(primary: bool, ide: bool, cds: &[Option<Cd>; 2]) -> Self {
        Self {
            drives: if primary {
                [Drive::new(false, ide), Drive::new(false, false)]
            } else {
                [Drive::new(true, true), Drive::new(true, cds[1].is_some())]
            },
            ..Self::default()
        }
    }
    pub fn change_media(&mut self) {
        self.drives[0] = Drive::new(true, true);
        self.drives[0].unit_attention = true;
        self.bm_status &= !1;
        self.command &= !1;
    }
    pub fn irq(&mut self) -> bool {
        let pending = self.drives[self.selected].pending;
        if pending {
            self.bm_status |= 4;
        }
        self.control & 2 == 0 && pending
    }

    #[allow(clippy::too_many_arguments)]
    pub fn io(
        &mut self,
        reg: usize,
        width: usize,
        value: u32,
        write: bool,
        mut disk: Option<&mut Disk>,
        cds: Option<&[Option<Cd>; 2]>,
        memory: &mut Memory,
        master: bool,
    ) -> u32 {
        if write && reg == 6 {
            self.selected = ((value >> 4) & 1) as usize;
            self.drives[self.selected].regs[6] = value as u8 & 0x4f;
            return 0;
        }
        let cd = cds.and_then(|cds| cds[self.selected].as_ref());
        let has_disk = cds.is_none() && self.selected == 0 && disk.is_some();
        let optical = cds.is_some() && (self.selected == 0 || cd.is_some());
        if write && reg == 8 {
            let old = self.control;
            self.control = value as u8;
            if self.control & 4 != 0 {
                self.command &= !1;
                self.bm_status &= !1;
                for drive in &mut self.drives {
                    drive.pending = false;
                    drive.regs[7] = 0x80;
                }
            } else if old & 4 != 0 {
                let present = cds.map_or([disk.is_some(), false], |cds| [true, cds[1].is_some()]);
                for (drive, present) in self.drives.iter_mut().zip(present) {
                    *drive = Drive::new(cds.is_some(), present);
                }
            }
            return 0;
        }
        if !has_disk && !optical {
            return 0;
        }
        let d = &mut self.drives[self.selected];
        if !write && reg != 0 {
            return u32::from(match reg {
                6 => 0xa0 | (self.selected as u8) << 4 | d.regs[6],
                7 => {
                    d.pending = false;
                    d.regs[7]
                }
                8 => d.regs[7],
                2..=5 if self.control & 0x80 != 0 => d.high[reg],
                _ => d.regs[reg],
            });
        }
        if write && self.control & 4 != 0 {
            return 0;
        }
        if reg == 0 {
            if write {
                if !matches!(d.phase, Phase::Write | Phase::Packet) {
                    return 0;
                }
                for byte in &value.to_le_bytes()[..width] {
                    if d.cursor == d.buffer.len() {
                        break;
                    }
                    d.buffer[d.cursor] = *byte;
                    d.cursor += 1;
                }
                if d.cursor == d.buffer.len() {
                    if d.phase == Phase::Packet {
                        let packet: [u8; 12] = d.buffer.as_slice().try_into().unwrap();
                        atapi(d, cd, packet);
                    } else if let Some(disk) = &mut disk {
                        if disk.write(d.lba * 512, &d.buffer).is_err() {
                            d.error(0x40);
                        } else {
                            advance(d);
                            pio_disk(d, disk, false, true);
                        }
                    }
                }
            } else {
                if !matches!(
                    d.phase,
                    Phase::Read | Phase::Reply | Phase::CdReply | Phase::CdRead
                ) {
                    return u32::MAX;
                }
                let mut data = [0; 4];
                let len = width.min(d.buffer.len() - d.cursor);
                data[..len].copy_from_slice(&d.buffer[d.cursor..d.cursor + len]);
                d.cursor += len;
                if d.cursor == d.buffer.len() {
                    match d.phase {
                        Phase::Read => {
                            advance(d);
                            pio_disk(d, disk.as_mut().unwrap(), true, true);
                        }
                        Phase::CdRead => {
                            if let Some(cd) = cd {
                                pio_cd(d, cd)
                            } else {
                                sense(d, 2, 0x3a, 0)
                            }
                        }
                        Phase::CdReply => d.finish(),
                        Phase::Reply => {
                            d.phase = Phase::Idle;
                            d.regs[7] = if d.cd { 0x40 } else { 0x50 };
                        }
                        _ => {}
                    }
                }
                return u32::from_le_bytes(data);
            }
        } else if reg == 7 {
            let command = value as u8;
            let feature = d.regs[1];
            d.phase = Phase::Idle;
            d.pending = false;
            if optical {
                cd_command(d, command);
            } else {
                ata_command(d, disk.as_mut().unwrap(), command);
            }
            if command != 0xa0
                && command != 0xef
                && command != 0xec
                && command != 0xa1
                && d.phase == Phase::Idle
                && d.regs[7] & 1 == 0
            {
                d.regs[1] = 0;
            } else if command == 0xa0 {
                d.regs[1] = feature;
            }
        } else if (1..=5).contains(&reg) {
            d.high[reg] = d.regs[reg];
            d.regs[reg] = value as u8;
        }
        self.dma(disk, cd, memory, master);
        0
    }

    #[allow(clippy::too_many_arguments)]
    pub fn bm(
        &mut self,
        reg: usize,
        width: usize,
        value: u32,
        write: bool,
        disk: Option<&mut Disk>,
        cds: Option<&[Option<Cd>; 2]>,
        memory: &mut Memory,
        master: bool,
    ) -> u32 {
        let mut result = [0; 4];
        for (i, byte) in result[..width].iter_mut().enumerate() {
            let v = value.to_le_bytes()[i];
            match reg + i {
                0 => {
                    if write {
                        self.command = v & 9;
                        self.bm_status = self.bm_status & !1 | (v & 1);
                    }
                    *byte = self.command;
                }
                2 => {
                    if write {
                        self.bm_status = (self.bm_status & !0x60 | v & 0x60) & !(v & 6);
                    }
                    *byte = self.bm_status;
                }
                n @ 4..=7 => {
                    let mut bytes = self.prd.to_le_bytes();
                    if write {
                        bytes[n - 4] = if n == 4 { v & 0xfc } else { v };
                        self.prd = u32::from_le_bytes(bytes);
                    }
                    *byte = bytes[n - 4];
                }
                _ => {}
            }
        }
        if write {
            self.dma(
                disk,
                cds.and_then(|cds| cds[self.selected].as_ref()),
                memory,
                master,
            );
        }
        u32::from_le_bytes(result)
    }

    fn dma(&mut self, disk: Option<&mut Disk>, cd: Option<&Cd>, memory: &mut Memory, master: bool) {
        let d = &mut self.drives[self.selected];
        if !master
            || self.command & 1 == 0
            || self.bm_status & 1 == 0
            || !matches!(
                d.phase,
                Phase::DmaRead | Phase::DmaWrite | Phase::CdDma | Phase::ReplyDma
            )
        {
            return;
        }
        let read = d.phase != Phase::DmaWrite;
        let length = match d.phase {
            Phase::ReplyDma => d.buffer.len(),
            Phase::CdDma => d.remaining as usize * 2048,
            _ => d.remaining as usize * 512,
        };
        let mut transferred = 0;
        let mut valid = read == (self.command & 8 != 0);
        let mut disk = disk.filter(|_| self.selected == 0);
        let mut buffer = vec![0; 65536];
        for entry in 0..512 {
            if !valid || transferred == length {
                break;
            }
            let mut prd = [0; 8];
            if !memory.read(u64::from(self.prd) + 8 * entry, &mut prd) {
                valid = false;
                break;
            }
            let addr = u64::from(le32(&prd, 0));
            let mut size = usize::from(le16(&prd, 4) & 0xfffe);
            if size == 0 {
                size = 65536;
            }
            size = size.min(length - transferred);
            if (addr & 0xffff) + size as u64 > 65536 || memory.offset(addr, size).is_none() {
                valid = false;
                break;
            }
            let offset = transferred as u64;
            let data = &mut buffer[..size];
            valid = match d.phase {
                Phase::DmaRead => {
                    disk.as_ref()
                        .is_some_and(|disk| disk.read(d.lba * 512 + offset, data).is_ok())
                        && memory.write(addr, data)
                }
                Phase::DmaWrite => {
                    memory.read(addr, data)
                        && disk
                            .as_mut()
                            .is_some_and(|disk| disk.write(d.lba * 512 + offset, data).is_ok())
                }
                Phase::CdDma => {
                    cd.is_some_and(|cd| cd.read(d.lba * 2048 + offset, data))
                        && memory.write(addr, data)
                }
                Phase::ReplyDma => memory.write(addr, &d.buffer[transferred..transferred + size]),
                _ => false,
            };
            transferred += size;
            if le16(&prd, 6) & 0x8000 != 0 {
                break;
            }
        }
        self.bm_status &= !1;
        if valid && transferred == length {
            d.regs[2] = 0;
            d.finish();
        } else {
            self.bm_status |= 2;
            d.error(4);
        }
    }
}

fn advance(d: &mut Drive) {
    d.lba += u64::from(d.chunk);
    d.remaining -= d.chunk;
    d.regs[2] = d.remaining as u8;
    if d.regs[6] & 0x40 != 0 {
        let bytes = d.lba.to_le_bytes();
        d.regs[3..6].copy_from_slice(&bytes[..3]);
        d.high[3..6].copy_from_slice(&bytes[3..6]);
        d.regs[6] = 0x40 | bytes[3] & 15;
    }
}

fn pio_disk(d: &mut Drive, disk: &Disk, read: bool, irq: bool) {
    if d.remaining == 0 {
        d.phase = Phase::Idle;
        d.regs[7] = 0x50;
        d.pending = irq && !read;
        return;
    }
    let size = d.chunk.min(d.remaining);
    d.chunk = size;
    let mut data = vec![0; size as usize * 512];
    if read && disk.read(d.lba * 512, &mut data).is_err() {
        d.error(0x40);
    } else {
        d.data(if read { Phase::Read } else { Phase::Write }, data, irq);
    }
}

fn ata_command(d: &mut Drive, disk: &mut Disk, command: u8) {
    match command {
        0xec => d.data(Phase::Reply, identify(Some(disk)), true),
        0x20 | 0x21 | 0x24 | 0x29 | 0x30 | 0x31 | 0x34 | 0x39 | 0xc4 | 0xc5 | 0xc8 | 0xc9
        | 0xca | 0xcb | 0x25 | 0x35 => {
            let wide = matches!(command, 0x24 | 0x29 | 0x34 | 0x39 | 0x25 | 0x35);
            let read = matches!(
                command,
                0x20 | 0x21 | 0x24 | 0x29 | 0xc4 | 0xc8 | 0xc9 | 0x25
            );
            let dma = matches!(command, 0xc8 | 0xc9 | 0xca | 0xcb | 0x25 | 0x35);
            let multi = matches!(command, 0xc4 | 0xc5 | 0x29 | 0x39);
            let sector =
                (u32::from(d.regs[5]) << 16) | (u32::from(d.regs[4]) << 8) | u32::from(d.regs[3]);
            let mut count = u32::from(d.regs[2]);
            let lba = if wide {
                count |= u32::from(d.high[2]) << 8;
                u64::from(sector)
                    | u64::from(d.high[3]) << 24
                    | u64::from(d.high[4]) << 32
                    | u64::from(d.high[5]) << 40
            } else if d.regs[6] & 0x40 != 0 {
                u64::from(sector | u32::from(d.regs[6] & 15) << 24)
            } else {
                let (_, heads, spt) = geometry(disk);
                if d.regs[3] == 0 || u32::from(d.regs[3]) > spt {
                    d.error(0x10);
                    return;
                }
                u64::from(
                    ((sector >> 8) * heads + u32::from(d.regs[6] & 15)) * spt
                        + u32::from(d.regs[3])
                        - 1,
                )
            };
            if count == 0 {
                count = if wide { 65536 } else { 256 };
            }
            if lba >= disk.len / 512 || u64::from(count) > disk.len / 512 - lba {
                d.error(0x10);
                return;
            }
            d.lba = lba;
            d.remaining = count;
            d.chunk = if multi {
                u32::from(d.multiple.max(1))
            } else {
                1
            };
            if dma {
                d.phase = if read {
                    Phase::DmaRead
                } else {
                    Phase::DmaWrite
                };
                d.regs[7] = 0x50;
            } else {
                pio_disk(d, disk, read, read);
            }
        }
        0xe7 | 0xea => {
            if disk.flush().is_ok() {
                d.finish();
            } else {
                d.error(0x40);
            }
        }
        0xc6 => {
            if d.regs[2] <= 16 && (d.regs[2] == 0 || d.regs[2].is_power_of_two()) {
                d.multiple = d.regs[2];
                d.finish();
            } else {
                d.error(4);
            }
        }
        0xef => {
            if matches!(d.regs[1], 2 | 3 | 0x82 | 0x66 | 0xcc) {
                d.finish();
            } else {
                d.error(4);
            }
        }
        0x08 | 0x90 | 0x91 | 0x10..=0x1f | 0x40 | 0x41 | 0xe0 | 0xe1 | 0xe2 | 0xe3 | 0xe5 => {
            d.finish()
        }
        _ => d.error(4),
    }
}

fn identify(disk: Option<&Disk>) -> Vec<u8> {
    let mut data = vec![0; 512];
    if let Some(disk) = disk {
        let (c, h, s) = geometry(disk);
        for (word, value) in [
            (0, 0x40),
            (1, c as u16),
            (3, h as u16),
            (6, s as u16),
            (47, 0x8010),
            (49, 0x300),
            (53, 3),
            (54, c as u16),
            (55, h as u16),
            (56, s as u16),
            (63, 7),
            (64, 3),
            (80, 0x7e),
            (82, 0x4020),
            (83, 0x7400),
            (85, 0x4020),
            (86, 0x7400),
        ] {
            p16(&mut data, word * 2, value);
        }
        let sectors = disk.len / 512;
        p32(&mut data, 60 * 2, sectors.min(0x0fffffff) as u32);
        p64(&mut data, 100 * 2, sectors);
    } else {
        for (word, value) in [(0, 0x8580), (49, 0x300), (51, 0x200), (63, 7)] {
            p16(&mut data, word * 2, value);
        }
    }
    for (start, width, text) in [
        (20, 20, "REMU0001"),
        (46, 8, "1.0"),
        (
            54,
            40,
            if disk.is_some() {
                "REMU IDE DISK"
            } else {
                "REMU READ ONLY DVD-ROM"
            },
        ),
    ] {
        for i in 0..width {
            data[start + (i ^ 1)] = text.as_bytes().get(i).copied().unwrap_or(b' ');
        }
    }
    data
}

fn cd_command(d: &mut Drive, cmd: u8) {
    match cmd {
        0xa1 => d.data(Phase::Reply, identify(None), true),
        0xa0 => {
            d.limit = usize::from(le16(&d.regs, 4)) & !1;
            if d.limit == 0 {
                d.limit = 65534;
            }
            d.regs[2] = 1;
            d.data(Phase::Packet, vec![0; 12], false);
        }
        0x08 | 0x90 => {
            let (ejected, locked) = (d.ejected, d.locked);
            *d = Drive::new(true, true);
            d.ejected = ejected;
            d.locked = locked;
            d.pending = cmd == 0x90;
        }
        0xec => {
            d.regs[4] = 0x14;
            d.regs[5] = 0xeb;
            d.error(4);
        }
        0xef if d.regs[1] == 3 => d.finish(),
        _ => d.error(4),
    }
}

fn sense(d: &mut Drive, key: u8, asc: u8, ascq: u8) {
    d.sense = [key, asc, ascq];
    d.error(key << 4);
}
fn pio_cd(d: &mut Drive, cd: &Cd) {
    let left = d.remaining as usize;
    if left == 0 {
        d.finish();
        return;
    }
    let count = left.min(d.limit);
    let mut buffer = vec![0; count];
    if cd.read(d.lba, &mut buffer) {
        d.lba += count as u64;
        d.remaining -= count as u32;
        d.data(Phase::CdRead, buffer, true);
    } else {
        sense(d, 3, 0x11, 0);
    }
}

fn atapi(d: &mut Drive, cd: Option<&Cd>, q: [u8; 12]) {
    let be16 = |i| u16::from_be_bytes(q[i..i + 2].try_into().unwrap());
    let be32 = |i| u32::from_be_bytes(q[i..i + 4].try_into().unwrap());
    if d.unit_attention && !matches!(q[0], 3 | 0x12) {
        d.unit_attention = false;
        sense(d, 6, 0x28, 0);
        return;
    }
    if (d.ejected || cd.is_none()) && matches!(q[0], 0 | 0x25 | 0x28 | 0xa8 | 0x43) {
        sense(d, 2, 0x3a, 0);
        return;
    }
    let sectors = cd.map_or(0, |cd| cd.sectors);
    let (mut data, alloc) = match q[0] {
        0 => {
            d.finish();
            return;
        }
        3 => {
            let mut reply = vec![0; 18];
            reply[0] = 0x70;
            reply[2] = d.sense[0];
            reply[7] = 10;
            reply[12..14].copy_from_slice(&d.sense[1..]);
            d.sense = [0; 3];
            (reply, q[4] as usize)
        }
        0x12 if q[1] & 1 == 0 && q[2] == 0 => {
            let mut reply = vec![0; 36];
            reply[..5].copy_from_slice(&[5, 0x80, 2, 2, 31]);
            reply[8..36].copy_from_slice(b"REMU    READ ONLY DVD   1.0 ");
            (reply, q[4] as usize)
        }
        0x25 => (
            [&(sectors - 1).to_be_bytes()[..], &2048u32.to_be_bytes()].concat(),
            8,
        ),
        0x28 | 0xa8 => {
            let lba = be32(2);
            let count = if q[0] == 0x28 {
                u32::from(be16(7))
            } else {
                be32(6)
            };
            if lba > sectors || count > sectors - lba || count > 1 << 20 {
                sense(d, 5, 0x21, 0);
                return;
            }
            if count == 0 {
                d.finish();
                return;
            }
            if d.regs[1] & 1 != 0 {
                d.lba = u64::from(lba);
                d.remaining = count;
                d.phase = Phase::CdDma;
                d.regs[7] = 0x40;
            } else {
                d.lba = u64::from(lba) * 2048;
                d.remaining = count * 2048;
                pio_cd(d, cd.unwrap());
            }
            return;
        }
        0x1e => {
            d.locked = q[4] & 1 != 0;
            d.finish();
            return;
        }
        0x1b => {
            if q[4] & 2 != 0 {
                if q[4] & 1 == 0 && d.locked {
                    sense(d, 5, 0x53, 2);
                    return;
                }
                d.ejected = q[4] & 1 == 0;
            }
            d.finish();
            return;
        }
        0x43 => {
            let mut reply = vec![0, 0, 1, 1];
            for (track, sector) in [(1, 0u32), (0xaa, sectors)] {
                if q[6] == 0xaa && track == 1 {
                    continue;
                }
                reply.extend([0, 0x14, track, 0]);
                if q[1] & 2 != 0 {
                    let t = sector + 150;
                    reply.extend([0, (t / 4500) as u8, (t / 75 % 60) as u8, (t % 75) as u8]);
                } else {
                    reply.extend(sector.to_be_bytes());
                }
            }
            let len = (reply.len() - 2) as u16;
            reply[..2].copy_from_slice(&len.to_be_bytes());
            (reply, be16(7) as usize)
        }
        0x5a => {
            let mut reply = vec![0; 28];
            reply[1] = 26;
            reply[8] = 0x2a;
            reply[9] = 18;
            reply[10] = 3;
            (reply, be16(7) as usize)
        }
        0x46 => (vec![0, 0, 0, 4, 0, 0, 0, 8], be16(7) as usize),
        0x4a => (vec![0, 2, 0x80, 0x10], be16(7) as usize),
        _ => {
            sense(d, 5, 0x20, 0);
            return;
        }
    };
    data.truncate(alloc);
    if data.is_empty() {
        d.finish();
    } else if d.regs[1] & 1 != 0 {
        d.buffer = data;
        d.phase = Phase::ReplyDma;
        d.regs[7] = 0x40;
    } else {
        d.data(Phase::CdReply, data, true);
    }
}

#[cfg(test)]
mod media_tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn empty_drive_reports_no_media_and_change_reports_attention() {
        let cds = [None, None];
        let mut channel = Channel::new(false, false, &cds);
        assert!(channel.drives[0].cd);
        let mut drive = Drive::new(true, true);
        atapi(&mut drive, None, [0; 12]);
        assert_eq!(drive.sense, [2, 0x3a, 0]);
        channel.change_media();
        assert!(channel.drives[0].unit_attention);
        atapi(&mut channel.drives[0], None, [0; 12]);
        assert_eq!(channel.drives[0].sense, [6, 0x28, 0]);
        atapi(&mut channel.drives[0], None, [0; 12]);
        assert_eq!(channel.drives[0].sense, [2, 0x3a, 0]);
    }

    #[test]
    fn restored_optical_drive_continues_a_partial_packet() -> Result<()> {
        let cds = [None, Some(Cd::from_image(vec![0; 2048]))];
        let mut channel = Channel::new(false, false, &cds);
        channel.selected = 1;
        let drive = &mut channel.drives[1];
        drive.regs[1] = 0;
        cd_command(drive, 0xa0);
        // Save after the guest wrote the first word of an INQUIRY packet.
        drive.buffer[0] = 0x12;
        drive.cursor = 2;

        let mut restored: Channel = serde_json::from_slice(&serde_json::to_vec(&channel)?)?;
        restored.validate_optical()?;
        let mut memory = Memory::new(16 << 20, &[], None)?;
        for word in [0, 36, 0, 0, 0] {
            restored.io(0, 2, word, true, None, Some(&cds), &mut memory, false);
        }
        assert_eq!(restored.selected, 1);
        assert!(restored.irq());
        assert_eq!(restored.drives[1].buffer.len(), 36);
        assert_eq!(
            restored.io(0, 2, 0, false, None, Some(&cds), &mut memory, false),
            0x8005
        );
        Ok(())
    }

    #[test]
    fn mounted_media_prevents_deletion_lock() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(&vec![0; 2048]).unwrap();
        let cd = Cd::open(file.path().to_str().unwrap()).unwrap();
        assert!(cd.is_some());
        let other = File::open(file.path()).unwrap();
        assert_ne!(
            unsafe { libc::flock(other.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        drop(cd);
        assert_eq!(
            unsafe { libc::flock(other.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
    }
}
