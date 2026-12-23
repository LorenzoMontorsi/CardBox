//! Emulated devices on the x86 I/O port bus.

pub mod ata;
pub mod chipset;
pub mod cmos;
pub mod debug_exit;
pub mod fwcfg;
pub mod i8042;
pub mod misc;
pub mod pic;
pub mod pit;
pub mod serial;
pub mod vga;

/// A device occupying a range of I/O ports. `offset` is relative to the
/// start of the range; `size` is 1, 2 or 4 bytes.
pub trait PortDevice: Send {
    fn read(&mut self, offset: u16, size: u8) -> u32;
    fn write(&mut self, offset: u16, size: u8, value: u32);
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

    fn find(&self, port: u16) -> Option<(usize, u16)> {
        self.maps
            .iter()
            .find(|m| port >= m.base && (port - m.base) < m.len)
            .map(|m| (m.device, port - m.base + m.first_offset))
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
