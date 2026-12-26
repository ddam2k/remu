//! PL031 real-time clock shared by ARM64 direct boot and UEFI.
use super::RTC_BASE;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub(crate) struct Rtc {
    base: u32,
    start: Instant,
    alarm: u32,
    enabled: bool,
    pending: bool,
    last: u32,
}

impl Rtc {
    pub(crate) fn new() -> Self {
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

    pub(crate) fn update(&mut self) -> bool {
        let now = self.now();
        if now >= self.alarm && self.last < self.alarm {
            self.pending = true;
        }
        self.last = now;
        self.enabled && self.pending
    }

    pub(crate) fn io(&mut self, address: u64, bytes: &mut [u8], write: bool) -> bool {
        if !(RTC_BASE..RTC_BASE + 0x1000).contains(&address) {
            return false;
        }
        let offset = (address - RTC_BASE) as usize;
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
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtc_starts_at_host_time_and_handles_alarm_interrupts() {
        let mut rtc = Rtc::new();
        let mut data = [0; 4];
        assert!(rtc.io(RTC_BASE, &mut data, false));
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        assert!(now.abs_diff(u64::from(u32::from_le_bytes(data))) <= 1);
        assert!(!rtc.io(RTC_BASE + 0x1000, &mut data, false));

        rtc.io(RTC_BASE + 8, &mut 100u32.to_le_bytes(), true);
        rtc.io(RTC_BASE + 4, &mut 101u32.to_le_bytes(), true);
        rtc.io(RTC_BASE + 0x10, &mut 1u32.to_le_bytes(), true);
        rtc.start -= std::time::Duration::from_secs(1);
        assert!(rtc.update());
        rtc.io(RTC_BASE + 0x1c, &mut 1u32.to_le_bytes(), true);
        assert!(!rtc.update());
    }
}
