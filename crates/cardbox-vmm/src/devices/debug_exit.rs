//! Debug exit port: a guest write powers the machine off and reports the
//! written value as the exit code (same idea as QEMU's isa-debug-exit).

use super::PortDevice;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

pub const PORT: u16 = 0xF4;

pub struct DebugExit {
    code: Arc<AtomicI32>,
}

impl DebugExit {
    /// `code` holds -1 until the guest writes to the port.
    pub fn new(code: Arc<AtomicI32>) -> Self {
        DebugExit { code }
    }
}

impl PortDevice for DebugExit {
    fn read(&mut self, _: u16, _: u8) -> u32 {
        0xFF
    }

    fn write(&mut self, _: u16, _: u8, value: u32) {
        self.code.store((value & 0xFF) as i32, Ordering::SeqCst);
    }
}
