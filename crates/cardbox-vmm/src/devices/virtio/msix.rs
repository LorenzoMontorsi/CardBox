//! MSI-X: each vector is a message (address and data) for the local APIC,
//! in a table the guest writes in a memory BAR.

use crate::devices::ioapic::{ApicMessage, ApicSink};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

pub const NO_VECTOR: u16 = 0xFFFF;

const ENABLE: u32 = 1 << 15;
const MASK_ALL: u32 = 1 << 14;

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
struct Entry {
    address: u64,
    data: u32,
    /// Bit 0: masked.
    control: u32,
}

pub struct Msix {
    sink: Option<ApicSink>,
    /// Copy of the message control register in the PCI configuration.
    control: Arc<AtomicU32>,
    table: Vec<Entry>,
    /// Vectors raised while masked.
    pending: u32,
}

impl Msix {
    pub fn new(sink: Option<ApicSink>, control: Arc<AtomicU32>, vectors: u16) -> Self {
        let empty = Entry {
            address: 0,
            data: 0,
            control: 1,
        };
        Msix {
            sink,
            control,
            table: vec![empty; vectors as usize],
            pending: 0,
        }
    }

    pub fn save(&self, w: &mut crate::state::StateWriter) {
        crate::save_fields!(w, self; table, pending);
    }

    pub fn load(&mut self, r: &mut crate::state::StateReader) -> crate::Result<()> {
        let vectors = self.table.len();
        crate::load_fields!(r, self; table, pending);
        if self.table.len() != vectors {
            return Err(crate::VmmError::State(
                "the interrupt vectors differ from the saved state".into(),
            ));
        }
        Ok(())
    }

    pub fn enabled(&self) -> bool {
        self.sink.is_some() && self.control.load(Ordering::Relaxed) & ENABLE != 0
    }

    pub fn valid(&self, vector: u16) -> bool {
        (vector as usize) < self.table.len()
    }

    /// Sends vector `v`, or notes it if it is masked.
    pub fn raise(&mut self, v: u16) {
        let Some(e) = self.table.get(v as usize) else {
            return;
        };
        if e.control & 1 != 0 || self.control.load(Ordering::Relaxed) & MASK_ALL != 0 {
            self.pending |= 1 << v;
            return;
        }
        self.pending &= !(1 << v);
        if let Some(sink) = &self.sink {
            sink.deliver(ApicMessage {
                vector: e.data as u8,
                delivery_mode: (e.data >> 8) as u8 & 7,
                destination: (e.address >> 12) as u8,
                logical: e.address & 4 != 0,
                level_triggered: false,
            });
        }
    }

    /// Sends what was held back by a mask since taken off.
    pub fn flush(&mut self) {
        if self.pending == 0 || !self.enabled() {
            return;
        }
        for v in 0..self.table.len() as u16 {
            if self.pending & 1 << v != 0 {
                self.raise(v);
            }
        }
    }

    pub fn read_table(&self, offset: u64) -> u32 {
        let Some(e) = self.table.get((offset / 16) as usize) else {
            return 0;
        };
        match offset % 16 / 4 {
            0 => e.address as u32,
            1 => (e.address >> 32) as u32,
            2 => e.data,
            _ => e.control,
        }
    }

    pub fn write_table(&mut self, offset: u64, v: u32) {
        let Some(e) = self.table.get_mut((offset / 16) as usize) else {
            return;
        };
        match offset % 16 / 4 {
            0 => e.address = e.address & !0xFFFF_FFFF | (v & !3) as u64,
            1 => e.address = e.address & 0xFFFF_FFFF | (v as u64) << 32,
            2 => e.data = v,
            _ => e.control = v & 1,
        }
        self.flush();
    }

    /// The pending bit array.
    pub fn pending(&self) -> u32 {
        self.pending
    }
}
