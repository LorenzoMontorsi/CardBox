//! ARM PrimeCell UART (PL011), the serial console of ARM machines.

use crate::devices::MmioDevice;
use std::collections::VecDeque;
use std::io::Write;

const DR: u64 = 0x00;
const FR: u64 = 0x18;
const IBRD: u64 = 0x24;
const FBRD: u64 = 0x28;
const LCR_H: u64 = 0x2C;
const CR: u64 = 0x30;
const IFLS: u64 = 0x34;
const IMSC: u64 = 0x38;
const RIS: u64 = 0x3C;
const MIS: u64 = 0x40;
const ICR: u64 = 0x44;
const DMACR: u64 = 0x48;
/// UARTPeriphID0-3 and UARTPCellID0-3.
const ID: u64 = 0xFE0;
const ID_VALUES: [u32; 8] = [0x11, 0x10, 0x14, 0x00, 0x0D, 0xF0, 0x05, 0xB1];

const FR_RXFE: u32 = 1 << 4;
const FR_TXFE: u32 = 1 << 7;
const INT_RX: u32 = 1 << 4;
const INT_TX: u32 = 1 << 5;
/// Receive timeout: characters are waiting below the FIFO threshold.
const INT_RT: u32 = 1 << 6;

pub struct Pl011 {
    output: Box<dyn Write + Send>,
    input: VecDeque<u8>,
    irq: Box<dyn FnMut(bool) + Send>,
    level: bool,
    tx_interrupt: bool,
    mask: u32,
    ibrd: u32,
    fbrd: u32,
    lcr_h: u32,
    cr: u32,
    ifls: u32,
    dmacr: u32,
}

impl Pl011 {
    /// `irq` is called when the interrupt line changes level.
    pub fn new(output: Box<dyn Write + Send>, irq: Box<dyn FnMut(bool) + Send>) -> Self {
        Pl011 {
            output,
            input: VecDeque::new(),
            irq,
            level: false,
            tx_interrupt: false,
            mask: 0,
            ibrd: 0,
            fbrd: 0,
            lcr_h: 0,
            cr: 0x300,
            ifls: 0x12,
            dmacr: 0,
        }
    }

    /// Characters typed on the console.
    pub fn receive(&mut self, data: &[u8]) {
        self.input.extend(data);
        self.update_irq();
    }

    fn raw_interrupts(&self) -> u32 {
        let rx = if self.input.is_empty() {
            0
        } else {
            INT_RX | INT_RT
        };
        rx | if self.tx_interrupt { INT_TX } else { 0 }
    }

    fn update_irq(&mut self) {
        let level = self.raw_interrupts() & self.mask != 0;
        if level != self.level {
            self.level = level;
            (self.irq)(level);
        }
    }

    fn read(&mut self, offset: u64) -> u32 {
        match offset {
            DR => {
                let c = self.input.pop_front().unwrap_or(0);
                self.update_irq();
                c as u32
            }
            FR => FR_TXFE | if self.input.is_empty() { FR_RXFE } else { 0 },
            IBRD => self.ibrd,
            FBRD => self.fbrd,
            LCR_H => self.lcr_h,
            CR => self.cr,
            IFLS => self.ifls,
            IMSC => self.mask,
            RIS => self.raw_interrupts(),
            MIS => self.raw_interrupts() & self.mask,
            DMACR => self.dmacr,
            _ if offset >= ID => ID_VALUES
                .get(((offset - ID) / 4) as usize)
                .copied()
                .unwrap_or(0),
            _ => 0,
        }
    }

    fn write(&mut self, offset: u64, v: u32) {
        match offset {
            DR => {
                let _ = self.output.write_all(&[v as u8]);
                let _ = self.output.flush();
                // Sent at once: there is room for more.
                self.tx_interrupt = true;
            }
            IBRD => self.ibrd = v & 0xFFFF,
            FBRD => self.fbrd = v & 0x3F,
            LCR_H => self.lcr_h = v & 0xFF,
            CR => self.cr = v & 0xFFFF,
            IFLS => self.ifls = v & 0x3F,
            IMSC => self.mask = v & 0x7FF,
            ICR if v & INT_TX != 0 => self.tx_interrupt = false,
            DMACR => self.dmacr = v & 7,
            _ => {}
        }
        self.update_irq();
    }
}

impl MmioDevice for Pl011 {
    fn mmio_read(&mut self, offset: u64, data: &mut [u8]) {
        // The registers are 32 bits wide; narrower reads get the low part.
        let v = (self.read(offset & !3) as u64) >> (8 * (offset & 3));
        let n = data.len().min(8);
        data[..n].copy_from_slice(&v.to_le_bytes()[..n]);
    }

    fn mmio_write(&mut self, offset: u64, data: &[u8]) {
        let mut v = [0; 4];
        let n = data.len().min(4);
        v[..n].copy_from_slice(&data[..n]);
        self.write(offset & !3, u32::from_le_bytes(v));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn receive_interrupt_follows_the_fifo() {
        let line = Arc::new(Mutex::new(false));
        let l = line.clone();
        let mut u = Pl011::new(
            Box::new(std::io::sink()),
            Box::new(move |v| *l.lock().unwrap() = v),
        );
        u.receive(b"ab");
        assert!(!*line.lock().unwrap(), "masked");
        u.write(IMSC, INT_RX | INT_RT);
        assert!(*line.lock().unwrap());
        // Acknowledging does not lose the characters.
        u.write(ICR, 0x7FF);
        assert_eq!(u.read(MIS), INT_RX | INT_RT);
        assert_eq!(u.read(DR), b'a' as u32);
        assert_eq!(u.read(FR) & FR_RXFE, 0);
        assert_eq!(u.read(DR), b'b' as u32);
        assert_ne!(u.read(FR) & FR_RXFE, 0);
        assert!(!*line.lock().unwrap());
    }

    #[test]
    fn transmit_interrupt() {
        let mut u = Pl011::new(Box::new(std::io::sink()), Box::new(|_| {}));
        u.write(IMSC, INT_TX);
        assert_eq!(u.read(MIS), 0);
        u.write(DR, b'x' as u32);
        assert_eq!(u.read(MIS), INT_TX);
        u.write(ICR, INT_TX);
        assert_eq!(u.read(MIS), 0);
    }
}
