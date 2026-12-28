//! Paravirtual devices: virtio-net, virtio-blk, virtio-serial, virtio-fs and virtio-gpu on the
//! virtio PCI transport, as "transitional" devices: the legacy (0.9.5) interface for
//! SeaBIOS and old drivers, and the modern one (virtio 1.x) with MSI-X.
//!
//! Each device is a PCI function (vendor 1AF4). BAR0 is the legacy
//! interface, in I/O space:
//!
//! | offset | register                                    |
//! |--------|---------------------------------------------|
//! | 0x00   | device features (32 bits)                   |
//! | 0x04   | driver features                             |
//! | 0x08   | page frame number of the selected queue     |
//! | 0x0C   | size of the selected queue (16 bits)        |
//! | 0x0E   | queue select                                |
//! | 0x10   | queue notify                                |
//! | 0x12   | device status (8 bits; 0 resets)            |
//! | 0x13   | ISR status (8 bits; reading clears it)      |
//! | 0x14   | device configuration; with MSI-X enabled,   |
//! |        | the vectors (2 × 16 bits), then that        |
//! | 0x3C   | queue notify of the modern interface        |
//!
//! BAR4, in memory, has the modern interface at the offsets below, which
//! the guest finds through capabilities in the PCI configuration. Queue
//! notifications go through I/O ports when the driver can: hypervisors
//! decode a port access without looking at the instruction.

use super::MmioDevice;
use super::pci::{BarSink, PciFunction, PciIrq};
use crate::memory::GuestMemory;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;

mod blk;
mod console;
mod fs;
mod gpu;
mod msix;
mod net;
mod queue;

pub use blk::{VirtioBlk, VirtioBlkMmio, pci_function as blk_pci_function};
pub use console::{AgentHandle, VirtioConsole, pci_function as console_pci_function};
pub use fs::{TAG as FS_TAG, VirtioFs, pci_function as fs_pci_function};
pub use gpu::{GpuHandle, VIRTIO_VGA_ID, VirtioGpu, upgrade_vga};
use msix::Msix;
pub use msix::NO_VECTOR;
pub use net::{FrameSink, VirtioNet, VirtioNetHandle, pci_function as net_pci_function};
use queue::{LEGACY_QUEUE_SIZE, QUEUE_SIZE, Queue};

pub const IO_SIZE: u32 = 0x40;
const IO_NOTIFY: u16 = 0x3C;

/// Size of BAR4 and what it holds.
pub const MMIO_SIZE: u32 = 0x8000;
const COMMON: u64 = 0x0000;
const ISR: u64 = 0x1000;
const CONFIG: u64 = 0x2000;
const NOTIFY: u64 = 0x3000;
const MSIX_TABLE: u64 = 0x4000;
const MSIX_PENDING: u64 = 0x5000;

const F_INDIRECT_DESC: u64 = 1 << 28;
const F_EVENT_IDX: u64 = 1 << 29;
const F_VERSION_1: u64 = 1 << 32;

const STATUS_DRIVER_OK: u8 = 4;
const STATUS_FEATURES_OK: u8 = 8;

/// The interrupts of a device: MSI-X when the guest enables it, else the
/// PCI pin.
pub struct Interrupts {
    pin: PciIrq,
    msix: Msix,
}

/// Where the guest decodes a device, and how its MSI-X is set up.
pub struct Bars {
    pub io: Arc<AtomicU32>,
    pub mmio: BarSink,
}

/// PCI function of a device with `queues` queues, and its interrupts:
/// one vector per queue and one for configuration changes. `sink` is the
/// local APIC, if the machine has one.
fn pci_function(
    device: u16,
    class: u32,
    kind: u16,
    queues: u16,
    bars: Bars,
    pin: PciIrq,
    sink: Option<super::ioapic::ApicSink>,
) -> (PciFunction, Interrupts) {
    let mut f = PciFunction::new(0x1AF4, device, 0, class, 0);
    f.set16(0x2C, 0x1AF4);
    f.set16(0x2E, kind);
    f.set8(0x3D, 1); // INTA#
    let irq = add_interface(&mut f, queues, Some(bars.io), bars.mmio, pin, sink);
    (f, irq)
}

/// Adds the registers of virtio to a PCI function: the modern interface in
/// BAR4 and, with `io`, the legacy one in BAR0.
fn add_interface(
    f: &mut PciFunction,
    queues: u16,
    io: Option<Arc<AtomicU32>>,
    mmio: BarSink,
    pin: PciIrq,
    sink: Option<super::ioapic::ApicSink>,
) -> Interrupts {
    let legacy = io.is_some();
    if let Some(io) = io {
        f.add_io_bar(0, IO_SIZE, io);
    }
    f.add_mem_bar(4, MMIO_SIZE, false, mmio);
    let vectors = queues + 1;
    let control = Arc::new(AtomicU32::new(0));
    if sink.is_some() {
        let mut cap = (vectors - 1).to_le_bytes().to_vec();
        cap.extend_from_slice(&(MSIX_TABLE as u32 | 4).to_le_bytes()); // in BAR4
        cap.extend_from_slice(&(MSIX_PENDING as u32 | 4).to_le_bytes());
        let at = f.add_capability(0x11, &cap);
        f.allow_writes(at + 3, 0xC0); // enable, mask all
        f.mirror16(at + 2, control.clone());
    }
    // Structures of the modern interface: 1 common, 2 notifications,
    // 3 ISR, 4 device configuration.
    let mut structure = |kind: u8, bar: u8, offset: u64, size: u32| {
        let len = if kind == 2 { 20 } else { 16 };
        let mut cap = vec![len, kind, bar, 0, 0, 0];
        cap.extend_from_slice(&(offset as u32).to_le_bytes());
        cap.extend_from_slice(&size.to_le_bytes());
        if kind == 2 {
            cap.extend_from_slice(&[0; 4]); // every queue at the same address
        }
        f.add_capability(0x09, &cap);
    };
    structure(1, 4, COMMON, 0x38);
    if legacy {
        structure(2, 0, IO_NOTIFY as u64, 4);
    }
    structure(2, 4, NOTIFY, 4);
    structure(3, 4, ISR, 1);
    structure(4, 4, CONFIG, 0x1000);
    let msix = Msix::new(sink, control, vectors);
    Interrupts { pin, msix }
}

/// What a virtio device does on top of the common transport.
trait Device: Send {
    fn features(&self) -> u64;
    fn queues(&self) -> usize;
    fn config(&self) -> Vec<u8>;
    fn write_config(&mut self, _at: usize, _value: u32) {}
    /// The features in use changed (0 after a reset).
    fn set_features(&mut self, _features: u64) {}
    /// The driver notified queue `q`. Returns true if the device used
    /// buffers (an interrupt may be due).
    fn notify(&mut self, q: usize, queues: &mut [Queue], mem: &GuestMemory) -> bool;
    /// Another queue where `notify` used buffers, until none is left.
    fn also_used(&mut self) -> Option<usize> {
        None
    }
    fn reset(&mut self) {}
}

struct Transport<D: Device> {
    mem: Arc<GuestMemory>,
    irq: Interrupts,
    device_feature_sel: u32,
    driver_feature_sel: u32,
    driver_features: u64,
    status: u8,
    isr: u8,
    queue_sel: u16,
    config_vector: u16,
    queues: Vec<Queue>,
    dev: D,
}

/// The `size` bytes of `v` from byte `skip` on.
fn part(v: u64, skip: u64) -> u32 {
    (v >> (8 * skip)) as u32
}

/// Replaces the `len` bytes of `old` from byte `skip` on.
fn merge(old: u64, skip: u64, len: usize, value: u32) -> u64 {
    let mask = (((1u64 << (8 * len.min(4))) - 1) as u32 as u64) << (8 * skip);
    old & !mask | ((value as u64) << (8 * skip)) & mask
}

impl<D: Device> Transport<D> {
    fn save(&self, w: &mut crate::state::StateWriter) {
        crate::save_fields!(w, self; driver_features, status, isr, queue_sel);
        for q in &self.queues {
            w.put(&(q.pfn(), q.last_avail));
        }
        self.irq.pin.save(w);
        // Up to here as before the modern interface.
        crate::save_fields!(w, self; device_feature_sel, driver_feature_sel, config_vector);
        for q in &self.queues {
            crate::save_fields!(w, q; desc, avail, used, size, enabled, vector, signalled);
        }
        self.irq.msix.save(w);
    }

    fn load(&mut self, r: &mut crate::state::StateReader) -> crate::Result<()> {
        crate::load_fields!(r, self; driver_features, status, isr, queue_sel);
        for q in &mut self.queues {
            let (pfn, last_avail) = r.get()?;
            q.set_pfn(pfn);
            q.last_avail = last_avail;
        }
        self.irq.pin.load(r)?;
        if !r.is_empty() {
            crate::load_fields!(r, self; device_feature_sel, driver_feature_sel, config_vector);
            for q in &mut self.queues {
                crate::load_fields!(r, q; desc, avail, used, size, enabled, vector, signalled);
                if q.size == 0 {
                    return Err(crate::VmmError::State("a virtio queue of size 0".into()));
                }
            }
            self.irq.msix.load(r)?;
        }
        self.features_changed();
        Ok(())
    }

    fn new(mem: Arc<GuestMemory>, irq: Interrupts, dev: D) -> Self {
        let queues = (0..dev.queues()).map(|_| Queue::default()).collect();
        Transport {
            mem,
            irq,
            device_feature_sel: 0,
            driver_feature_sel: 0,
            driver_features: 0,
            status: 0,
            isr: 0,
            queue_sel: 0,
            config_vector: NO_VECTOR,
            queues,
            dev,
        }
    }

    fn reset(&mut self) {
        self.device_feature_sel = 0;
        self.driver_feature_sel = 0;
        self.driver_features = 0;
        self.status = 0;
        self.isr = 0;
        self.queue_sel = 0;
        self.config_vector = NO_VECTOR;
        for q in &mut self.queues {
            *q = Queue::default();
        }
        self.dev.reset();
        self.features_changed();
        self.irq.pin.set(false);
    }

    /// Features the legacy interface can show.
    fn features(&self) -> u64 {
        self.dev.features() | F_INDIRECT_DESC | F_EVENT_IDX
    }

    fn features_changed(&mut self) {
        for q in &mut self.queues {
            q.event_idx = self.driver_features & F_EVENT_IDX != 0;
        }
        self.dev.set_features(self.driver_features);
    }

    fn queue(&mut self) -> Option<&mut Queue> {
        self.queues.get_mut(self.queue_sel as usize)
    }

    /// Raises the interrupt of queue `q` if the driver wants it.
    fn interrupt(&mut self, q: usize) {
        let queue = &mut self.queues[q];
        if !queue.wants_interrupt(&self.mem) {
            return;
        }
        if self.irq.msix.enabled() {
            self.irq.msix.raise(queue.vector);
        } else {
            self.isr |= 1;
            self.irq.pin.set(true);
        }
    }

    fn notify(&mut self, q: usize) {
        self.irq.msix.flush();
        if q < self.queues.len() && self.dev.notify(q, &mut self.queues, &self.mem) {
            self.interrupt(q);
        }
        self.interrupt_others();
    }

    fn interrupt_others(&mut self) {
        while let Some(q) = self.dev.also_used() {
            self.interrupt(q);
        }
    }

    /// Tells the driver to read the device configuration again.
    fn config_changed(&mut self) {
        if self.irq.msix.enabled() {
            self.irq.msix.raise(self.config_vector);
        } else {
            self.isr |= 2;
            self.irq.pin.set(true);
        }
    }

    fn take_isr(&mut self) -> u8 {
        self.irq.pin.set(false);
        std::mem::take(&mut self.isr)
    }

    fn set_status(&mut self, v: u8) {
        if v == 0 {
            return self.reset();
        }
        let mut v = v;
        // The driver asks whether its choice of features will do.
        if v & !self.status & STATUS_FEATURES_OK != 0
            && self.driver_features & !(self.features() | F_VERSION_1) != 0
        {
            v &= !STATUS_FEATURES_OK;
        }
        self.status = v;
    }

    fn config_bytes(&self, at: usize, size: usize) -> u32 {
        let cfg = self.dev.config();
        let mut b = [0u8; 4];
        for (i, x) in b.iter_mut().enumerate().take(size) {
            *x = cfg.get(at + i).copied().unwrap_or(0);
        }
        u32::from_le_bytes(b)
    }

    // ---- legacy interface ----

    fn read(&mut self, offset: u16, size: u8) -> u32 {
        let reg = |v: u32, base: u16| v >> ((offset - base) * 8);
        // With MSI-X two registers push the configuration on.
        let config = if self.irq.msix.enabled() { 0x18 } else { 0x14 };
        let v = match offset {
            0x00..=0x03 => reg(self.features() as u32, 0),
            0x04..=0x07 => reg(self.driver_features as u32, 4),
            0x08..=0x0B => reg(self.queue().map_or(0, |q| q.pfn()), 8),
            0x0C..=0x0D => reg(self.queue().map_or(0, |_| LEGACY_QUEUE_SIZE as u32), 0x0C),
            0x0E..=0x0F => reg(self.queue_sel as u32, 0x0E),
            0x12 => self.status as u32,
            0x13 => self.take_isr() as u32,
            IO_NOTIFY.. => 0,
            _ if offset >= config => {
                return self.config_bytes((offset - config) as usize, size as usize);
            }
            0x14 => self.config_vector as u32,
            0x16 => self.queue().map_or(NO_VECTOR, |q| q.vector) as u32,
            _ => 0,
        };
        if size >= 4 {
            v
        } else {
            v & ((1 << (size * 8)) - 1)
        }
    }

    fn write(&mut self, offset: u16, value: u32) {
        match offset {
            0x04 => {
                self.driver_features = value as u64 & self.features();
                self.features_changed();
            }
            0x08 => {
                if let Some(q) = self.queue() {
                    q.set_pfn(value);
                }
            }
            0x0E => self.queue_sel = value as u16,
            0x10 | IO_NOTIFY => self.notify(value as u16 as usize),
            0x12 => self.set_status(value as u8),
            0x14 if self.irq.msix.enabled() => self.set_config_vector(value as u16),
            0x16 if self.irq.msix.enabled() => self.set_queue_vector(value as u16),
            _ => {}
        }
    }

    fn vector(&self, v: u16) -> u16 {
        if self.irq.msix.valid(v) { v } else { NO_VECTOR }
    }

    fn set_config_vector(&mut self, v: u16) {
        self.config_vector = self.vector(v);
    }

    fn set_queue_vector(&mut self, v: u16) {
        let v = self.vector(v);
        if let Some(q) = self.queue() {
            q.vector = v;
        }
    }

    // ---- modern interface ----

    fn common_read(&mut self, offset: u64) -> u32 {
        let half = |v: u64, sel: u32| if sel < 2 { part(v, 4 * sel as u64) } else { 0 };
        let sel = self.queue_sel as u32;
        let queues = self.queues.len() as u32;
        match offset {
            0x00 => self.device_feature_sel,
            0x04 => half(self.features() | F_VERSION_1, self.device_feature_sel),
            0x08 => self.driver_feature_sel,
            0x0C => half(self.driver_features, self.driver_feature_sel),
            // Registers of 16 and 8 bits, also read two at a time.
            0x10 => self.config_vector as u32 | queues << 16,
            0x12 => queues,
            0x14 => self.status as u32 | sel << 16,
            0x15 => 0, // configuration generation
            0x16 => sel,
            0x18.. => {
                let Some(q) = self.queue() else { return 0 };
                match offset {
                    0x18 => q.size as u32 | (q.vector as u32) << 16,
                    0x1A => q.vector as u32,
                    0x1C => q.enabled as u32,
                    0x1E => 0, // place of the notifications
                    0x20..=0x27 => part(q.desc, offset - 0x20),
                    0x28..=0x2F => part(q.avail, offset - 0x28),
                    0x30..=0x37 => part(q.used, offset - 0x30),
                    _ => 0,
                }
            }
            _ => 0,
        }
    }

    fn common_write(&mut self, offset: u64, len: usize, value: u32) {
        match offset {
            0x00 => self.device_feature_sel = value,
            0x08 => self.driver_feature_sel = value,
            0x0C if self.driver_feature_sel < 2 => {
                let half = 4 * self.driver_feature_sel as u64;
                self.driver_features = merge(self.driver_features, half, 4, value);
                self.features_changed();
            }
            0x10 => self.set_config_vector(value as u16),
            0x14 => self.set_status(value as u8),
            0x16 => self.queue_sel = value as u16,
            0x1A => self.set_queue_vector(value as u16),
            0x18.. => {
                let Some(q) = self.queue() else { return };
                match offset {
                    0x18 => {
                        let size = value as u16;
                        if size.is_power_of_two() && size <= QUEUE_SIZE {
                            q.size = size;
                        }
                    }
                    0x1C => q.enabled = value & 1 != 0,
                    0x20..=0x27 => q.desc = merge(q.desc, offset - 0x20, len, value),
                    0x28..=0x2F => q.avail = merge(q.avail, offset - 0x28, len, value),
                    0x30..=0x37 => q.used = merge(q.used, offset - 0x30, len, value),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn mmio_read(&mut self, offset: u64, data: &mut [u8]) {
        // 64-bit registers may be read in one go.
        for (i, chunk) in data.chunks_mut(4).enumerate() {
            let at = offset + 4 * i as u64;
            let n = chunk.len();
            let v = match at & !0xFFF {
                COMMON => self.common_read(at),
                ISR if at == ISR => self.take_isr() as u32,
                CONFIG => self.config_bytes((at - CONFIG) as usize, n),
                MSIX_TABLE => self.irq.msix.read_table(at - MSIX_TABLE),
                MSIX_PENDING if at == MSIX_PENDING => self.irq.msix.pending(),
                _ => 0,
            };
            chunk.copy_from_slice(&v.to_le_bytes()[..n]);
        }
    }

    fn mmio_write(&mut self, offset: u64, data: &[u8]) {
        for (i, chunk) in data.chunks(4).enumerate() {
            let at = offset + 4 * i as u64;
            let mut b = [0u8; 4];
            b[..chunk.len()].copy_from_slice(chunk);
            let v = u32::from_le_bytes(b);
            match at & !0xFFF {
                COMMON => self.common_write(at, chunk.len(), v),
                CONFIG => self.dev.write_config((at - CONFIG) as usize, v),
                NOTIFY => self.notify(v as u16 as usize),
                MSIX_TABLE => self.irq.msix.write_table(at - MSIX_TABLE, v),
                _ => {}
            }
        }
    }
}

/// Whether this write to BAR4 resets the device.
fn resets(offset: u64, data: &[u8]) -> bool {
    offset == COMMON + 0x14 && data[0] == 0
}

#[cfg(test)]
mod tests;
