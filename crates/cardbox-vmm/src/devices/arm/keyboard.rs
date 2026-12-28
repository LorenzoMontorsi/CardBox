//! USB HID keyboard with the boot protocol, fed with the PC scan codes (set
//! 1) that the windows of CardBox send.

use crate::devices::usb::{ControlHandler, ControlPipe, PID_IN, Setup, UsbDevice, UsbResult};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const DEVICE: [u8; 18] = [
    18, 1, 0x10, 0x01, // USB 1.1
    0, 0, 0, // class per interface
    8, // max packet size on endpoint 0
    0x27, 0x06, 0x02, 0x00, 0x00, 0x01, // vendor, product, release
    1, 2, 3, // manufacturer, product, serial number strings
    1, // configurations
];

/// The report of the boot protocol: modifiers, a reserved byte, six keys.
const REPORT: [u8; 63] = [
    0x05, 0x01, 0x09, 0x06, 0xA1, 0x01, // keyboard
    0x05, 0x07, 0x19, 0xE0, 0x29, 0xE7, 0x15, 0x00, 0x25, 0x01, // modifiers
    0x75, 0x01, 0x95, 0x08, 0x81, 0x02, //
    0x95, 0x01, 0x75, 0x08, 0x81, 0x01, // reserved
    0x95, 0x05, 0x75, 0x01, 0x05, 0x08, 0x19, 0x01, 0x29, 0x05, 0x91, 0x02, // LEDs
    0x95, 0x01, 0x75, 0x03, 0x91, 0x01, //
    0x95, 0x06, 0x75, 0x08, 0x15, 0x00, 0x25, 0x7F, 0x05, 0x07, 0x19, 0x00, // keys
    0x29, 0x7F, 0x81, 0x00, 0xC0,
];

const CONFIGURATION: [u8; 34] = [
    9,
    2,
    34,
    0,
    1,
    1,
    0,
    0xA0,
    50, // one interface, remote wakeup
    9,
    4,
    0,
    0,
    1,
    3,
    1,
    1,
    0, // HID, boot protocol, keyboard
    9,
    0x21,
    0x11,
    0x01,
    0,
    1,
    0x22,
    REPORT.len() as u8,
    0, //
    7,
    5,
    0x81,
    3,
    8,
    0,
    10, // endpoint 1 IN, interrupt, 8 bytes, 10 ms
];

/// HID usages of the scan codes 0x00 to 0x58.
#[rustfmt::skip]
const USAGES: [u8; 0x59] = [
    0, 0x29, 0x1E, 0x1F, 0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x2D, 0x2E, 0x2A, 0x2B,
    0x14, 0x1A, 0x08, 0x15, 0x17, 0x1C, 0x18, 0x0C, 0x12, 0x13, 0x2F, 0x30, 0x28, 0xE0, 0x04, 0x16,
    0x07, 0x09, 0x0A, 0x0B, 0x0D, 0x0E, 0x0F, 0x33, 0x34, 0x35, 0xE1, 0x31, 0x1D, 0x1B, 0x06, 0x19,
    0x05, 0x11, 0x10, 0x36, 0x37, 0x38, 0xE5, 0x55, 0xE2, 0x2C, 0x39, 0x3A, 0x3B, 0x3C, 0x3D, 0x3E,
    0x3F, 0x40, 0x41, 0x42, 0x43, 0x53, 0x47, 0x5F, 0x60, 0x61, 0x56, 0x5C, 0x5D, 0x5E, 0x57, 0x59,
    0x5A, 0x5B, 0x62, 0x63, 0, 0, 0x64, 0x44, 0x45,
];

/// Those of the scan codes after 0xE0.
fn extended_usage(code: u8) -> u8 {
    match code {
        0x1C => 0x58, // keypad enter
        0x1D => 0xE4,
        0x35 => 0x54,
        0x37 => 0x46, // print screen
        0x38 => 0xE6,
        0x47 => 0x4A,
        0x48 => 0x52,
        0x49 => 0x4B,
        0x4B => 0x50,
        0x4D => 0x4F,
        0x4F => 0x4D,
        0x50 => 0x51,
        0x51 => 0x4E,
        0x52 => 0x49,
        0x53 => 0x4C,
        0x5B => 0xE3,
        0x5C => 0xE7,
        0x5D => 0x65,
        _ => 0,
    }
}

type Report = [u8; 8];
/// Reports waiting for the guest; a guest that reads none misses keys.
const MAX_WAITING: usize = 256;

#[derive(Default)]
struct Keys {
    extended: bool,
    now: Report,
    waiting: VecDeque<Report>,
}

impl Keys {
    fn scancode(&mut self, code: u8) {
        if code == 0xE0 {
            self.extended = true;
            return;
        }
        let (key, released) = (code & 0x7F, code & 0x80 != 0);
        let usage = if std::mem::take(&mut self.extended) {
            extended_usage(key)
        } else {
            USAGES.get(key as usize).copied().unwrap_or(0)
        };
        let mut next = self.now;
        match usage {
            0 => return,
            0xE0..=0xE7 => {
                let bit = 1 << (usage & 7);
                next[0] = if released {
                    next[0] & !bit
                } else {
                    next[0] | bit
                };
            }
            _ => {
                let held = next[2..].iter().position(|&k| k == usage);
                match (held, released) {
                    (Some(at), true) => {
                        next.copy_within(at + 3.., at + 2);
                        next[7] = 0;
                    }
                    (None, false) => match next[2..].iter().position(|&k| k == 0) {
                        Some(at) => next[at + 2] = usage,
                        None => return, // six keys held already
                    },
                    _ => return,
                }
            }
        }
        if next != self.now && self.waiting.len() < MAX_WAITING {
            self.now = next;
            self.waiting.push_back(next);
        }
    }
}

#[derive(Clone, Default)]
pub struct KeyboardHandle(Arc<Mutex<Keys>>);

impl KeyboardHandle {
    pub fn push_scancodes(&self, codes: &[u8]) {
        let mut keys = self.0.lock().unwrap();
        codes.iter().for_each(|&c| keys.scancode(c));
    }
}

struct Hid {
    keys: KeyboardHandle,
    idle: u8,
    protocol: u8,
}

fn string(index: u8) -> Option<Vec<u8>> {
    let text = match index {
        0 => return Some(vec![4, 3, 0x09, 0x04]), // English (US)
        1 => "CardBox",
        2 => "USB Keyboard",
        3 => "1",
        _ => return None,
    };
    let mut v = vec![2 + 2 * text.len() as u8, 3];
    v.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
    Some(v)
}

impl ControlHandler for Hid {
    fn control(&mut self, setup: &Setup, _data: &[u8], _configuration: u8) -> Option<Vec<u8>> {
        let (kind, index) = ((setup.value >> 8) as u8, setup.value as u8);
        match (setup.request_type, setup.request) {
            (0x80, 6) => match kind {
                1 => Some(DEVICE.to_vec()),
                2 => Some(CONFIGURATION.to_vec()),
                3 => string(index),
                _ => None,
            },
            (0x81, 6) => match kind {
                0x21 => Some(CONFIGURATION[18..27].to_vec()),
                0x22 => Some(REPORT.to_vec()),
                _ => None,
            },
            (0xA1, 0x01) => Some(self.keys.0.lock().unwrap().now.to_vec()), // GET_REPORT
            (0xA1, 0x02) => Some(vec![self.idle]),
            (0xA1, 0x03) => Some(vec![self.protocol]),
            (0x21, 0x0A) => {
                self.idle = kind;
                Some(Vec::new())
            }
            (0x21, 0x0B) => {
                self.protocol = index;
                Some(Vec::new())
            }
            (0x21, 0x09) => Some(Vec::new()), // SET_REPORT: the LEDs
            _ => None,
        }
    }
}

pub struct Keyboard {
    ctl: ControlPipe,
    hid: Hid,
}

impl Keyboard {
    pub fn new(keys: KeyboardHandle) -> Self {
        Keyboard {
            ctl: ControlPipe::default(),
            hid: Hid {
                keys,
                idle: 0,
                protocol: 1,
            },
        }
    }
}

impl UsbDevice for Keyboard {
    fn reset(&mut self) {
        self.ctl.reset();
        self.hid.keys.0.lock().unwrap().waiting.clear();
    }

    fn address(&self) -> u8 {
        self.ctl.address()
    }

    fn wakes(&self) -> bool {
        !self.hid.keys.0.lock().unwrap().waiting.is_empty()
    }

    fn transfer(&mut self, pid: u8, ep: u8, data: &mut [u8]) -> UsbResult {
        match ep {
            0 => self.ctl.transfer(pid, data, &mut self.hid),
            1 if pid == PID_IN && self.ctl.configuration() != 0 => {
                match self.hid.keys.0.lock().unwrap().waiting.pop_front() {
                    Some(report) => {
                        let n = data.len().min(report.len());
                        data[..n].copy_from_slice(&report[..n]);
                        UsbResult::Ok(n)
                    }
                    None => UsbResult::Nak,
                }
            }
            _ => UsbResult::Stall,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::keymap::type_text;

    #[test]
    fn scan_codes_become_reports() {
        let keys = KeyboardHandle::default();
        for stroke in type_text("A{left}").unwrap() {
            keys.push_scancodes(&stroke);
        }
        let k = keys.0.lock().unwrap();
        let seen: Vec<_> = k.waiting.iter().map(|r| (r[0], r[2])).collect();
        assert_eq!(seen, [(2, 0), (2, 4), (2, 0), (0, 0), (0, 0x50), (0, 0)]);
    }

    #[test]
    fn keys_released_in_any_order() {
        let keys = KeyboardHandle::default();
        keys.push_scancodes(&[0x1E, 0x30, 0x2E, 0x1E, 0x9E]);
        let k = keys.0.lock().unwrap();
        assert_eq!(k.now, [0, 0, 5, 6, 0, 0, 0, 0]);
        assert_eq!(k.waiting.len(), 4, "a repeated key changes nothing");
    }
}
