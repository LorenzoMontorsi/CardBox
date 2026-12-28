//! QEMU's firmware configuration interface in memory, as ARM machines have
//! it. The contents are those of the PC's (`devices/fwcfg.rs`).

use crate::devices::fwcfg::FwCfg;
use crate::devices::{MmioDevice, PortDevice};

pub const SIZE: u64 = 0x18;
const DATA: std::ops::Range<u64> = 0..8;
const SELECTOR: u64 = 8;

pub struct FwCfgMmio(pub FwCfg);

impl MmioDevice for FwCfgMmio {
    /// The data register returns the next bytes, in order, at any width.
    fn mmio_read(&mut self, offset: u64, data: &mut [u8]) {
        data.fill(0);
        if DATA.contains(&offset) {
            data.fill_with(|| self.0.read(1, 1) as u8);
        }
    }

    fn mmio_write(&mut self, offset: u64, data: &[u8]) {
        if let (SELECTOR, Some(key)) = (offset, data.first_chunk()) {
            self.0.write(0, 2, u16::from_be_bytes(*key) as u32);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature() {
        let mut f = FwCfgMmio(FwCfg::new(1 << 20, 1));
        f.mmio_write(SELECTOR, &0x0019u16.to_be_bytes());
        f.mmio_write(SELECTOR, &0u16.to_be_bytes());
        let mut b = [0; 3];
        f.mmio_read(0, &mut b);
        assert_eq!(&b, b"QEM");
        f.mmio_read(0, &mut b);
        assert_eq!(b, [b'U', 0, 0]);
    }
}
