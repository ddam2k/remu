use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

#[derive(Default, Serialize, Deserialize)]
pub struct Uart {
    pub input: VecDeque<u8>,
    pub output: Vec<u8>,
    ier: u8,
    lcr: u8,
    mcr: u8,
    scratch: u8,
    divisor: u16,
    ready_at: u64,
    tx_irq: bool,
    fifo: bool,
}
impl Uart {
    pub fn irq(&self) -> bool {
        self.mcr & 8 != 0 && self.interrupt() != 1
    }
    fn interrupt(&self) -> u8 {
        if self.ier & 1 != 0 && !self.input.is_empty() {
            4
        } else if self.ier & 2 != 0 && self.tx_irq {
            2
        } else {
            1
        }
    }
    pub fn deadline(&self) -> Option<u64> {
        (self.ready_at != 0).then_some(self.ready_at)
    }

    pub fn advance(&mut self, now: u64) {
        if self.ready_at != 0 && now >= self.ready_at {
            self.ready_at = 0;
            self.tx_irq = true;
        }
    }
    pub fn read(&mut self, reg: u16) -> u8 {
        if self.lcr & 0x80 != 0 && reg < 2 {
            return self.divisor.to_le_bytes()[reg as usize];
        }
        match reg {
            0 => self.input.pop_front().unwrap_or(0),
            1 => self.ier,
            2 => {
                let mut x = self.interrupt();
                if x == 2 {
                    self.tx_irq = false;
                }
                if self.fifo {
                    x |= 0xc0;
                }
                x
            }
            3 => self.lcr,
            4 => self.mcr,
            5 => (if self.ready_at == 0 { 0x60 } else { 0 }) | u8::from(!self.input.is_empty()),
            6 if self.mcr & 16 != 0 => {
                (self.mcr & 1) << 5
                    | (self.mcr & 2) << 3
                    | (self.mcr & 4) << 4
                    | (self.mcr & 8) << 4
            }
            6 => 0xb0,
            7 => self.scratch,
            _ => 255,
        }
    }
    pub fn write(&mut self, reg: u16, v: u8, now: u64) {
        if self.lcr & 0x80 != 0 && reg < 2 {
            let mut bytes = self.divisor.to_le_bytes();
            bytes[reg as usize] = v;
            self.divisor = u16::from_le_bytes(bytes);
            return;
        }
        match reg {
            0 => {
                if self.mcr & 16 != 0 {
                    if self.input.len() < if self.fifo { 16 } else { 1 } {
                        self.input.push_back(v);
                    }
                } else {
                    self.output.push(v);
                }
                if self.ier & 2 != 0 {
                    let start = if self.fifo {
                        now.max(self.ready_at)
                    } else {
                        now
                    };
                    self.ready_at =
                        start + 1_000_000_000 * 10 * u64::from(self.divisor.max(1)) / 115200;
                    self.tx_irq = false;
                }
            }
            1 => {
                if self.ier & 2 == 0 && v & 2 != 0 && self.ready_at == 0 {
                    self.tx_irq = true;
                }
                self.ier = v & 15;
            }
            2 => {
                self.fifo = v & 1 != 0;
                if v & 2 != 0 {
                    self.input.clear();
                }
                if v & 4 != 0 {
                    self.ready_at = 0;
                    self.tx_irq = true;
                }
            }
            3 => self.lcr = v,
            4 => self.mcr = v & 31,
            7 => self.scratch = v,
            _ => {}
        }
    }
}
