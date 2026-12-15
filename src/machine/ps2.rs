use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

const OUTPUT_LIMIT: usize = 512;

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum Input {
    Key { code: String, down: bool },
    Mouse { dx: i16, dy: i16, buttons: u8 },
    Wheel { steps: i8 },
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Byte {
    value: u8,
    mouse: bool,
}

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
enum Pending {
    #[default]
    None,
    CommandByte,
    OutputPort,
    KeyboardLoop,
    MouseLoop,
    Mouse,
    KeyboardParameter(u8),
    MouseParameter(u8),
}

#[derive(Serialize, Deserialize)]
pub struct Ps2 {
    command: u8,
    output_port: u8,
    out: VecDeque<Byte>,
    pending: Pending,
    keyboard_disabled: bool,
    mouse_disabled: bool,
    keyboard_scanning: bool,
    mouse_reporting: bool,
    scan_set: u8,
    mouse_buttons: u8,
    #[serde(default)]
    mouse_wheel: bool,
    #[serde(default = "default_mouse_sample_rates")]
    mouse_sample_rates: [u8; 3],
}

fn default_mouse_sample_rates() -> [u8; 3] {
    [0, 0, 100]
}

impl Default for Ps2 {
    fn default() -> Self {
        Self {
            command: 0,
            output_port: 0x11,
            out: VecDeque::new(),
            pending: Pending::None,
            keyboard_disabled: false,
            mouse_disabled: false,
            keyboard_scanning: false,
            mouse_reporting: false,
            scan_set: 2,
            mouse_buttons: 0,
            mouse_wheel: false,
            mouse_sample_rates: default_mouse_sample_rates(),
        }
    }
}

impl Ps2 {
    fn push(&mut self, value: u8, mouse: bool) {
        if self.out.len() < OUTPUT_LIMIT {
            self.out.push_back(Byte { value, mouse });
        }
    }

    fn reply(&mut self, value: u8) {
        self.push(value, false);
    }
    fn mouse_reply(&mut self, value: u8) {
        self.push(value, true);
    }

    pub fn irq_keyboard(&self) -> bool {
        self.command & 1 != 0 && self.out.front().is_some_and(|b| !b.mouse)
    }
    pub fn irq_mouse(&self) -> bool {
        self.command & 2 != 0 && self.out.front().is_some_and(|b| b.mouse)
    }

    pub fn io(&mut self, port: u16, value: u8, write: bool) -> u8 {
        if !write {
            return if port == 0x64 {
                0x14 | u8::from(!self.out.is_empty())
                    | if self.out.front().is_some_and(|b| b.mouse) {
                        0x20
                    } else {
                        0
                    }
            } else {
                self.out.pop_front().map_or(0, |b| b.value)
            };
        }
        if port == 0x64 {
            let pending = std::mem::take(&mut self.pending);
            match value {
                0x20 => self.reply(self.command),
                0x60 => self.pending = Pending::CommandByte,
                0xaa => self.reply(0x55),
                0xab | 0xa9 => self.reply(0),
                0xad => {
                    self.keyboard_disabled = true;
                    self.command |= 0x10;
                }
                0xae => {
                    self.keyboard_disabled = false;
                    self.command &= !0x10;
                }
                0xa7 => {
                    self.mouse_disabled = true;
                    self.command |= 0x20;
                }
                0xa8 => {
                    self.mouse_disabled = false;
                    self.command &= !0x20;
                }
                0xd0 => self.reply(self.output_port | 1),
                0xd1 => self.pending = Pending::OutputPort,
                0xd2 => self.pending = Pending::KeyboardLoop,
                0xd3 => self.pending = Pending::MouseLoop,
                0xd4 => {
                    // The guest prefixes each mouse byte, including command parameters.
                    self.pending = match pending {
                        Pending::MouseParameter(_) => pending,
                        _ => Pending::Mouse,
                    };
                }
                _ => {}
            }
            return 0;
        }
        match std::mem::take(&mut self.pending) {
            Pending::CommandByte => {
                self.command = value;
                self.keyboard_disabled = value & 0x10 != 0;
                self.mouse_disabled = value & 0x20 != 0;
            }
            Pending::OutputPort => self.output_port = value,
            Pending::KeyboardLoop => self.reply(value),
            Pending::MouseLoop => self.mouse_reply(value),
            Pending::Mouse => self.mouse_command(value),
            Pending::KeyboardParameter(cmd) => {
                match cmd {
                    0xf0 => {
                        if value == 0 {
                            self.reply(0xfa);
                            self.reply(self.scan_set.max(2));
                            return 0;
                        } else if (1..=3).contains(&value) {
                            self.scan_set = value;
                        }
                    }
                    0xed | 0xf3 => {}
                    _ => {}
                }
                self.reply(0xfa);
            }
            Pending::MouseParameter(cmd) => {
                if cmd == 0xf3 {
                    self.mouse_sample_rates.rotate_left(1);
                    self.mouse_sample_rates[2] = value;
                    self.mouse_wheel |= self.mouse_sample_rates == [200, 100, 80];
                }
                self.mouse_reply(0xfa);
            }
            Pending::None => self.keyboard_command(value),
        }
        0
    }

    fn keyboard_command(&mut self, value: u8) {
        match value {
            0xff => {
                self.reply(0xfa);
                self.reply(0xaa);
                self.keyboard_scanning = true;
                self.scan_set = 2;
            }
            0xf2 => {
                self.reply(0xfa);
                self.reply(0xab);
                self.reply(0x83);
            }
            0xf4 => {
                self.keyboard_scanning = true;
                self.reply(0xfa);
            }
            0xf5 => {
                self.keyboard_scanning = false;
                self.reply(0xfa);
            }
            0xf6 => {
                self.scan_set = 2;
                self.keyboard_scanning = true;
                self.reply(0xfa);
            }
            0xf0 | 0xed | 0xf3 => {
                self.pending = Pending::KeyboardParameter(value);
                self.reply(0xfa);
            }
            0xee => self.reply(0xee),
            _ => self.reply(0xfa),
        }
    }

    fn mouse_command(&mut self, value: u8) {
        match value {
            0xff => {
                self.mouse_reply(0xfa);
                self.mouse_reply(0xaa);
                self.mouse_reply(0);
                self.mouse_reporting = false;
                self.mouse_wheel = false;
                self.mouse_sample_rates = default_mouse_sample_rates();
            }
            0xf2 => {
                self.mouse_reply(0xfa);
                self.mouse_reply(if self.mouse_wheel { 3 } else { 0 });
            }
            0xf4 => {
                self.mouse_reporting = true;
                self.mouse_reply(0xfa);
            }
            0xf5 => {
                self.mouse_reporting = false;
                self.mouse_reply(0xfa);
            }
            0xf6 => {
                self.mouse_reporting = false;
                self.mouse_sample_rates = default_mouse_sample_rates();
                self.mouse_reply(0xfa);
            }
            0xf3 | 0xe8 => {
                self.pending = Pending::MouseParameter(value);
                self.mouse_reply(0xfa);
            }
            0xe6 | 0xe7 | 0xea | 0xf0 => self.mouse_reply(0xfa),
            0xe9 => {
                self.mouse_reply(0xfa);
                self.mouse_reply(u8::from(self.mouse_reporting) << 5);
                self.mouse_reply(2);
                self.mouse_reply(self.mouse_sample_rates[2]);
            }
            0xeb => {
                self.mouse_reply(0xfa);
                self.mouse_packet(0, 0, self.mouse_buttons, 0);
            }
            _ => self.mouse_reply(0xfa),
        }
    }

    pub fn key(&mut self, code: &str, down: bool) -> bool {
        let Some((set1, set2, extended)) = key_code(code) else {
            return false;
        };
        if self.keyboard_disabled || !self.keyboard_scanning {
            return true;
        }
        if extended {
            self.reply(0xe0);
        }
        if self.command & 0x40 != 0 || self.scan_set == 1 {
            self.reply(set1 | if down { 0 } else { 0x80 });
        } else {
            if !down {
                self.reply(0xf0);
            }
            self.reply(set2);
        }
        true
    }

    fn mouse_packet(&mut self, dx: i16, dy: i16, buttons: u8, steps: i8) {
        if self.out.len() + 3 + usize::from(self.mouse_wheel) > OUTPUT_LIMIT {
            return;
        }
        let x = dx.clamp(-255, 255);
        let y = (-dy).clamp(-255, 255);
        self.mouse_reply(8 | (buttons & 7) | (u8::from(x < 0) << 4) | (u8::from(y < 0) << 5));
        self.mouse_reply(x as u8);
        self.mouse_reply(y as u8);
        if self.mouse_wheel {
            self.mouse_reply(steps as u8);
        }
    }

    pub fn mouse(&mut self, dx: i16, dy: i16, buttons: u8) {
        let changed = self.mouse_buttons != buttons & 7;
        self.mouse_buttons = buttons & 7;
        if self.mouse_disabled || !self.mouse_reporting {
            return;
        }
        if dx == 0 && dy == 0 && !changed {
            return;
        }
        self.mouse_packet(dx, dy, buttons, 0);
    }

    pub fn wheel(&mut self, steps: i8) {
        if self.mouse_wheel && self.mouse_reporting && !self.mouse_disabled && steps != 0 {
            self.mouse_packet(0, 0, self.mouse_buttons, steps);
        }
    }
}

fn key_code(code: &str) -> Option<(u8, u8, bool)> {
    Some(match code {
        "Escape" => (0x01, 0x76, false),
        "Digit1" => (0x02, 0x16, false),
        "Digit2" => (0x03, 0x1e, false),
        "Digit3" => (0x04, 0x26, false),
        "Digit4" => (0x05, 0x25, false),
        "Digit5" => (0x06, 0x2e, false),
        "Digit6" => (0x07, 0x36, false),
        "Digit7" => (0x08, 0x3d, false),
        "Digit8" => (0x09, 0x3e, false),
        "Digit9" => (0x0a, 0x46, false),
        "Digit0" => (0x0b, 0x45, false),
        "Minus" => (0x0c, 0x4e, false),
        "Equal" => (0x0d, 0x55, false),
        "Backspace" => (0x0e, 0x66, false),
        "Tab" => (0x0f, 0x0d, false),
        "KeyQ" => (0x10, 0x15, false),
        "KeyW" => (0x11, 0x1d, false),
        "KeyE" => (0x12, 0x24, false),
        "KeyR" => (0x13, 0x2d, false),
        "KeyT" => (0x14, 0x2c, false),
        "KeyY" => (0x15, 0x35, false),
        "KeyU" => (0x16, 0x3c, false),
        "KeyI" => (0x17, 0x43, false),
        "KeyO" => (0x18, 0x44, false),
        "KeyP" => (0x19, 0x4d, false),
        "BracketLeft" => (0x1a, 0x54, false),
        "BracketRight" => (0x1b, 0x5b, false),
        "Enter" => (0x1c, 0x5a, false),
        "ControlLeft" => (0x1d, 0x14, false),
        "KeyA" => (0x1e, 0x1c, false),
        "KeyS" => (0x1f, 0x1b, false),
        "KeyD" => (0x20, 0x23, false),
        "KeyF" => (0x21, 0x2b, false),
        "KeyG" => (0x22, 0x34, false),
        "KeyH" => (0x23, 0x33, false),
        "KeyJ" => (0x24, 0x3b, false),
        "KeyK" => (0x25, 0x42, false),
        "KeyL" => (0x26, 0x4b, false),
        "Semicolon" => (0x27, 0x4c, false),
        "Quote" => (0x28, 0x52, false),
        "Backquote" => (0x29, 0x0e, false),
        "ShiftLeft" => (0x2a, 0x12, false),
        "Backslash" => (0x2b, 0x5d, false),
        "KeyZ" => (0x2c, 0x1a, false),
        "KeyX" => (0x2d, 0x22, false),
        "KeyC" => (0x2e, 0x21, false),
        "KeyV" => (0x2f, 0x2a, false),
        "KeyB" => (0x30, 0x32, false),
        "KeyN" => (0x31, 0x31, false),
        "KeyM" => (0x32, 0x3a, false),
        "Comma" => (0x33, 0x41, false),
        "Period" => (0x34, 0x49, false),
        "Slash" => (0x35, 0x4a, false),
        "ShiftRight" => (0x36, 0x59, false),
        "AltLeft" => (0x38, 0x11, false),
        "Space" => (0x39, 0x29, false),
        "CapsLock" => (0x3a, 0x58, false),
        "F1" => (0x3b, 0x05, false),
        "F2" => (0x3c, 0x06, false),
        "F3" => (0x3d, 0x04, false),
        "F4" => (0x3e, 0x0c, false),
        "F5" => (0x3f, 0x03, false),
        "F6" => (0x40, 0x0b, false),
        "F7" => (0x41, 0x83, false),
        "F8" => (0x42, 0x0a, false),
        "F9" => (0x43, 0x01, false),
        "F10" => (0x44, 0x09, false),
        "F11" => (0x57, 0x78, false),
        "F12" => (0x58, 0x07, false),
        "NumLock" => (0x45, 0x77, false),
        "ScrollLock" => (0x46, 0x7e, false),
        "ControlRight" => (0x1d, 0x14, true),
        "AltRight" => (0x38, 0x11, true),
        "ArrowUp" => (0x48, 0x75, true),
        "ArrowDown" => (0x50, 0x72, true),
        "ArrowLeft" => (0x4b, 0x6b, true),
        "ArrowRight" => (0x4d, 0x74, true),
        "Insert" => (0x52, 0x70, true),
        "Delete" => (0x53, 0x71, true),
        "Home" => (0x47, 0x6c, true),
        "End" => (0x4f, 0x69, true),
        "PageUp" => (0x49, 0x7d, true),
        "PageDown" => (0x51, 0x7a, true),
        "NumpadEnter" => (0x1c, 0x5a, true),
        "MetaLeft" => (0x5b, 0x1f, true),
        "MetaRight" => (0x5c, 0x27, true),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_and_mouse_packets() {
        let mut ps2 = Ps2::default();
        ps2.io(0x64, 0x60, true);
        ps2.io(0x60, 0x47, true);
        ps2.io(0x60, 0xf4, true);
        assert_eq!(ps2.io(0x60, 0, false), 0xfa);
        assert!(ps2.key("KeyA", true));
        assert!(ps2.irq_keyboard());
        assert_eq!(ps2.io(0x60, 0, false), 0x1e);
        ps2.io(0x64, 0xd4, true);
        ps2.io(0x60, 0xf4, true);
        assert_eq!(ps2.io(0x60, 0, false), 0xfa);
        ps2.mouse(10, -4, 1);
        assert!(ps2.irq_mouse());
        assert_eq!(ps2.io(0x60, 0, false), 9);
        assert_eq!(ps2.io(0x60, 0, false), 10);
        assert_eq!(ps2.io(0x60, 0, false), 4);
    }

    #[test]
    fn intellimouse_negotiates_and_reports_signed_wheel_steps() {
        fn mouse_byte(ps2: &mut Ps2, byte: u8) {
            ps2.io(0x64, 0xd4, true);
            ps2.io(0x60, byte, true);
            assert_eq!(ps2.io(0x60, 0, false), 0xfa);
        }

        let mut ps2 = Ps2::default();
        mouse_byte(&mut ps2, 0xf2);
        assert_eq!(ps2.io(0x60, 0, false), 0);
        mouse_byte(&mut ps2, 0xf4);
        ps2.wheel(1);
        assert!(ps2.out.is_empty());

        mouse_byte(&mut ps2, 0xf5);
        for rate in [200, 100, 80] {
            mouse_byte(&mut ps2, 0xf3);
            mouse_byte(&mut ps2, rate);
        }
        mouse_byte(&mut ps2, 0xf2);
        assert_eq!(ps2.io(0x60, 0, false), 3);
        mouse_byte(&mut ps2, 0xf6);
        mouse_byte(&mut ps2, 0xf4);
        ps2.io(0x64, 0x60, true);
        ps2.io(0x60, 2, true);

        ps2.mouse(10, -4, 1);
        ps2.wheel(-1);
        ps2.wheel(3);
        assert!(ps2.irq_mouse());
        let state = serde_json::to_vec(&ps2).unwrap();
        let mut restored: Ps2 = serde_json::from_slice(&state).unwrap();
        restored.wheel(2);
        let packets: Vec<_> = (0..16).map(|_| restored.io(0x60, 0, false)).collect();
        assert_eq!(
            packets,
            [9, 10, 4, 0, 9, 0, 0, 0xff, 9, 0, 0, 3, 9, 0, 0, 2]
        );
        assert!(restored.out.is_empty());
        mouse_byte(&mut restored, 0xff);
        assert_eq!(restored.io(0x60, 0, false), 0xaa);
        assert_eq!(restored.io(0x60, 0, false), 0);
    }

    #[test]
    fn earlier_snapshots_restore_with_three_byte_mouse_packets() {
        let mut data = serde_json::to_value(Ps2::default()).unwrap();
        let fields = data.as_object_mut().unwrap();
        fields.remove("mouse_wheel");
        fields.remove("mouse_sample_rates");
        let mut ps2: Ps2 = serde_json::from_value(data).unwrap();
        ps2.mouse_reporting = true;
        ps2.mouse(4, 0, 0);
        ps2.wheel(1);
        let bytes: Vec<_> = ps2.out.iter().map(|byte| byte.value).collect();
        assert_eq!(bytes, [8, 4, 0]);
        assert_eq!(ps2.mouse_sample_rates[2], 100);
    }

    #[test]
    fn controller_reports_aux_and_keyboard_disable_state() {
        let mut ps2 = Ps2::default();
        ps2.io(0x64, 0xd0, true);
        assert_eq!(ps2.io(0x60, 0, false) & 0x11, 0x11);
        ps2.io(0x64, 0xa7, true);
        ps2.io(0x64, 0xad, true);
        ps2.io(0x64, 0x20, true);
        assert_eq!(ps2.io(0x60, 0, false) & 0x30, 0x30);
        ps2.io(0x64, 0xa8, true);
        ps2.io(0x64, 0xae, true);
        ps2.io(0x64, 0x20, true);
        assert_eq!(ps2.io(0x60, 0, false) & 0x30, 0);
        assert_eq!(ps2.io(0x64, 0, false) & 0x10, 0x10);
        ps2.io(0x64, 0xd3, true);
        ps2.io(0x60, 0x5a, true);
        assert_eq!(ps2.io(0x64, 0, false) & 0x21, 0x21);
        assert_eq!(ps2.io(0x60, 0, false), 0x5a);
    }
}
