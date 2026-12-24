//! Small ports: system control port A (0x92), debug console (0x402) and
//! ports that are written but not emulated (POST codes, DMA page registers).

use super::PortDevice;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Port 0x92: bit 1 = A20 gate, bit 0 = fast reset.
pub struct SystemControlA {
    value: u8,
    reset: Arc<AtomicBool>,
}

impl SystemControlA {
    pub fn new(reset: Arc<AtomicBool>) -> Self {
        SystemControlA { value: 0x02, reset }
    }
}

impl PortDevice for SystemControlA {
    fn save(&mut self, w: &mut crate::state::StateWriter) {
        w.put(&self.value);
    }

    fn load(&mut self, r: &mut crate::state::StateReader) -> crate::Result<()> {
        self.value = r.get()?;
        Ok(())
    }

    fn read(&mut self, _: u16, _: u8) -> u32 {
        self.value as u32
    }

    fn write(&mut self, _: u16, _: u8, value: u32) {
        let v = value as u8;
        if v & 1 != 0 && self.value & 1 == 0 {
            self.reset.store(true, Ordering::SeqCst);
        }
        self.value = v & 0x03;
    }
}

/// Bochs/QEMU debug console: firmware log output.
pub struct DebugCon {
    out: Box<dyn Write + Send>,
}

impl DebugCon {
    pub const PORT: u16 = 0x402;

    pub fn new(out: Box<dyn Write + Send>) -> Self {
        DebugCon { out }
    }
}

impl PortDevice for DebugCon {
    fn read(&mut self, _: u16, _: u8) -> u32 {
        0xE9 // presence signature
    }

    fn write(&mut self, _: u16, _: u8, value: u32) {
        let _ = self.out.write_all(&[value as u8]);
        if value as u8 == b'\n' {
            let _ = self.out.flush();
        }
    }
}

/// Accepts writes silently and reads as `value`.
pub struct Ignore(pub u8);

impl PortDevice for Ignore {
    fn read(&mut self, _: u16, _: u8) -> u32 {
        self.0 as u32
    }

    fn write(&mut self, _: u16, _: u8, _: u32) {}
}
