//! 16550A UART (polled mode only; no interrupts).

use super::PortDevice;
use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Arc, Mutex};

pub const COM1: u16 = 0x3F8;

const LSR_DATA_READY: u8 = 0x01;
const LSR_THR_EMPTY: u8 = 0x20;
const LSR_TX_IDLE: u8 = 0x40;
const LCR_DLAB: u8 = 0x80;

pub struct Serial {
    out: Box<dyn Write + Send>,
    input: Arc<Mutex<VecDeque<u8>>>,
    ier: u8,
    lcr: u8,
    mcr: u8,
    scr: u8,
    divisor: u16,
}

impl Serial {
    /// `input` is a queue of bytes the host sends to the guest.
    pub fn new(out: Box<dyn Write + Send>, input: Arc<Mutex<VecDeque<u8>>>) -> Self {
        Serial {
            out,
            input,
            ier: 0,
            lcr: 0x03,
            mcr: 0,
            scr: 0,
            divisor: 12,
        }
    }

    fn dlab(&self) -> bool {
        self.lcr & LCR_DLAB != 0
    }
}

impl PortDevice for Serial {
    fn read(&mut self, offset: u16, _: u8) -> u32 {
        let v = match offset {
            0 if self.dlab() => self.divisor as u8,
            0 => self.input.lock().unwrap().pop_front().unwrap_or(0),
            1 if self.dlab() => (self.divisor >> 8) as u8,
            1 => self.ier,
            2 => 0xC1, // FIFOs enabled, no interrupt pending
            3 => self.lcr,
            4 => self.mcr,
            5 => {
                let ready = !self.input.lock().unwrap().is_empty();
                LSR_THR_EMPTY | LSR_TX_IDLE | if ready { LSR_DATA_READY } else { 0 }
            }
            6 => 0xB0, // DCD, DSR, CTS
            7 => self.scr,
            _ => 0xFF,
        };
        v as u32
    }

    fn write(&mut self, offset: u16, _: u8, value: u32) {
        let v = value as u8;
        match offset {
            0 if self.dlab() => self.divisor = (self.divisor & 0xFF00) | v as u16,
            0 => {
                // Flush every byte: consoles must show typed characters
                // immediately, and a UART is slow anyway.
                let _ = self.out.write_all(&[v]);
                let _ = self.out.flush();
            }
            1 if self.dlab() => self.divisor = (self.divisor & 0x00FF) | ((v as u16) << 8),
            1 => self.ier = v & 0x0F,
            2 => {} // FCR
            3 => self.lcr = v,
            4 => self.mcr = v & 0x1F,
            7 => self.scr = v,
            _ => {}
        }
    }
}

impl Drop for Serial {
    fn drop(&mut self) {
        let _ = self.out.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl Write for Sink {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn tx_rx_and_divisor() {
        let sink = Sink::default();
        let input = Arc::new(Mutex::new(VecDeque::from(vec![b'x'])));
        let mut s = Serial::new(Box::new(sink.clone()), input);
        s.write(3, 1, 0x80);
        s.write(0, 1, 0x01);
        s.write(1, 1, 0x00);
        s.write(3, 1, 0x03);
        assert_eq!(s.divisor, 1);
        s.write(0, 1, b'A' as u32);
        assert_eq!(*sink.0.lock().unwrap(), b"A");
        assert_eq!(s.read(5, 1) & 1, 1);
        assert_eq!(s.read(0, 1), b'x' as u32);
        assert_eq!(s.read(5, 1) & 1, 0);
    }
}
