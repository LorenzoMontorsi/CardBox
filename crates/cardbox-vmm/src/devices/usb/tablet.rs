//! USB HID tablet: an absolute pointing device (coordinates 0-0x7FFF on
//! both axes, three buttons and a wheel) that every OS with a generic USB
//! HID driver understands, so the host pointer maps 1:1 onto the guest
//! screen without capturing it.

use super::{ControlHandler, ControlPipe, PID_IN, Setup, UsbDevice, UsbResult};
use std::sync::{Arc, Mutex};

const DEVICE: [u8; 18] = [
    18, 1, // device descriptor
    0x10, 0x01, // USB 1.1
    0, 0, 0, // class per interface
    8, // max packet size on endpoint 0
    0x27, 0x06, // vendor 0x0627 (as QEMU's tablet)
    0x01, 0x00, // product
    0x00, 0x01, // device release 1.00
    1, 2, 3, // manufacturer, product, serial number strings
    1, // configurations
];

const REPORT: [u8; 74] = [
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x02, // Usage (Mouse)
    0xA1, 0x01, // Collection (Application)
    0x09, 0x01, //   Usage (Pointer)
    0xA1, 0x00, //   Collection (Physical)
    0x05, 0x09, //     Usage Page (Button)
    0x19, 0x01, //     Usage Minimum (1)
    0x29, 0x03, //     Usage Maximum (3)
    0x15, 0x00, //     Logical Minimum (0)
    0x25, 0x01, //     Logical Maximum (1)
    0x95, 0x03, //     Report Count (3)
    0x75, 0x01, //     Report Size (1)
    0x81, 0x02, //     Input (Data, Variable, Absolute)
    0x95, 0x01, //     Report Count (1)
    0x75, 0x05, //     Report Size (5)
    0x81, 0x01, //     Input (Constant)
    0x05, 0x01, //     Usage Page (Generic Desktop)
    0x09, 0x30, //     Usage (X)
    0x09, 0x31, //     Usage (Y)
    0x15, 0x00, //     Logical Minimum (0)
    0x26, 0xFF, 0x7F, // Logical Maximum (0x7FFF)
    0x35, 0x00, //     Physical Minimum (0)
    0x46, 0xFF, 0x7F, // Physical Maximum (0x7FFF)
    0x75, 0x10, //     Report Size (16)
    0x95, 0x02, //     Report Count (2)
    0x81, 0x02, //     Input (Data, Variable, Absolute)
    0x05, 0x01, //     Usage Page (Generic Desktop)
    0x09, 0x38, //     Usage (Wheel)
    0x15, 0x81, //     Logical Minimum (-127)
    0x25, 0x7F, //     Logical Maximum (127)
    0x35, 0x00, //     Physical Minimum (same as logical)
    0x45, 0x00, //     Physical Maximum (same as logical)
    0x75, 0x08, //     Report Size (8)
    0x95, 0x01, //     Report Count (1)
    0x81, 0x06, //     Input (Data, Variable, Relative)
    0xC0, //   End Collection
    0xC0, // End Collection
];

fn configuration() -> Vec<u8> {
    let mut c = vec![
        9,
        2,
        34,
        0, // configuration, total length
        1,
        1,
        0,    // 1 interface, value 1, no string
        0xA0, // bus powered, remote wakeup
        50,   // 100 mA
        9,
        4,
        0,
        0,
        1, // interface 0, 1 endpoint
        3,
        0,
        0,
        0, // HID, no boot protocol
        9,
        0x21,
        0x01,
        0x01,
        0,
        1, // HID 1.01, 1 descriptor
        0x22,
        REPORT.len() as u8,
        0, // report descriptor
        7,
        5,
        0x81,
        3,
        8,
        0,  // endpoint 1 IN, interrupt, 8 bytes
        10, // every 10 ms
    ];
    c[2] = c.len() as u8;
    c
}

fn string(index: u8) -> Option<Vec<u8>> {
    let s = match index {
        0 => return Some(vec![4, 3, 0x09, 0x04]), // English (US)
        1 => "CardBox",
        2 => "USB Tablet",
        3 => "1",
        _ => return None,
    };
    let mut v = vec![0, 3];
    v.extend(s.encode_utf16().flat_map(u16::to_le_bytes));
    v[0] = v.len() as u8;
    Some(v)
}

#[derive(Default)]
struct Input {
    /// States with other buttons that the guest has not read yet.
    missed: std::collections::VecDeque<(u16, u16, u8)>,
    x: u16,
    y: u16,
    buttons: u8,
    wheel: i32,
    changed: bool,
    configured: bool,
}

/// Feeds host pointer events to the tablet.
#[derive(Clone, Default)]
pub struct TabletHandle(Arc<Mutex<Input>>);

impl TabletHandle {
    /// Pointer at (`x`, `y`) in 0..=0x7FFF, `buttons` held (bit 0 left,
    /// 1 right, 2 middle), `wheel` clicks (positive = away from the user).
    pub fn update(&self, x: u16, y: u16, buttons: u8, wheel: i32) {
        let mut i = self.0.lock().unwrap();
        let (x, y) = (x.min(0x7FFF), y.min(0x7FFF));
        if (x, y, buttons) != (i.x, i.y, i.buttons) || wheel != 0 {
            // A guest that takes its time, to wake the device up for one,
            // must not miss a click.
            if i.changed && buttons != i.buttons && i.missed.len() < 32 {
                let state = (i.x, i.y, i.buttons);
                i.missed.push_back(state);
            }
            (i.x, i.y, i.buttons) = (x, y, buttons);
            i.wheel = (i.wheel + wheel).clamp(-127, 127);
            i.changed = true;
        }
    }

    /// Whether the guest has configured the device (it has a driver).
    pub fn active(&self) -> bool {
        self.0.lock().unwrap().configured
    }
}

struct Hid {
    input: TabletHandle,
    idle: u8,
    protocol: u8,
}

impl Hid {
    fn report(&self, i: &mut Input) -> Vec<u8> {
        let (x, y, buttons, wheel) = match i.missed.pop_front() {
            Some((x, y, buttons)) => (x, y, buttons, 0),
            None => {
                i.changed = false;
                (
                    i.x,
                    i.y,
                    i.buttons,
                    std::mem::take(&mut i.wheel) as i8 as u8,
                )
            }
        };
        let [xl, xh] = x.to_le_bytes();
        let [yl, yh] = y.to_le_bytes();
        vec![buttons & 7, xl, xh, yl, yh, wheel]
    }
}

impl ControlHandler for Hid {
    fn control(&mut self, setup: &Setup, _data: &[u8], _configuration: u8) -> Option<Vec<u8>> {
        let (kind, index) = ((setup.value >> 8) as u8, setup.value as u8);
        match (setup.request_type, setup.request) {
            (0x80, 6) => match kind {
                1 => Some(DEVICE.to_vec()),
                2 => Some(configuration()),
                3 => string(index),
                _ => None,
            },
            // Interface descriptors: HID and report.
            (0x81, 6) => match kind {
                0x21 => Some(configuration()[18..27].to_vec()),
                0x22 => Some(REPORT.to_vec()),
                _ => None,
            },
            (0xA1, 0x01) => Some(self.report(&mut self.input.0.lock().unwrap())), // GET_REPORT
            (0xA1, 0x02) => Some(vec![self.idle]),                                // GET_IDLE
            (0xA1, 0x03) => Some(vec![self.protocol]),                            // GET_PROTOCOL
            (0x21, 0x0A) => {
                self.idle = (setup.value >> 8) as u8; // SET_IDLE
                Some(Vec::new())
            }
            (0x21, 0x0B) => {
                self.protocol = setup.value as u8; // SET_PROTOCOL
                Some(Vec::new())
            }
            (0x21, 0x09) => Some(Vec::new()), // SET_REPORT: nothing to set
            _ => None,
        }
    }
}

pub struct Tablet {
    ctl: ControlPipe,
    hid: Hid,
}

impl Tablet {
    pub fn new(input: TabletHandle) -> Self {
        Tablet {
            ctl: ControlPipe::default(),
            hid: Hid {
                input,
                idle: 0,
                protocol: 1,
            },
        }
    }
}

impl UsbDevice for Tablet {
    fn save(&self, w: &mut crate::state::StateWriter) {
        w.put(&self.ctl);
        w.put(&(self.hid.idle, self.hid.protocol));
        let i = self.hid.input.0.lock().unwrap();
        crate::save_fields!(w, i; x, y, buttons, configured);
    }

    fn load(&mut self, r: &mut crate::state::StateReader) -> crate::Result<()> {
        self.ctl = r.get()?;
        // Only matters while suspended, and then it was allowed.
        self.ctl.remote_wakeup = true;
        (self.hid.idle, self.hid.protocol) = r.get()?;
        let mut i = self.hid.input.0.lock().unwrap();
        crate::load_fields!(r, i; x, y, buttons, configured);
        i.changed = true;
        Ok(())
    }

    fn reset(&mut self) {
        self.ctl.reset();
        self.hid.input.0.lock().unwrap().configured = false;
    }

    fn address(&self) -> u8 {
        self.ctl.address()
    }

    fn wakes(&self) -> bool {
        self.ctl.remote_wakeup && self.hid.input.0.lock().unwrap().changed
    }

    fn transfer(&mut self, pid: u8, ep: u8, data: &mut [u8]) -> UsbResult {
        match ep {
            0 => {
                let r = self.ctl.transfer(pid, data, &mut self.hid);
                self.hid.input.0.lock().unwrap().configured = self.ctl.configuration() != 0;
                r
            }
            1 if pid == PID_IN && self.ctl.configuration() != 0 => {
                let mut i = self.hid.input.0.lock().unwrap();
                if !i.changed {
                    return UsbResult::Nak;
                }
                let r = self.hid.report(&mut i);
                let n = r.len().min(data.len());
                data[..n].copy_from_slice(&r[..n]);
                UsbResult::Ok(n)
            }
            _ => UsbResult::Stall,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{PID_OUT, PID_SETUP};
    use super::*;

    fn setup(t: &mut Tablet, b: [u8; 8]) -> UsbResult {
        let mut b = b;
        t.transfer(PID_SETUP, 0, &mut b)
    }

    #[test]
    fn a_click_is_not_missed() {
        let input = TabletHandle::default();
        let hid = Hid {
            input: input.clone(),
            idle: 0,
            protocol: 1,
        };
        // All before the guest looks.
        for (x, buttons) in [(10, 0), (20, 0), (20, 1), (30, 1), (30, 0)] {
            input.update(x, 5, buttons, 0);
        }
        let mut i = input.0.lock().unwrap();
        let mut got = Vec::new();
        while i.changed {
            let r = hid.report(&mut i);
            got.push((r[1], r[0]));
        }
        assert_eq!(got, [(20, 0), (30, 1), (30, 0)]);
    }

    #[test]
    fn enumerate_and_report() {
        let input = TabletHandle::default();
        let mut t = Tablet::new(input.clone());
        // GET_DESCRIPTOR(device), 64 bytes asked, read in 8-byte packets.
        assert_eq!(
            setup(&mut t, [0x80, 6, 0, 1, 0, 0, 64, 0]),
            UsbResult::Ok(8)
        );
        let mut desc = Vec::new();
        loop {
            let mut p = [0u8; 8];
            let UsbResult::Ok(n) = t.transfer(PID_IN, 0, &mut p) else {
                panic!()
            };
            desc.extend_from_slice(&p[..n]);
            if n < 8 {
                break;
            }
        }
        assert_eq!(desc, DEVICE);
        assert_eq!(t.transfer(PID_OUT, 0, &mut []), UsbResult::Ok(0));
        // SET_ADDRESS 5: applies after the status stage.
        setup(&mut t, [0, 5, 5, 0, 0, 0, 0, 0]);
        assert_eq!(t.address(), 0);
        assert_eq!(t.transfer(PID_IN, 0, &mut []), UsbResult::Ok(0));
        assert_eq!(t.address(), 5);
        // Not configured: the interrupt endpoint stalls.
        assert_eq!(t.transfer(PID_IN, 1, &mut [0; 8]), UsbResult::Stall);
        setup(&mut t, [0, 9, 1, 0, 0, 0, 0, 0]);
        t.transfer(PID_IN, 0, &mut []);
        assert!(input.active());
        assert_eq!(t.transfer(PID_IN, 1, &mut [0; 8]), UsbResult::Nak);
        input.update(0x4000, 0x1234, 1, -1);
        let mut p = [0u8; 8];
        assert_eq!(t.transfer(PID_IN, 1, &mut p), UsbResult::Ok(6));
        assert_eq!(&p[..6], &[1, 0x00, 0x40, 0x34, 0x12, 0xFF]);
        assert_eq!(t.transfer(PID_IN, 1, &mut p), UsbResult::Nak);
        // Unknown request: stall until the next SETUP.
        setup(&mut t, [0x80, 6, 0, 9, 0, 0, 8, 0]);
        assert_eq!(t.transfer(PID_IN, 0, &mut p), UsbResult::Stall);
        assert_eq!(
            setup(&mut t, [0x81, 6, 0, 0x22, 0, 0, 74, 0]),
            UsbResult::Ok(8)
        );
        assert_eq!(t.transfer(PID_IN, 0, &mut p), UsbResult::Ok(8));
        assert_eq!(p[..2], [0x05, 0x01]);
        assert_eq!(configuration().len(), 34);
    }
}
