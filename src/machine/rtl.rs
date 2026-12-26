use crate::{
    boot::{le16, le32, p16, p32},
    memory::Memory,
    net::Network,
};
use std::time::{Duration, Instant};

pub struct Rtl {
    registers: [u8; 256],
    mac: [u8; 6],
    rx: u32,
    epoch: Instant,
    timer_fired: bool,
    ee_command: u16,
    ee_bits: u8,
    ee_word: u16,
    ee_out: u8,
    ee_last: u8,
}

impl Rtl {
    pub fn new(mac: [u8; 6]) -> Self {
        let mut r = Self {
            registers: [0; 256],
            mac,
            rx: 0,
            epoch: Instant::now(),
            timer_fired: false,
            ee_command: 0,
            ee_bits: 0,
            ee_word: 0,
            ee_out: 0,
            ee_last: 0,
        };
        r.registers[..6].copy_from_slice(&mac);
        r.registers[0x37] = 1;
        r.registers[0x52] = 0xc;
        r.registers[0x5e] = 0x10;
        for i in 0..4 {
            p32(&mut r.registers, 0x10 + 4 * i, 0x2000);
        }
        p32(&mut r.registers, 0x40, 0x74000000);
        for (offset, value) in [
            (0x38, 0xfff0),
            (0x62, 0x1000),
            (0x64, 0x782d),
            (0x66, 0x05e1),
            (0x68, 0x45e1),
            (0x6a, 1),
            (0x74, 0x03c0),
        ] {
            p16(&mut r.registers, offset, value);
        }
        r
    }
    fn ring(&self) -> u32 {
        8192 << ((self.registers[0x45] >> 3) & 3)
    }
    fn head(&self) -> u32 {
        u32::from(le16(&self.registers, 0x38).wrapping_add(16)) % self.ring()
    }
    fn free(&self) -> u32 {
        (self.head() + self.ring() - self.rx - 1) % self.ring()
    }
    fn ticks(&self) -> u32 {
        (self.epoch.elapsed().as_nanos() * 33 / 1000) as u32
    }
    fn status(&mut self, bits: u16) {
        let v = le16(&self.registers, 0x3e) | bits;
        p16(&mut self.registers, 0x3e, v);
    }
    pub fn irq(&self) -> bool {
        le16(&self.registers, 0x3c) & le16(&self.registers, 0x3e) != 0
    }
    pub fn read(&mut self, off: usize) -> u8 {
        match off {
            0x37 => self.registers[off] & !1 | u8::from(self.head() == self.rx),
            0x48 => {
                let ticks = self.ticks();
                p32(&mut self.registers, off, ticks);
                ticks as u8
            }
            0x3a | 0x3b => (self.rx >> (8 * (off - 0x3a))) as u8,
            0x60 | 0x61 => {
                let mut status = 0u16;
                for slot in 0..4 {
                    for (group, bit) in [13, 30, 14, 15].into_iter().enumerate() {
                        if le32(&self.registers, 0x10 + 4 * slot) & (1 << bit) != 0 {
                            status |= 1 << (group * 4 + slot);
                        }
                    }
                }
                (status >> (8 * (off - 0x60))) as u8
            }
            _ => self.registers.get(off).copied().unwrap_or(255),
        }
    }
    pub fn write(
        &mut self,
        off: usize,
        value: u8,
        master: bool,
        memory: &mut Memory,
        network: &mut Network,
    ) {
        if off >= 256 {
            return;
        }
        match off {
            0..=0xf
            | 0x20..=0x33
            | 0x38..=0x39
            | 0x3c..=0x3d
            | 0x52
            | 0x59
            | 0x5a
            | 0x62
            | 0x66
            | 0x67 => self.registers[off] = value,
            0x10..=0x1f => {
                let mask = [255, 0x1f, 0x3f, 0][off & 3];
                self.registers[off] = self.registers[off] & !mask | value & mask;
                if off & 3 == 1 && self.registers[0x37] & 4 != 0 {
                    let slot = (off - 0x10) / 4;
                    let base = 0x10 + 4 * slot;
                    let status = le32(&self.registers, base) & 0x003f1fff;
                    let len = (status & 0x1fff) as usize;
                    let mut frame = [0; 1518];
                    let address = u64::from(le32(&self.registers, 0x20 + 4 * slot));
                    let mut success = master
                        && (14..=frame.len()).contains(&len)
                        && memory.read(address, &mut frame[..len]);
                    if success {
                        let frame = &frame[..len.max(60)];
                        if self.registers[0x42] & 6 == 6 {
                            self.rx_frame(memory, frame);
                        } else {
                            success = network.send(frame);
                        }
                    }
                    p32(
                        &mut self.registers,
                        base,
                        status | if success { 0xa000 } else { 0x40002000 },
                    );
                    self.status(if success { 4 } else { 8 });
                }
            }
            0x37 => {
                if value & 0x10 != 0 {
                    *self = Self::new(self.mac);
                } else {
                    self.registers[off] = value & 12;
                }
            }
            0x3e | 0x3f => {
                self.registers[off] &= !value;
                if off == 0x3e && self.registers[0x37] & 8 != 0 && self.rx != self.head() {
                    self.registers[off] |= 1;
                }
            }
            0x40..=0x43 => {
                let mask = [255, 255, 0x7f, 3][off - 0x40];
                self.registers[off] = self.registers[off] & !mask | value & mask;
            }
            0x44..=0x47 => {
                self.registers[off] = value;
                self.rx %= self.ring();
            }
            0x48..=0x4b => {
                self.epoch = Instant::now();
                self.timer_fired = false;
            }
            0x4c..=0x4f => self.registers[off] = 0,
            0x50 => self.eeprom(value),
            0x54..=0x57 => {
                self.registers[off] = value;
                self.timer_fired = false;
            }
            0x58 => self.registers[off] = value & 0xc0,
            0x63 => self.registers[off] = value & !0x82,
            _ => {}
        }
    }
    fn eeprom(&mut self, v: u8) {
        if v & 0xc0 == 0x40 {
            self.registers[0x50] = 0;
            return;
        }
        let mut out = self.registers[0x50] & 1;
        if v & 8 == 0 {
            self.ee_bits = 0;
            self.ee_command = 0;
            self.ee_out = 0;
            out = 0;
        }
        if v & 0x88 == 0x88 && v & 4 != 0 && self.ee_last & 4 == 0 {
            if self.ee_bits < 9 {
                if self.ee_bits != 0 || v & 2 != 0 {
                    self.ee_command = (self.ee_command << 1) | u16::from((v >> 1) & 1);
                    self.ee_bits += 1;
                }
                if self.ee_bits == 9 {
                    self.ee_word = self.eeprom_word(self.ee_command & 63);
                    self.ee_out = 16;
                    out = 0;
                }
            } else if self.ee_command >> 6 == 6 {
                if self.ee_out == 0 {
                    self.ee_command = (self.ee_command & 0x1c0) | ((self.ee_command + 1) & 63);
                    self.ee_word = self.eeprom_word(self.ee_command & 63);
                    self.ee_out = 16;
                }
                self.ee_out -= 1;
                out = ((self.ee_word >> self.ee_out) & 1) as u8;
            }
        }
        self.ee_last = v;
        self.registers[0x50] = v & !1 | out;
    }
    fn eeprom_word(&self, address: u16) -> u16 {
        match address {
            0 => 0x8129,
            1 | 3 => 0x10ec,
            2 | 4 => 0x8139,
            7..=9 => le16(&self.mac, (address as usize - 7) * 2),
            _ => 0,
        }
    }
    pub(super) fn timer_timeout(&self) -> Option<Duration> {
        let target = le32(&self.registers, 0x54);
        if target == 0 || self.timer_fired {
            return None;
        }
        let ticks = target.saturating_sub(self.ticks());
        Some(Duration::from_nanos((u64::from(ticks) * 1000).div_ceil(33)))
    }

    pub(super) fn can_receive(&self, master: bool) -> bool {
        master && self.registers[0x37] & 8 != 0 && self.free() >= 1528
    }

    pub fn poll(&mut self, master: bool, memory: &mut Memory, network: &mut Network) {
        let target = le32(&self.registers, 0x54);
        if target != 0 && !self.timer_fired && self.ticks() >= target {
            self.timer_fired = true;
            self.status(0x4000);
        }
        if !self.can_receive(master) {
            return;
        }
        let mut frame = [0; 1518];
        for _ in 0..64 {
            if self.free() < 1528 {
                break;
            }
            let Some(len) = network.receive(&mut frame) else {
                break;
            };
            self.rx_frame(memory, &frame[..len]);
        }
    }
    fn rx_frame(&mut self, memory: &mut Memory, frame: &[u8]) {
        if frame.len() < 14 {
            return;
        }
        let flags = self.registers[0x44];
        let (dest, accepted) = if frame[..6] == [255; 6] {
            (0x2000, flags & 8 != 0)
        } else if frame[0] & 1 != 0 {
            let mut crc = u32::MAX;
            for &byte in &frame[..6] {
                for bit in 0..8 {
                    let carry = (crc >> 31) ^ u32::from((byte >> bit) & 1);
                    crc <<= 1;
                    if carry != 0 {
                        crc ^= 0x04c11db7;
                    }
                }
            }
            let hash = (crc >> 26) as usize;
            (
                0x8000,
                flags & 4 != 0 && self.registers[8 + hash / 8] & (1 << (hash % 8)) != 0,
            )
        } else {
            (0x4000, flags & 2 != 0 && frame[..6] == self.registers[..6])
        };
        if !accepted && flags & 1 == 0 {
            return;
        }
        let len = frame.len().max(60);
        let size = (len + 8).next_multiple_of(4);
        if size as u32 > self.free() {
            self.status(0x10);
            return;
        }
        let mut packet = [0; 1528];
        p16(&mut packet, 0, dest | 1);
        p16(&mut packet, 2, (len + 4) as u16);
        packet[4..4 + frame.len()].copy_from_slice(frame);
        let mut crc = u32::MAX;
        for &byte in &packet[4..4 + len] {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb88320 & 0u32.wrapping_sub(crc & 1));
            }
        }
        p32(&mut packet, 4 + len, !crc);
        let base = u64::from(le32(&self.registers, 0x30));
        let start = base + u64::from(self.rx);
        let first = if flags & 0x80 == 0 || self.ring() == 65536 {
            size.min((self.ring() - self.rx) as usize)
        } else {
            size
        };
        if memory.offset(start, first).is_none()
            || first < size && memory.offset(base, size - first).is_none()
        {
            self.status(0x8000);
            return;
        }
        memory.write(start, &packet[..first]);
        if first < size {
            memory.write(base, &packet[first..size]);
        }
        self.rx = (self.rx + size as u32) % self.ring();
        self.status(1);
    }
}

#[cfg(test)]
mod tests {
    use super::Rtl;

    #[test]
    fn eeprom_accepts_leading_zero_and_reads_sequential_mac_words() {
        let mut rtl = Rtl::new([0x52, 0x54, 0, 0x12, 0x34, 0x56]);
        let command = (6u16 << 6) | 7;
        for shift in (0..10).rev() {
            let bit = ((command >> shift) as u8 & 1) << 1;
            rtl.eeprom(0x88 | bit);
            rtl.eeprom(0x8c | bit);
        }
        for expected in [0x5452, 0x1200, 0x5634] {
            let mut word = 0;
            for _ in 0..16 {
                rtl.eeprom(0x88);
                rtl.eeprom(0x8c);
                word = (word << 1) | u16::from(rtl.read(0x50) & 1);
            }
            assert_eq!(word, expected);
        }
    }
}
