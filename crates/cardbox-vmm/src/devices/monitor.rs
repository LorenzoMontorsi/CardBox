//! BAR2 of the standard VGA, laid out as QEMU's: the EDID of the monitor
//! (which tells firmware and drivers the resolution to use), the VGA ports
//! and the VBE registers.

use super::vga::{DISPI_PORT, Vga};
use super::{MmioDevice, PortDevice};
use cardbox_core::Resolution;

pub const SIZE: u32 = 0x1000;

const EDID_AREA: usize = 0x400;
const VGA_PORTS: usize = 0x400; // 0x3C0-0x3DF
const VBE_REGISTERS: usize = 0x500; // 16 bits each
const VBE_COUNT: usize = 11;
const EXTENDED: usize = 0x600; // size of this block, framebuffer byte order
const LITTLE_ENDIAN: u32 = 0x1E1E_1E1E;

pub struct VgaRegisters {
    vga: Vga,
    edid: [u8; 128],
}

impl VgaRegisters {
    pub fn new(vga: Vga, resolution: Resolution) -> Self {
        VgaRegisters {
            vga,
            edid: edid(resolution),
        }
    }

    /// One VBE register, leaving the index of the ports as it was.
    fn vbe(&mut self, index: usize, write: Option<u16>) -> u16 {
        let old = self.vga.read(DISPI_PORT, 2);
        self.vga.write(DISPI_PORT, 2, index as u32);
        let v = match write {
            Some(v) => {
                self.vga.write(DISPI_PORT + 1, 2, v as u32);
                v
            }
            None => self.vga.read(DISPI_PORT + 1, 2) as u16,
        };
        self.vga.write(DISPI_PORT, 2, old);
        v
    }
}

impl MmioDevice for VgaRegisters {
    fn mmio_read(&mut self, offset: u64, data: &mut [u8]) {
        let start = offset as usize;
        let mut at = start;
        while at < start + data.len() {
            let i = at - start;
            match at {
                0..EDID_AREA => data[i] = self.edid.get(at).copied().unwrap_or(0),
                VGA_PORTS..0x420 => {
                    data[i] = self.vga.read(0x3C0 + (at - VGA_PORTS) as u16, 1) as u8
                }
                VBE_REGISTERS..0x600 if (at - VBE_REGISTERS) / 2 < VBE_COUNT => {
                    let v = self.vbe((at - VBE_REGISTERS) / 2, None).to_le_bytes();
                    data[i] = v[at & 1];
                    if at & 1 == 0 && i + 1 < data.len() {
                        data[i + 1] = v[1];
                        at += 1;
                    }
                }
                EXTENDED..0x608 => {
                    let v = (8 | (LITTLE_ENDIAN as u64) << 32).to_le_bytes();
                    data[i] = v[at - EXTENDED];
                }
                _ => data[i] = 0,
            }
            at += 1;
        }
    }

    fn mmio_write(&mut self, offset: u64, data: &[u8]) {
        let at = offset as usize;
        if (VGA_PORTS..0x420).contains(&at) {
            for (i, b) in data.iter().enumerate().take(0x420 - at) {
                let port = 0x3C0 + (at - VGA_PORTS + i) as u16;
                self.vga.write(port, 1, *b as u32);
            }
        } else if at >= VBE_REGISTERS && at & 1 == 0 {
            for (i, v) in data.chunks(2).enumerate() {
                let index = (at - VBE_REGISTERS) / 2 + i;
                if let ([lo, hi], true) = (v, index < VBE_COUNT) {
                    self.vbe(index, Some(u16::from_le_bytes([*lo, *hi])));
                }
            }
        }
    }
}

/// The EDID 1.4 block of a digital monitor whose native resolution is `r`
/// at 60 Hz (CVT reduced blanking), with the usual smaller ones.
pub(super) fn edid(r: Resolution) -> [u8; 128] {
    let (w, h) = (r.width as u32, r.height as u32);
    let mut e = [0u8; 128];
    e[1..7].fill(0xFF);
    e[8..10].copy_from_slice(&[0x0C, 0x58]); // manufacturer "CBX"
    e[10] = 1; // product
    e[16..20].copy_from_slice(&[1, 36, 1, 4]); // made in 2026, EDID 1.4
    e[20] = 0xA5; // digital, 8 bits per colour, DisplayPort
    let mm = |pixels: u32| pixels * 254 / 960; // 96 dots per inch
    e[21] = mm(w).div_ceil(10).min(255) as u8;
    e[22] = mm(h).div_ceil(10).min(255) as u8;
    e[23] = 120; // gamma 2.2
    e[24] = 0x06; // sRGB, the first timing is the native one
    e[25..35].copy_from_slice(&[0xEE, 0x91, 0xA3, 0x54, 0x4C, 0x99, 0x26, 0x0F, 0x50, 0x54]);
    e[35] = 0x21; // 640x480, 800x600
    e[36] = 0x08; // 1024x768
    let mut standard = [[1u8, 1]; 8];
    let sizes = [
        (1920, 0xC0), // 16:9
        (1680, 0x00), // 16:10
        (1600, 0xC0),
        (1440, 0x00),
        (1280, 0xC0),
        (1280, 0x00),
    ];
    let fitting = sizes.iter().filter(|(x, _)| *x <= w);
    for (s, (x, aspect)) in standard.iter_mut().zip(fitting) {
        *s = [(x / 8 - 31) as u8, *aspect]; // 60 Hz
    }
    e[38..54].copy_from_slice(standard.as_flattened());

    // The native timing.
    let (hblank, hfront, hsync) = (160, 48, 32);
    let (vfront, vsync) = (3, 6);
    let vblank = (h * 3 / 100).max(vfront + vsync + 6);
    let clock = (w + hblank) * (h + vblank) * 60 / 10_000; // 10 kHz units
    let t = &mut e[54..72];
    t[..2].copy_from_slice(&(clock as u16).to_le_bytes());
    t[2] = w as u8;
    t[3] = hblank as u8;
    t[4] = (w >> 8 << 4 | hblank >> 8) as u8;
    t[5] = h as u8;
    t[6] = vblank as u8;
    t[7] = (h >> 8 << 4 | vblank >> 8) as u8;
    t[8] = hfront as u8;
    t[9] = hsync as u8;
    t[10] = (vfront << 4 | vsync) as u8;
    t[12] = mm(w) as u8;
    t[13] = mm(h) as u8;
    t[14] = (mm(w) >> 8 << 4 | mm(h) >> 8) as u8;
    t[17] = 0x1A; // digital separate sync, positive horizontal

    // Range limits, name and an unused descriptor.
    e[75] = 0xFD;
    e[77..90].copy_from_slice(&[
        50, 75, 15, 160, 66, 1, b'\n', b' ', b' ', b' ', b' ', b' ', b' ',
    ]);
    e[93] = 0xFC;
    e[95..108].copy_from_slice(b"CardBox\n     ");
    e[111] = 0x10;
    let sum = e.iter().fold(0u8, |a, b| a.wrapping_add(*b));
    e[127] = sum.wrapping_neg();
    e
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edid_names_the_resolution() {
        for (width, height) in [(1280, 800), (1920, 1080), (3840, 2160)] {
            let e = edid(Resolution { width, height });
            assert_eq!(e.iter().fold(0u8, |a, b| a.wrapping_add(*b)), 0);
            // As OVMF and Linux read it.
            assert_eq!(e[56] as u16 | (e[58] as u16 & 0xF0) << 4, width);
            assert_eq!(e[59] as u16 | (e[61] as u16 & 0xF0) << 4, height);
            let clock = u16::from_le_bytes([e[54], e[55]]) as u32 * 10_000;
            let total = (width as u32 + 160) * (height as u32 + e[60] as u32);
            assert!((59..=60).contains(&(clock / total)), "{}", clock / total);
        }
    }

    #[test]
    fn registers_reach_the_card() {
        let mut m = VgaRegisters::new(Vga::new(), Resolution::DEFAULT);
        m.mmio_write(0x502, &1024u16.to_le_bytes());
        m.mmio_write(0x504, &768u16.to_le_bytes());
        let mut b = [0; 4];
        m.mmio_read(0x502, &mut b);
        assert_eq!(b, [0, 4, 0, 3]);
        m.mmio_read(0x604, &mut b);
        assert_eq!(u32::from_le_bytes(b), LITTLE_ENDIAN);
        m.mmio_read(0, &mut b);
        assert_eq!(b, [0, 0xFF, 0xFF, 0xFF]);
    }
}
