//! A network card on USB that speaks RNDIS, the protocol Windows 10 and 11
//! have a driver for (Linux too). Requests and answers go through endpoint 0,
//! frames through a pair of bulk endpoints, each with a header.

use crate::devices::usb::{
    ControlHandler, ControlPipe, PID_IN, PID_OUT, Setup, UsbDevice, UsbResult,
};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak};

/// Frames waiting for the guest.
const MAX_WAITING: usize = 512;
const PACKET: usize = 512;
const HEADER: usize = 44;
/// The longest message from the guest, and what it may send at once.
const MAX_MESSAGE: usize = 16 << 10;

const DEVICE: [u8; 18] = [
    18, 1, // device descriptor
    0x00, 0x02, // USB 2.0
    0xEF, 4, 1,  // RNDIS over Ethernet
    64, // max packet size on endpoint 0
    0xF4, 0x46, // vendor 0x46F4 (as QEMU's drive); QEMU's network card has an
    0x02, 0x00, // identifier that Linux gives to another driver
    0x00, 0x01, // device release 1.00
    1, 2, 3, // manufacturer, product, serial number strings
    1, // configurations
];

const CONFIGURATION: [u8; 48] = [
    9, 2, 48, 0, 2, 1, 0, 0xC0, 0, // configuration, 2 interfaces, self powered
    9, 4, 0, 0, 1, 0xE0, 1, 3, 0, // control: RNDIS
    7, 5, 0x81, 3, 8, 0, 9, // endpoint 1 IN, interrupt, every 32 ms
    9, 4, 1, 0, 2, 0x0A, 0, 0, 0, // data
    7, 5, 0x82, 2, 0, 2, 0, // endpoint 2 IN, bulk, 512 bytes
    7, 5, 0x03, 2, 0, 2, 0, // endpoint 3 OUT, the same
];

const QUALIFIER: [u8; 10] = [10, 6, 0, 2, 0xEF, 4, 1, 64, 1, 0];

/// Microsoft's descriptors, for Windows to choose the driver: a string that
/// tells the request to use, and what that request returns.
const OS_REQUEST: u8 = 0x20;
const OS_STRING: [u8; 18] = [
    18, 3, b'M', 0, b'S', 0, b'F', 0, b'T', 0, b'1', 0, b'0', 0, b'0', 0, OS_REQUEST, 0,
];
const COMPATIBLE: [u8; 40] = [
    40, 0, 0, 0, 0, 1, 4, 0, 1, 0, 0, 0, 0, 0, 0, 0, // version 1.0, one section
    0, 1, // interface 0
    b'R', b'N', b'D', b'I', b'S', 0, 0, 0, b'5', b'1', b'6', b'2', b'0', b'0', b'1', 0, //
    0, 0, 0, 0, 0, 0,
];

const SUCCESS: u32 = 0;
const NOT_SUPPORTED: u32 = 0xC000_00BB;

fn string(index: u8, mac: &[u8; 6]) -> Option<Vec<u8>> {
    let text = match index {
        0 => return Some(vec![4, 3, 0x09, 0x04]), // English (US)
        0xEE => return Some(OS_STRING.to_vec()),
        1 => "CardBox".into(),
        2 => "USB Ethernet".into(),
        3 => mac.iter().map(|b| format!("{b:02X}")).collect::<String>(),
        _ => return None,
    };
    let mut v = vec![0, 3];
    v.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
    v[0] = v.len() as u8;
    Some(v)
}

fn words(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn word(data: &[u8], at: usize) -> u32 {
    data.get(at..)
        .and_then(|d| d.first_chunk())
        .map_or(0, |b| u32::from_le_bytes(*b))
}

struct Rndis {
    mac: [u8; 6],
    /// Kinds of frames the guest wants; 0 before it starts.
    filter: u32,
    answers: VecDeque<Vec<u8>>,
    /// Answers the guest has not been told of.
    announce: usize,
    sent: u32,
    received: u32,
}

impl Rndis {
    fn answer(&mut self, kind: u32, request: u32, rest: &[u32], data: &[u8]) {
        let length = 12 + 4 * rest.len() + data.len();
        let mut m = words(&[kind | 1 << 31, length as u32, request]);
        m.extend(words(rest));
        m.extend(data);
        self.answers.push_back(m);
        self.announce += 1;
    }

    fn message(&mut self, m: &[u8]) {
        let (kind, request) = (word(m, 0), word(m, 8));
        match kind {
            // Initialize: version 1.0, Ethernet, one frame per transfer.
            2 => {
                let max = MAX_MESSAGE as u32;
                let rest = [SUCCESS, 1, 0, 1, 0, 1, max, 0, 0, 0];
                self.answer(kind, request, &rest, &[]);
            }
            3 => self.reset(),
            // Query.
            4 => match self.query(word(m, 12)) {
                Some(data) => {
                    let rest = [SUCCESS, data.len() as u32, 16];
                    self.answer(kind, request, &rest, &data);
                }
                None => self.answer(kind, request, &[NOT_SUPPORTED, 0, 0], &[]),
            },
            // Set.
            5 => {
                let status = match word(m, 12) {
                    0x0001_010E => {
                        self.filter = word(m, 8 + word(m, 20) as usize);
                        SUCCESS
                    }
                    0x0101_0103 => SUCCESS, // multicast addresses: all pass
                    _ => NOT_SUPPORTED,
                };
                self.answer(kind, request, &[status], &[]);
            }
            // Reset: the third word is the status here.
            6 => {
                self.reset();
                self.answer(kind, SUCCESS, &[0], &[]);
            }
            // Keep alive.
            8 => self.answer(kind, request, &[SUCCESS], &[]),
            _ => log::debug!("RNDIS: unknown message {kind:#x}"),
        }
    }

    fn reset(&mut self) {
        self.filter = 0;
        self.answers.clear();
        self.announce = 0;
    }

    fn query(&self, what: u32) -> Option<Vec<u8>> {
        const KNOWN: [u32; 27] = [
            0x0001_0101,
            0x0001_0102,
            0x0001_0103,
            0x0001_0104,
            0x0001_0106,
            0x0001_0107,
            0x0001_010A,
            0x0001_010B,
            0x0001_010C,
            0x0001_010D,
            0x0001_010E,
            0x0001_0111,
            0x0001_0114,
            0x0001_0116,
            0x0001_0202,
            0x0002_0101,
            0x0002_0102,
            0x0002_0103,
            0x0002_0104,
            0x0002_0105,
            0x0101_0101,
            0x0101_0102,
            0x0101_0103,
            0x0101_0104,
            0x0102_0101,
            0x0102_0102,
            0x0102_0103,
        ];
        let value = match what {
            0x0001_0101 => return Some(words(&KNOWN)),
            0x0001_0102..=0x0001_0104 | 0x0001_0202 => 0, // ready, Ethernet
            0x0001_0106 => 1500,
            0x0001_0107 => 4_800_000, // speed, in units of 100 bit/s
            0x0001_010A | 0x0001_010B | 0x0001_0111 => 1514,
            0x0001_010C => 0xFF_FFFF, // no vendor code
            0x0001_010D => return Some(b"CardBox USB Ethernet\0".to_vec()),
            0x0001_010E => self.filter,
            0x0001_0114 => 0, // connected
            0x0001_0116 => 1,
            0x0002_0101 => self.sent,
            0x0002_0102 => self.received,
            0x0002_0103..=0x0002_0105 | 0x0102_0101..=0x0102_0103 => 0, // errors
            0x0101_0101 | 0x0101_0102 => return Some(self.mac.to_vec()),
            0x0101_0103 => 0xE000_0000,
            0x0101_0104 => 1,
            _ => return None,
        };
        Some(words(&[value]))
    }
}

impl ControlHandler for Rndis {
    fn control(&mut self, setup: &Setup, data: &[u8], _configuration: u8) -> Option<Vec<u8>> {
        match (setup.request_type, setup.request) {
            (0x80, 6) => match setup.value >> 8 {
                1 => Some(DEVICE.to_vec()),
                2 => Some(CONFIGURATION.to_vec()),
                3 => string(setup.value as u8, &self.mac),
                6 => Some(QUALIFIER.to_vec()),
                _ => None,
            },
            (0xC0 | 0xC1, OS_REQUEST) if setup.index == 4 => Some(COMPATIBLE.to_vec()),
            (0x21, 0) => {
                self.message(data);
                Some(Vec::new())
            }
            // One zero byte: no answer yet.
            (0xA1, 1) => Some(self.answers.pop_front().unwrap_or_else(|| vec![0])),
            _ => None,
        }
    }
}

type Waiting = Mutex<VecDeque<Vec<u8>>>;

pub struct UsbNet {
    control: ControlPipe,
    rndis: Rndis,
    waiting: Arc<Waiting>,
    /// The message on its way to the guest and how much of it has gone.
    input: Option<(Vec<u8>, usize)>,
    output: Vec<u8>,
    send: Box<dyn FnMut(&[u8]) + Send>,
}

/// Hands frames to the card; the controller has to be told.
pub struct UsbNetHandle(Weak<Waiting>);

impl UsbNetHandle {
    /// False once the card is gone.
    pub fn deliver(&self, frame: &[u8]) -> bool {
        let Some(waiting) = self.0.upgrade() else {
            return false;
        };
        let mut waiting = waiting.lock().unwrap();
        if waiting.len() < MAX_WAITING {
            waiting.push_back(frame.to_vec());
        }
        true
    }
}

impl UsbNet {
    /// `send` receives the frames of the guest.
    pub fn new(mac: [u8; 6], send: Box<dyn FnMut(&[u8]) + Send>) -> Self {
        UsbNet {
            control: ControlPipe::default(),
            rndis: Rndis {
                mac,
                filter: 0,
                answers: VecDeque::new(),
                announce: 0,
                sent: 0,
                received: 0,
            },
            waiting: Arc::default(),
            input: None,
            output: Vec::new(),
            send,
        }
    }

    pub fn handle(&self) -> UsbNetHandle {
        UsbNetHandle(Arc::downgrade(&self.waiting))
    }

    fn next_frame(&mut self) -> Option<Vec<u8>> {
        let mut waiting = self.waiting.lock().unwrap();
        if self.rndis.filter == 0 {
            waiting.clear();
            return None;
        }
        let frame = waiting.pop_front()?;
        self.rndis.received = self.rndis.received.wrapping_add(1);
        let (length, data) = ((HEADER + frame.len()) as u32, frame.len() as u32);
        let mut message = words(&[1, length, HEADER as u32 - 8, data, 0, 0, 0, 0, 0, 0, 0]);
        message.extend(frame);
        Some(message)
    }

    fn input(&mut self, out: &mut [u8]) -> UsbResult {
        if self.input.is_none() {
            self.input = self.next_frame().map(|m| (m, 0));
        }
        let Some((message, sent)) = &mut self.input else {
            return UsbResult::Nak;
        };
        let n = out.len().min(message.len() - *sent);
        out[..n].copy_from_slice(&message[*sent..*sent + n]);
        *sent += n;
        // A packet that is not full ends the transfer, even an empty one.
        if *sent == message.len() && (n < out.len() || !message.len().is_multiple_of(PACKET)) {
            self.input = None;
        }
        UsbResult::Ok(n)
    }

    fn output(&mut self, data: &[u8]) {
        self.output.extend_from_slice(data);
        loop {
            let (kind, length) = (word(&self.output, 0), word(&self.output, 4) as usize);
            if self.output.len() >= 8 && (kind != 1 || !(HEADER..=MAX_MESSAGE).contains(&length)) {
                self.output.clear();
            }
            if self.output.len() < HEADER || self.output.len() < length {
                break;
            }
            let start = 8 + word(&self.output, 8) as usize;
            let end = start.saturating_add(word(&self.output, 12) as usize);
            if let Some(frame) = self.output[..length].get(start..end) {
                self.rndis.sent = self.rndis.sent.wrapping_add(1);
                (self.send)(frame);
            }
            self.output.drain(..length);
        }
        // Padding after the last message.
        if data.len() < PACKET && self.output.first().is_some_and(|&b| b != 1) {
            self.output.clear();
        }
    }
}

impl UsbDevice for UsbNet {
    fn reset(&mut self) {
        self.control.reset();
        self.rndis.reset();
        self.input = None;
        self.output.clear();
    }

    fn address(&self) -> u8 {
        self.control.address()
    }

    fn transfer(&mut self, pid: u8, ep: u8, data: &mut [u8]) -> UsbResult {
        match (ep, pid) {
            (0, _) => self.control.transfer(pid, data, &mut self.rndis),
            (1, PID_IN) => {
                if self.rndis.announce == 0 {
                    return UsbResult::Nak;
                }
                self.rndis.announce -= 1;
                let available = [1, 0, 0, 0, 0, 0, 0, 0];
                let n = data.len().min(available.len());
                data[..n].copy_from_slice(&available[..n]);
                UsbResult::Ok(n)
            }
            (2, PID_IN) => self.input(data),
            (3, PID_OUT) => {
                self.output(data);
                UsbResult::Ok(data.len())
            }
            _ => UsbResult::Stall,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::usb::PID_SETUP;
    use std::sync::mpsc::channel;

    /// A request and its answer, as the guest does them.
    fn ask(d: &mut UsbNet, message: &[u32]) -> Vec<u8> {
        let mut m = words(message);
        let mut setup = [0x21, 0, 0, 0, 0, 0, m.len() as u8, 0];
        d.transfer(PID_SETUP, 0, &mut setup);
        d.transfer(PID_OUT, 0, &mut m);
        assert_eq!(d.transfer(PID_IN, 0, &mut []), UsbResult::Ok(0));
        let mut notice = [0; 8];
        assert_eq!(d.transfer(PID_IN, 1, &mut notice), UsbResult::Ok(8));
        d.transfer(PID_SETUP, 0, &mut [0xA1, 1, 0, 0, 0, 0, 0, 4]);
        let mut answer = vec![0; 1024];
        let UsbResult::Ok(n) = d.transfer(PID_IN, 0, &mut answer) else {
            panic!("no answer");
        };
        answer.truncate(n);
        assert_eq!(word(&answer, 4) as usize, n);
        answer
    }

    #[test]
    fn requests_and_frames() {
        let (to, from) = channel();
        let mac = [2, 0, 0, 0, 0, 7];
        let send = Box::new(move |f: &[u8]| to.send(f.to_vec()).unwrap());
        let mut d = UsbNet::new(mac, send);
        let handle = d.handle();
        let a = ask(&mut d, &[2, 24, 1, 1, 0, 0x4000]);
        assert_eq!((word(&a, 0), word(&a, 12)), (0x8000_0002, SUCCESS));
        let a = ask(&mut d, &[4, 28, 2, 0x0101_0101, 0, 20, 0]);
        assert_eq!(a[24..], mac);
        let a = ask(&mut d, &[4, 28, 3, 0x7777, 0, 20, 0]);
        assert_eq!(word(&a, 12), NOT_SUPPORTED);

        let mut packet = [0; PACKET];
        assert!(handle.deliver(&[1; 60]));
        assert_eq!(d.transfer(PID_IN, 2, &mut packet), UsbResult::Nak, "not on");
        ask(&mut d, &[5, 32, 4, 0x0001_010E, 4, 20, 0, 0xF]);
        assert_eq!(d.rndis.filter, 0xF);
        assert_eq!(d.transfer(PID_IN, 2, &mut packet), UsbResult::Nak);

        // A message of one full packet is followed by an empty one.
        handle.deliver(&[7; PACKET - HEADER]);
        handle.deliver(&[8; 60]);
        let mut read = |d: &mut UsbNet| d.transfer(PID_IN, 2, &mut packet);
        assert_eq!(read(&mut d), UsbResult::Ok(PACKET));
        assert_eq!(read(&mut d), UsbResult::Ok(0));
        assert_eq!(read(&mut d), UsbResult::Ok(60 + HEADER));
        assert_eq!(packet[HEADER..][..60], [8; 60]);

        // Two messages in one transfer, in pieces, then padding.
        let message = |b: u8| {
            let mut m = words(&[1, 44 + 600, 36, 600, 0, 0, 0, 0, 0, 0, 0]);
            m.extend([b; 600]);
            m
        };
        let mut all = [message(1), message(2), vec![0]].concat();
        for piece in all.chunks_mut(PACKET) {
            d.transfer(PID_OUT, 3, piece);
        }
        assert_eq!(from.try_recv().unwrap(), [1; 600]);
        assert_eq!(from.try_recv().unwrap(), [2; 600]);
        assert!(d.output.is_empty() && from.try_recv().is_err());
        drop(d);
        assert!(!handle.deliver(&[0]));
    }
}
