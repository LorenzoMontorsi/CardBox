//! QEMU's firmware configuration interface in memory, as ARM machines have
//! it. The contents are those of the PC's (`devices/fwcfg.rs`), but here the
//! firmware can also ask for copies to and from memory, and write one file.

use crate::devices::arm::ramfb::RamFb;
use crate::devices::fwcfg::FwCfg;
use crate::devices::{MmioDevice, PortDevice};
use crate::memory::GuestMemory;
use std::sync::Arc;

pub const SIZE: u64 = 0x18;
const DATA: std::ops::Range<u64> = 0..8;
const SELECTOR: u64 = 8;
const DMA: u64 = 16;
const DMA_LOW: u64 = 20;

const ID: u16 = 1;
/// The interface has the traditional registers and the copies.
const ID_VALUE: [u8; 4] = [3, 0, 0, 0];
const FILE_DIR: u16 = 0x19;
const RAMFB: &str = "etc/ramfb";

const DMA_ERROR: u32 = 1 << 0;
const DMA_READ: u32 = 1 << 1;
const DMA_SKIP: u32 = 1 << 2;
const DMA_SELECT: u32 = 1 << 3;
const DMA_WRITE: u32 = 1 << 4;

pub struct FwCfgMmio {
    items: FwCfg,
    mem: Arc<GuestMemory>,
    selected: u16,
    /// Position in the item ID, which is not taken from `items`.
    id_offset: usize,
    dma_high: u32,
    /// The screen and the selector of its file.
    ramfb: Option<(RamFb, u16)>,
}

impl FwCfgMmio {
    /// With `ramfb` the firmware can put a screen in memory.
    pub fn new(mut items: FwCfg, mem: Arc<GuestMemory>, ramfb: Option<RamFb>) -> Self {
        if ramfb.is_some() {
            items.add_file(RAMFB, vec![0; RamFb::CONFIG_SIZE]);
        }
        let mut f = FwCfgMmio {
            items,
            mem,
            selected: 0,
            id_offset: 0,
            dma_high: 0,
            ramfb: None,
        };
        f.ramfb = ramfb.and_then(|r| Some((r, f.selector(RAMFB)?)));
        f
    }

    /// Finds a file in the directory, as the guest does.
    fn selector(&mut self, name: &str) -> Option<u16> {
        self.select(FILE_DIR);
        let mut count = [0; 4];
        self.read(&mut count);
        (0..u32::from_be_bytes(count)).find_map(|_| {
            let mut e = [0; 64];
            self.read(&mut e);
            let end = e[8..].iter().position(|&c| c == 0)?;
            (&e[8..8 + end] == name.as_bytes()).then(|| u16::from_be_bytes([e[4], e[5]]))
        })
    }

    fn select(&mut self, key: u16) {
        self.selected = key;
        self.id_offset = 0;
        self.items.write(0, 2, key as u32);
    }

    fn read(&mut self, data: &mut [u8]) {
        for b in data {
            *b = if self.selected == ID {
                self.id_offset += 1;
                ID_VALUE.get(self.id_offset - 1).copied().unwrap_or(0)
            } else {
                self.items.read(1, 1) as u8
            };
        }
    }

    /// Runs the request at `at`: flags, length and address, big-endian.
    fn dma(&mut self, at: u64) {
        let mut request = [0; 16];
        if !self.mem.read(at, &mut request) {
            log::warn!("fw_cfg: no request at {at:#x}");
            return;
        }
        let control = u32::from_be_bytes(*request.first_chunk().unwrap());
        let len = u32::from_be_bytes(*request[4..].first_chunk().unwrap());
        let address = u64::from_be_bytes(*request[8..].first_chunk().unwrap());
        if control & DMA_SELECT != 0 {
            self.select((control >> 16) as u16);
        }
        let ok = if control & (DMA_READ | DMA_SKIP) != 0 {
            self.copy_out((control & DMA_READ != 0).then_some(address), len)
        } else if control & DMA_WRITE != 0 {
            self.copy_in(address, len as usize)
        } else {
            true
        };
        let result = if ok { 0 } else { DMA_ERROR };
        self.mem.write(at, &result.to_be_bytes());
    }

    /// Reads `len` bytes into memory, or skips them.
    fn copy_out(&mut self, address: Option<u64>, len: u32) -> bool {
        // No item is larger; a longer request is not worth the time.
        if len > 16 << 20 {
            return false;
        }
        let mut data = vec![0; len as usize];
        self.read(&mut data);
        address.is_none_or(|a| self.mem.write(a, &data))
    }

    fn copy_in(&mut self, address: u64, len: usize) -> bool {
        let mut config = [0; RamFb::CONFIG_SIZE];
        match &self.ramfb {
            Some((ramfb, key)) if *key == self.selected && len == config.len() => {
                self.mem.read(address, &mut config) && ramfb.configure(&config)
            }
            _ => false,
        }
    }
}

impl MmioDevice for FwCfgMmio {
    /// The data register returns the next bytes, in order, at any width.
    fn mmio_read(&mut self, offset: u64, data: &mut [u8]) {
        data.fill(0);
        if DATA.contains(&offset) {
            self.read(data);
        } else if let Some(signature) = offset
            .checked_sub(DMA)
            .and_then(|at| b"QEMU CFG".get(at as usize..))
        {
            let n = data.len().min(signature.len());
            data[..n].copy_from_slice(&signature[..n]);
        }
    }

    fn mmio_write(&mut self, offset: u64, data: &[u8]) {
        match offset {
            SELECTOR => {
                if let Some(key) = data.first_chunk() {
                    self.select(u16::from_be_bytes(*key));
                }
            }
            DMA => {
                if let Some(address) = data.first_chunk() {
                    self.dma(u64::from_be_bytes(*address));
                } else if let Some(high) = data.first_chunk() {
                    self.dma_high = u32::from_be_bytes(*high);
                }
            }
            DMA_LOW => {
                if let Some(low) = data.first_chunk() {
                    let high = std::mem::take(&mut self.dma_high) as u64;
                    self.dma(high << 32 | u32::from_be_bytes(*low) as u64);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature() {
        let mem = Arc::new(GuestMemory::new(1).unwrap());
        let mut f = FwCfgMmio::new(FwCfg::new(1 << 20, 1), mem, None);
        f.mmio_write(SELECTOR, &0x0019u16.to_be_bytes());
        f.mmio_write(SELECTOR, &0u16.to_be_bytes());
        let mut b = [0; 3];
        f.mmio_read(0, &mut b);
        assert_eq!(&b, b"QEM");
        f.mmio_read(0, &mut b);
        assert_eq!(b, [b'U', 0, 0]);
    }

    #[test]
    fn copies() {
        let mem = Arc::new(GuestMemory::new(1).unwrap());
        let ramfb = RamFb::new(mem.clone());
        let mut f = FwCfgMmio::new(FwCfg::new(1 << 20, 1), mem.clone(), Some(ramfb.clone()));
        let mut request = |control: u32, len: u32| {
            mem.write(0x1000, &control.to_be_bytes());
            mem.write(0x1004, &len.to_be_bytes());
            mem.write(0x1008, &0x2000u64.to_be_bytes());
            f.mmio_write(DMA, &0u32.to_be_bytes());
            f.mmio_write(DMA_LOW, &0x1000u32.to_be_bytes());
            let mut result = [0; 4];
            mem.read(0x1000, &mut result);
            u32::from_be_bytes(result)
        };
        assert_eq!(request(DMA_SELECT | DMA_READ, 4), 0);
        let mut b = [0; 4];
        mem.read(0x2000, &mut b);
        assert_eq!(&b, b"QEMU");
        assert_eq!(request(DMA_WRITE, 28), DMA_ERROR, "not the file");

        // A 2x1 screen at 0x3000: red, blue.
        let words = [0, 0x3000, u32::from_le_bytes(*b"XR24"), 0, 2, 1, 8];
        let config: Vec<u8> = words.iter().flat_map(|w| w.to_be_bytes()).collect();
        mem.write(0x2000, &config);
        mem.write(0x3000, &[0, 0, 0xFF, 0, 0xFF, 0, 0, 0]);
        // The first file added.
        assert_eq!(request(0x20 << 16 | DMA_SELECT | DMA_WRITE, 28), 0);
        let mut rgb = Vec::new();
        assert_eq!(ramfb.render(&mut rgb), Some((2, 1)));
        assert_eq!(rgb, [0xFF, 0, 0, 0, 0, 0xFF]);
    }
}
