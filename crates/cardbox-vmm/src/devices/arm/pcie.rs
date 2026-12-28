//! PCI Express host bridge of ARM machines: the configuration space in
//! memory (ECAM), an I/O window and memory BARs, in front of the same PCI
//! functions the PC machine uses. Interrupts are messages (MSI-X) that the
//! GIC turns into shared interrupts.

use crate::devices::ioapic::{ApicMessage, ApicSink, LocalApic};
use crate::devices::pci::{BarSink, PciBus, PciFunction};
use crate::devices::{IoBus, MmioDevice, PortDevice, e1000};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Configuration space of the only bus.
pub const ECAM_SIZE: u64 = 1 << 20;
pub const IO_WINDOW_SIZE: u64 = 1 << 16;

/// Sends the messages of the devices to a GIC, as interrupt numbers.
///
/// MSI-X messages reach the machine in the form a PC's local APIC wants. The
/// guest wrote the interrupt number as the data of the message; its low 11
/// bits, all that a GIC needs, are the vector and the delivery mode.
struct GicMessages<F>(F);

impl<F: Fn(u32) + Send + Sync> LocalApic for GicMessages<F> {
    fn deliver(&self, msg: ApicMessage) {
        (self.0)(msg.vector as u32 | (msg.delivery_mode as u32) << 8);
    }
}

pub fn message_sink(send: impl Fn(u32) + Send + Sync + 'static) -> ApicSink {
    Arc::new(GicMessages(send))
}

struct MemoryBar {
    /// Where the guest put it; `u64::MAX` while it is not decoded.
    base: Arc<AtomicU64>,
    size: u64,
    device: Mutex<Box<dyn MmioDevice>>,
}

pub struct PcieRoot {
    config: Mutex<PciBus>,
    io: Mutex<IoBus>,
    memory: Vec<MemoryBar>,
}

impl Default for PcieRoot {
    fn default() -> Self {
        Self::new()
    }
}

impl PcieRoot {
    pub fn new() -> Self {
        PcieRoot {
            config: Mutex::new(PciBus::new(Vec::new(), Arc::default())),
            io: Mutex::new(IoBus::new()),
            memory: Vec::new(),
        }
    }

    pub fn add_function(&mut self, dev: u8, f: PciFunction) {
        self.config.get_mut().unwrap().add(dev, 0, f);
    }

    /// A device behind an I/O BAR of `size` ports.
    pub fn add_io(&mut self, base: Arc<AtomicU32>, size: u16, device: Box<dyn PortDevice>) {
        let io = self.io.get_mut().unwrap();
        let id = io.add(device);
        io.map_dynamic(id, size, base);
    }

    /// A device behind a memory BAR; `base` comes from [`memory_bar`].
    pub fn add_memory(&mut self, base: Arc<AtomicU64>, size: u64, device: Box<dyn MmioDevice>) {
        self.memory.push(MemoryBar {
            base,
            size,
            device: Mutex::new(device),
        });
    }

    /// Selects a register through the PC mechanism that [`PciBus`]
    /// implements, then accesses it with `f`. None beyond the 256 bytes of
    /// conventional configuration space.
    fn config<R>(&self, offset: u64, f: impl FnOnce(&mut PciBus, u16) -> R) -> Option<R> {
        let register = offset & 0xFFF;
        if register >= 0x100 {
            return None;
        }
        let function = (offset >> 12) as u32 & 0xFFFF;
        let address = 1 << 31 | function << 8 | register as u32 & 0xFC;
        let mut bus = self.config.lock().unwrap();
        bus.write(0, 4, address);
        Some(f(&mut bus, 4 + (register as u16 & 3)))
    }

    pub fn config_read(&self, offset: u64, data: &mut [u8]) {
        for (i, chunk) in data.chunks_mut(4).enumerate() {
            let n = chunk.len();
            let v = self
                .config(offset + 4 * i as u64, |bus, port| bus.read(port, n as u8))
                // No extended capabilities.
                .unwrap_or(0);
            chunk.copy_from_slice(&v.to_le_bytes()[..n]);
        }
    }

    pub fn config_write(&self, offset: u64, data: &[u8]) {
        for (i, chunk) in data.chunks(4).enumerate() {
            let v = word(chunk);
            self.config(offset + 4 * i as u64, |bus, port| {
                bus.write(port, chunk.len() as u8, v)
            });
        }
    }

    pub fn io_read(&self, port: u16, data: &mut [u8]) {
        let n = data.len().min(4);
        let v = self.io.lock().unwrap().read(port, n as u8);
        data[..n].copy_from_slice(&v.to_le_bytes()[..n]);
    }

    pub fn io_write(&self, port: u16, data: &[u8]) {
        let data = &data[..data.len().min(4)];
        let mut io = self.io.lock().unwrap();
        io.write(port, data.len() as u8, word(data));
    }

    fn bar(&self, addr: u64) -> Option<(&MemoryBar, u64)> {
        self.memory.iter().find_map(|bar| {
            let offset = addr.checked_sub(bar.base.load(Ordering::Acquire))?;
            (offset < bar.size).then_some((bar, offset))
        })
    }

    /// Missing devices read as all ones.
    pub fn memory_read(&self, addr: u64, data: &mut [u8]) {
        match self.bar(addr) {
            Some((bar, offset)) => bar.device.lock().unwrap().mmio_read(offset, data),
            None => data.fill(0xFF),
        }
    }

    pub fn memory_write(&self, addr: u64, data: &[u8]) {
        if let Some((bar, offset)) = self.bar(addr) {
            bar.device.lock().unwrap().mmio_write(offset, data);
        }
    }
}

/// The address of a memory BAR and what keeps it up to date.
pub fn memory_bar() -> (Arc<AtomicU64>, BarSink) {
    e1000::bar_address()
}

fn word(data: &[u8]) -> u32 {
    let mut b = [0; 4];
    b[..data.len()].copy_from_slice(data);
    u32::from_le_bytes(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo;
    impl MmioDevice for Echo {
        fn mmio_read(&mut self, offset: u64, data: &mut [u8]) {
            data.fill(offset as u8);
        }
        fn mmio_write(&mut self, _offset: u64, _data: &[u8]) {}
    }

    #[test]
    fn configuration_space_and_bars() {
        let mut root = PcieRoot::new();
        let (base, sink) = memory_bar();
        let mut f = PciFunction::new(0x1AF4, 0x1001, 0, 0x01_00_00, 0);
        f.add_mem_bar(0, 0x1000, false, sink);
        root.add_function(2, f);
        root.add_memory(base, 0x1000, Box::new(Echo));

        let config = |dev: u64, register: u64| {
            let mut b = [0; 4];
            root.config_read(dev << 15 | register, &mut b);
            u32::from_le_bytes(b)
        };
        assert_eq!(config(2, 0), 0x1001_1AF4);
        assert_eq!(config(3, 0), 0xFFFF_FFFF, "empty slot");
        assert_eq!(config(2, 0x100), 0, "no extended capabilities");
        let mut half = [0; 2];
        root.config_read(2 << 15 | 2, &mut half);
        assert_eq!(half, [0x01, 0x10]);

        let read = |addr| {
            let mut b = [0; 1];
            root.memory_read(addr, &mut b);
            b[0]
        };
        assert_eq!(read(0x2000_0010), 0xFF, "not decoded yet");
        root.config_write(2 << 15 | 0x10, &0x2000_0000u32.to_le_bytes());
        root.config_write(2 << 15 | 4, &2u16.to_le_bytes());
        assert_eq!(read(0x2000_0010), 0x10);
        assert_eq!(read(0x2000_1000), 0xFF);
    }

    #[test]
    fn messages_keep_the_interrupt_number() {
        let last = Arc::new(AtomicU32::new(0));
        let l = last.clone();
        let sink = message_sink(move |n| l.store(n, Ordering::Relaxed));
        // As msix.rs splits the data of a message.
        for n in [64u32, 255, 256, 1019] {
            sink.deliver(ApicMessage {
                vector: n as u8,
                delivery_mode: (n >> 8) as u8 & 7,
                destination: 0,
                logical: false,
                level_triggered: false,
            });
            assert_eq!(last.load(Ordering::Relaxed), n);
        }
    }
}
