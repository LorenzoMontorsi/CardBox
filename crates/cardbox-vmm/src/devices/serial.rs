//! 16550A UART (COM1) with interrupts.
//!
//! Output goes to a host writer; input comes from a shared queue filled by
//! the host (terminal, GUI console). IRQ 4 is raised for "transmitter
//! empty" and "data available" when the guest enables them (IER and OUT2),
//! as Linux's 8250 driver expects.

use super::PortDevice;
use super::chipset::ChipsetHandle;
use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Arc, Mutex};

pub const COM1: u16 = 0x3F8;
pub const COM1_IRQ: u8 = 4;

const LSR_DATA_READY: u8 = 0x01;
const LSR_THR_EMPTY: u8 = 0x20;
const LSR_TX_IDLE: u8 = 0x40;
const LCR_DLAB: u8 = 0x80;
const IER_RX: u8 = 0x01;
const IER_THRE: u8 = 0x02;
const MCR_OUT2: u8 = 0x08;
const MCR_LOOP: u8 = 0x10;
const IIR_NONE: u8 = 0x01;
const IIR_THRE: u8 = 0x02;
const IIR_RX: u8 = 0x04;

struct Inner {
    out: Box<dyn Write + Send>,
    input: Arc<Mutex<VecDeque<u8>>>,
    loopback: VecDeque<u8>,
    ier: u8,
    lcr: u8,
    mcr: u8,
    fcr: u8,
    scr: u8,
    divisor: u16,
    thre_pending: bool,
    irq_level: bool,
}

/// Cloneable handle: one copy goes on the I/O bus, another lets the host
/// signal new input ([`Serial::poll`]).
#[derive(Clone)]
pub struct Serial {
    inner: Arc<Mutex<Inner>>,
    chipset: Option<ChipsetHandle>,
}

impl Inner {
    fn dlab(&self) -> bool {
        self.lcr & LCR_DLAB != 0
    }

    fn data_ready(&self) -> bool {
        if self.mcr & MCR_LOOP != 0 {
            !self.loopback.is_empty()
        } else {
            !self.input.lock().unwrap().is_empty()
        }
    }

    fn iir(&self) -> u8 {
        let id = if self.ier & IER_RX != 0 && self.data_ready() {
            IIR_RX
        } else if self.ier & IER_THRE != 0 && self.thre_pending {
            IIR_THRE
        } else {
            IIR_NONE
        };
        id | if self.fcr & 1 != 0 { 0xC0 } else { 0 }
    }

    fn msr(&self) -> u8 {
        if self.mcr & MCR_LOOP != 0 {
            let m = self.mcr;
            (m & 0x02) << 3 | (m & 0x01) << 5 | (m & 0x04) << 4 | (m & 0x08) << 4
        } else {
            0xB0 // DCD, DSR, CTS
        }
    }
}

impl Serial {
    pub fn new(out: Box<dyn Write + Send>, input: Arc<Mutex<VecDeque<u8>>>) -> Self {
        Self::with_irq(out, input, None)
    }

    pub fn with_irq(
        out: Box<dyn Write + Send>,
        input: Arc<Mutex<VecDeque<u8>>>,
        chipset: Option<ChipsetHandle>,
    ) -> Self {
        Serial {
            inner: Arc::new(Mutex::new(Inner {
                out,
                input,
                loopback: VecDeque::new(),
                ier: 0,
                lcr: 0x03,
                mcr: 0,
                fcr: 0,
                scr: 0,
                divisor: 12,
                thre_pending: false,
                irq_level: false,
            })),
            chipset,
        }
    }

    /// Updates the IRQ line; call when host input may have arrived.
    pub fn poll(&self) {
        let mut s = self.inner.lock().unwrap();
        self.update_irq(&mut s);
    }

    fn update_irq(&self, s: &mut Inner) {
        let level = s.mcr & MCR_OUT2 != 0 && s.iir() & 1 == 0;
        if level != s.irq_level {
            s.irq_level = level;
            if let Some(c) = &self.chipset {
                c.set_irq(COM1_IRQ, level);
            }
        }
    }
}

impl PortDevice for Serial {
    fn save(&mut self, w: &mut crate::state::StateWriter) {
        let s = self.inner.lock().unwrap();
        crate::save_fields!(w, s; loopback, ier, lcr, mcr, fcr, scr, divisor, thre_pending, irq_level);
    }

    fn load(&mut self, r: &mut crate::state::StateReader) -> crate::Result<()> {
        let mut s = self.inner.lock().unwrap();
        crate::load_fields!(r, s; loopback, ier, lcr, mcr, fcr, scr, divisor, thre_pending, irq_level);
        Ok(())
    }

    fn read(&mut self, offset: u16, _: u8) -> u32 {
        let mut s = self.inner.lock().unwrap();
        let v = match offset {
            0 if s.dlab() => s.divisor as u8,
            0 => {
                if s.mcr & MCR_LOOP != 0 {
                    s.loopback.pop_front().unwrap_or(0)
                } else {
                    s.input.lock().unwrap().pop_front().unwrap_or(0)
                }
            }
            1 if s.dlab() => (s.divisor >> 8) as u8,
            1 => s.ier,
            2 => {
                let iir = s.iir();
                if iir & 0x0F == IIR_THRE {
                    s.thre_pending = false; // reading IIR clears THRE
                }
                iir
            }
            3 => s.lcr,
            4 => s.mcr,
            5 => LSR_THR_EMPTY | LSR_TX_IDLE | if s.data_ready() { LSR_DATA_READY } else { 0 },
            6 => s.msr(),
            7 => s.scr,
            _ => 0xFF,
        };
        self.update_irq(&mut s);
        v as u32
    }

    fn write(&mut self, offset: u16, _: u8, value: u32) {
        let mut s = self.inner.lock().unwrap();
        let v = value as u8;
        match offset {
            0 if s.dlab() => s.divisor = (s.divisor & 0xFF00) | v as u16,
            0 => {
                if s.mcr & MCR_LOOP != 0 {
                    s.loopback.push_back(v);
                } else {
                    let _ = s.out.write_all(&[v]);
                    let _ = s.out.flush();
                }
                // Transmission is instantaneous.
                s.thre_pending = true;
            }
            1 if s.dlab() => s.divisor = (s.divisor & 0x00FF) | ((v as u16) << 8),
            1 => {
                let enabling_thre = v & IER_THRE != 0 && s.ier & IER_THRE == 0;
                s.ier = v & 0x0F;
                if enabling_thre {
                    s.thre_pending = true;
                }
            }
            2 => {
                s.fcr = v & 0xC9;
                if v & 0x02 != 0 {
                    s.input.lock().unwrap().clear();
                    s.loopback.clear();
                }
            }
            3 => s.lcr = v,
            4 => s.mcr = v & 0x1F,
            7 => s.scr = v,
            _ => {}
        }
        self.update_irq(&mut s);
    }
}

impl Drop for Inner {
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
        assert_eq!(s.inner.lock().unwrap().divisor, 1);
        s.write(0, 1, b'A' as u32);
        assert_eq!(*sink.0.lock().unwrap(), b"A");
        assert_eq!(s.read(5, 1) & 1, 1);
        assert_eq!(s.read(0, 1), b'x' as u32);
        assert_eq!(s.read(5, 1) & 1, 0);
    }

    #[test]
    fn interrupt_identification_and_loopback() {
        let mut s = Serial::new(Box::new(std::io::sink()), Default::default());
        // SeaBIOS detection: IER=THRE, IIR must report THRE pending.
        s.write(1, 1, 0x02);
        assert_eq!(s.read(1, 1), 0x02);
        assert_eq!(s.read(2, 1) & 0x3F, 0x02);
        assert_eq!(s.read(2, 1) & 0x3F, 0x01, "cleared by reading IIR");
        // FIFO detection (16550A).
        s.write(2, 1, 0x01);
        assert_eq!(s.read(2, 1) & 0xC0, 0xC0);
        // Loopback: MCR bits show up in MSR, TX comes back as RX.
        s.write(4, 1, 0x1F);
        assert_eq!(s.read(6, 1) & 0xF0, 0xF0);
        s.write(0, 1, 0x5A);
        assert_eq!(s.read(5, 1) & 1, 1);
        assert_eq!(s.read(0, 1), 0x5A);
    }
}
