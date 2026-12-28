//! Emulated devices on the x86 I/O port bus.

use crate::Result;
use crate::state::{StateReader, StateWriter};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub mod acpi_pm;
pub mod ahci;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod arm;
pub mod ata;
pub mod battery;
pub mod chipset;
pub mod cmos;
pub mod debug_exit;
pub mod e1000;
pub mod flash;
pub mod fwcfg;
pub mod hda;
pub mod i8042;
pub mod ioapic;
pub mod keymap;
pub mod misc;
pub mod monitor;
pub mod pci;
pub mod pic;
pub mod pit;
pub mod serial;
pub mod tpm;
pub mod usb;
pub mod vga;
pub mod virtio;

/// A device decoded in guest-physical memory (a PCI memory BAR).
/// `offset` is relative to the start of the range.
pub trait MmioDevice: Send {
    fn mmio_read(&mut self, offset: u64, data: &mut [u8]);
    fn mmio_write(&mut self, offset: u64, data: &[u8]);

    /// Saves the device state (see [`PortDevice::save`]).
    fn save(&mut self, _w: &mut StateWriter) {}
    fn load(&mut self, _r: &mut StateReader) -> Result<()> {
        Ok(())
    }
    fn flush(&mut self) {}
    /// See [`PortDevice::paused_for`].
    fn paused_for(&mut self, _time: Duration) {}
}

/// A device occupying a range of I/O ports. `offset` is relative to the
/// start of the range; `size` is 1, 2 or 4 bytes.
pub trait PortDevice: Send {
    fn read(&mut self, offset: u16, size: u8) -> u32;
    fn write(&mut self, offset: u16, size: u8, value: u32);

    /// Saves the guest-visible state; stateless devices save nothing.
    fn save(&mut self, _w: &mut StateWriter) {}
    /// Restores what [`save`](Self::save) wrote.
    fn load(&mut self, _r: &mut StateReader) -> Result<()> {
        Ok(())
    }
    /// Writes cached data (disk images) to the host.
    fn flush(&mut self) {}
    /// The machine starts again after a pause that long, which the clocks
    /// of the guest must not see.
    fn paused_for(&mut self, _time: Duration) {}

    /// Repeated reads of `size` bytes each (`rep ins`), packed little
    /// endian into `out`. Devices with a data FIFO can copy it directly.
    fn read_bulk(&mut self, offset: u16, size: u8, out: &mut [u8]) {
        read_bulk_by_element(self, offset, size, out)
    }

    /// Repeated writes (`rep outs`).
    fn write_bulk(&mut self, offset: u16, size: u8, data: &[u8]) {
        for c in data.chunks(size as usize) {
            let mut v = [0u8; 4];
            v[..c.len()].copy_from_slice(c);
            self.write(offset, size, u32::from_le_bytes(v));
        }
    }
}

/// Default `read_bulk`: one `read` per element.
pub fn read_bulk_by_element<D: PortDevice + ?Sized>(
    dev: &mut D,
    offset: u16,
    size: u8,
    out: &mut [u8],
) {
    for c in out.chunks_mut(size as usize) {
        let v = dev.read(offset, size).to_le_bytes();
        let n = c.len();
        c.copy_from_slice(&v[..n]);
    }
}

struct Mapping {
    base: u16,
    len: u16,
    device: usize,
    /// Offset reported to the device for `base`.
    first_offset: u16,
}

/// Dispatches port accesses to devices. Unclaimed ports read as all ones
/// and ignore writes, like an empty ISA bus.
#[derive(Default)]
pub struct IoBus {
    devices: Vec<Box<dyn PortDevice>>,
    maps: Vec<Mapping>,
    dynamic: Vec<DynamicMapping>,
}

impl IoBus {
    /// The devices, in the order they were added (saved states).
    pub fn devices_mut(&mut self) -> impl Iterator<Item = &mut Box<dyn PortDevice>> {
        self.devices.iter_mut()
    }

    pub fn devices_len(&self) -> usize {
        self.devices.len()
    }
}

/// A port range whose base is programmed by the guest (a PCI I/O BAR):
/// 0 in `base` means not decoded.
struct DynamicMapping {
    base: Arc<AtomicU32>,
    len: u16,
    device: usize,
}

/// Shares a device between the bus and other parts of the machine.
pub struct Shared<T>(pub Arc<Mutex<T>>);

impl<T: PortDevice> PortDevice for Shared<T> {
    fn read(&mut self, offset: u16, size: u8) -> u32 {
        self.0.lock().unwrap().read(offset, size)
    }
    fn write(&mut self, offset: u16, size: u8, value: u32) {
        self.0.lock().unwrap().write(offset, size, value)
    }
    fn read_bulk(&mut self, offset: u16, size: u8, out: &mut [u8]) {
        self.0.lock().unwrap().read_bulk(offset, size, out)
    }
    fn write_bulk(&mut self, offset: u16, size: u8, data: &[u8]) {
        self.0.lock().unwrap().write_bulk(offset, size, data)
    }
    fn save(&mut self, w: &mut StateWriter) {
        self.0.lock().unwrap().save(w)
    }
    fn load(&mut self, r: &mut StateReader) -> Result<()> {
        self.0.lock().unwrap().load(r)
    }
    fn flush(&mut self) {
        self.0.lock().unwrap().flush()
    }
    fn paused_for(&mut self, time: Duration) {
        self.0.lock().unwrap().paused_for(time)
    }
}

pub fn size_mask(size: u8) -> u32 {
    match size {
        1 => 0xFF,
        2 => 0xFFFF,
        _ => 0xFFFF_FFFF,
    }
}

impl IoBus {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a device; returns its id for [`IoBus::map`].
    pub fn add(&mut self, device: Box<dyn PortDevice>) -> usize {
        self.devices.push(device);
        self.devices.len() - 1
    }

    pub fn map(&mut self, device: usize, base: u16, len: u16) {
        self.map_at(device, base, len, 0)
    }

    /// Maps `base..base+len` so the device sees offsets starting at `first_offset`.
    pub fn map_at(&mut self, device: usize, base: u16, len: u16, first_offset: u16) {
        assert!(device < self.devices.len());
        let end = base as u32 + len as u32;
        assert!(
            self.maps
                .iter()
                .all(|m| end <= m.base as u32 || base as u32 >= m.base as u32 + m.len as u32),
            "overlapping port range {base:#x}"
        );
        self.maps.push(Mapping {
            base,
            len,
            device,
            first_offset,
        });
    }

    /// Maps `len` ports of a device at a base the guest programs later.
    pub fn map_dynamic(&mut self, device: usize, len: u16, base: Arc<AtomicU32>) {
        self.dynamic.push(DynamicMapping { base, len, device });
    }

    fn find(&self, port: u16) -> Option<(usize, u16)> {
        self.maps
            .iter()
            .find(|m| port >= m.base && (port - m.base) < m.len)
            .map(|m| (m.device, port - m.base + m.first_offset))
            .or_else(|| {
                self.dynamic.iter().find_map(|m| {
                    let base = m.base.load(Ordering::Relaxed);
                    let p = port as u32;
                    (base != 0 && p >= base && p - base < m.len as u32)
                        .then(|| (m.device, (p - base) as u16))
                })
            })
    }

    pub fn read(&mut self, port: u16, size: u8) -> u32 {
        match self.find(port) {
            Some((d, off)) => self.devices[d].read(off, size) & size_mask(size),
            None => {
                log::trace!("unhandled in  port {port:#06x} size {size}");
                size_mask(size)
            }
        }
    }

    pub fn read_bulk(&mut self, port: u16, size: u8, out: &mut [u8]) {
        match self.find(port) {
            Some((d, off)) => self.devices[d].read_bulk(off, size, out),
            None => out.fill(0xFF),
        }
    }

    pub fn write_bulk(&mut self, port: u16, size: u8, data: &[u8]) {
        if let Some((d, off)) = self.find(port) {
            self.devices[d].write_bulk(off, size, data);
        }
    }

    pub fn write(&mut self, port: u16, size: u8, value: u32) {
        match self.find(port) {
            Some((d, off)) => self.devices[d].write(off, size, value & size_mask(size)),
            None => log::trace!("unhandled out port {port:#06x} size {size} value {value:#x}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo(u32);
    impl PortDevice for Echo {
        fn read(&mut self, offset: u16, _: u8) -> u32 {
            self.0 + offset as u32
        }
        fn write(&mut self, _: u16, _: u8, v: u32) {
            self.0 = v;
        }
    }

    #[test]
    fn dispatch() {
        let mut bus = IoBus::new();
        let d = bus.add(Box::new(Echo(0x10)));
        bus.map(d, 0x100, 4);
        assert_eq!(bus.read(0x102, 1), 0x12);
        assert_eq!(bus.read(0x104, 1), 0xFF);
        assert_eq!(bus.read(0x99, 2), 0xFFFF);
        bus.write(0x100, 1, 0x1234);
        assert_eq!(bus.read(0x100, 2), 0x34);
    }
}
