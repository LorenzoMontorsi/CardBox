//! VGA register file (text modes) and text screen extraction.
//!
//! Video memory (0xA0000-0xBFFFF) is ordinary guest RAM: in text mode the
//! character/attribute pairs at 0xB8000 are read directly, which is all the
//! BIOS, boot loaders and the Linux text console need. Planar graphics
//! modes are not emulated yet.

use super::PortDevice;
use crate::memory::GuestMemory;
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Clone)]
pub struct VgaRegs {
    misc: u8,
    seq_index: u8,
    seq: [u8; 8],
    gc_index: u8,
    gc: [u8; 16],
    crtc_index: u8,
    crtc: [u8; 32],
    attr_index: u8,
    attr: [u8; 32],
    attr_flip: bool,
    dac_read: u16,
    dac_write: u16,
    pub dac: [u8; 768],
    pel_mask: u8,
}

impl Default for VgaRegs {
    fn default() -> Self {
        let mut r = VgaRegs {
            misc: 0x67,
            seq_index: 0,
            seq: [0x03, 0x00, 0x03, 0x00, 0x02, 0, 0, 0],
            gc_index: 0,
            gc: [0; 16],
            crtc_index: 0,
            crtc: [0; 32],
            attr_index: 0,
            attr: [0; 32],
            attr_flip: false,
            dac_read: 0,
            dac_write: 0,
            dac: [0; 768],
            pel_mask: 0xFF,
        };
        // 80x25 text: odd/even at B8000, 400 lines, 16-line characters.
        r.gc[6] = 0x0E;
        r.crtc[0x01] = 79;
        r.crtc[0x09] = 0x4F;
        r.crtc[0x12] = 0x8F;
        r.crtc[0x07] = 0x1F;
        r.crtc[0x0A] = 0x0D;
        r.crtc[0x0B] = 0x0E;
        r
    }
}

impl VgaRegs {
    /// The 16 text colours as 0xRRGGBB, through the attribute controller
    /// palette and the DAC (standard colours if the DAC was never loaded).
    pub fn text_palette(&self) -> [u32; 16] {
        const STANDARD: [u32; 16] = [
            0x000000, 0x0000AA, 0x00AA00, 0x00AAAA, 0xAA0000, 0xAA00AA, 0xAA5500, 0xAAAAAA,
            0x555555, 0x5555FF, 0x55FF55, 0x55FFFF, 0xFF5555, 0xFF55FF, 0xFFFF55, 0xFFFFFF,
        ];
        if self.dac.iter().all(|&v| v == 0) {
            return STANDARD;
        }
        let mut out = [0u32; 16];
        for (i, c) in out.iter_mut().enumerate() {
            let mut idx = (self.attr[i] & 0x3F) as usize;
            // Colour select register bits 2-3 give DAC index bits 6-7.
            idx |= ((self.attr[0x14] as usize >> 2) & 3) << 6;
            let x = |v: u8| ((v & 0x3F) as u32 * 255 / 63) as u32;
            *c = x(self.dac[idx * 3]) << 16
                | x(self.dac[idx * 3 + 1]) << 8
                | x(self.dac[idx * 3 + 2]);
        }
        out
    }

    /// Whether attribute bit 7 means blink (else bright background).
    pub fn blink_enabled(&self) -> bool {
        self.attr[0x10] & 0x08 != 0
    }
}

/// One screen of text: `cells[row * cols + col] = attribute << 8 | char`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextScreen {
    pub cols: usize,
    pub rows: usize,
    pub cells: Vec<u16>,
    pub cursor: Option<(usize, usize)>,
}

impl TextScreen {
    /// Plain text, trailing spaces trimmed (for logs and tests).
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        for r in 0..self.rows {
            let line: String = self.cells[r * self.cols..(r + 1) * self.cols]
                .iter()
                .map(|&c| cp437((c & 0xFF) as u8))
                .collect();
            out.push_str(line.trim_end());
            out.push('\n');
        }
        out
    }
}

/// Code page 437 to Unicode (box drawing etc. used by BIOS menus).
pub fn cp437(b: u8) -> char {
    const HIGH: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";
    match b {
        0 => ' ',
        0x20..=0x7E => b as char,
        0x80..=0xFF => HIGH.chars().nth((b - 0x80) as usize).unwrap_or('?'),
        _ => '·',
    }
}

#[derive(Clone)]
pub struct Vga {
    regs: Arc<Mutex<VgaRegs>>,
    start: Instant,
}

impl Default for Vga {
    fn default() -> Self {
        Self::new()
    }
}

impl Vga {
    pub fn new() -> Self {
        Vga {
            regs: Arc::new(Mutex::new(VgaRegs::default())),
            start: Instant::now(),
        }
    }

    pub fn regs(&self) -> VgaRegs {
        self.regs.lock().unwrap().clone()
    }

    /// Current text screen, or None in a graphics mode.
    pub fn text_screen(&self, mem: &GuestMemory) -> Option<TextScreen> {
        let r = self.regs.lock().unwrap();
        if r.gc[6] & 1 != 0 {
            return None;
        }
        let base: u64 = match (r.gc[6] >> 2) & 3 {
            2 => 0xB0000,
            3 => 0xB8000,
            _ => 0xA0000,
        };
        let cols = (r.crtc[0x01] as usize + 1).clamp(1, 132);
        let char_height = (r.crtc[0x09] as usize & 0x1F) + 1;
        let ov = r.crtc[0x07] as usize;
        let vde = (r.crtc[0x12] as usize | (ov & 0x02) << 7 | (ov & 0x40) << 3) + 1;
        let scan_doubling = if r.crtc[0x09] & 0x80 != 0 { 2 } else { 1 };
        let rows = (vde / (char_height * scan_doubling)).clamp(1, 60);
        let start = ((r.crtc[0x0C] as u64) << 8 | r.crtc[0x0D] as u64) * 2;
        let cursor_addr =
            ((r.crtc[0x0E] as usize) << 8 | r.crtc[0x0F] as usize).wrapping_sub(start as usize / 2);
        let cursor_on = r.crtc[0x0A] & 0x20 == 0;
        drop(r);
        let mut bytes = vec![0u8; cols * rows * 2];
        mem.read(base + start, &mut bytes);
        let cells = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let cursor = (cursor_on && cursor_addr < cols * rows)
            .then(|| (cursor_addr % cols, cursor_addr / cols));
        Some(TextScreen {
            cols,
            rows,
            cells,
            cursor,
        })
    }
}

impl PortDevice for Vga {
    /// Mapped with absolute ports as offsets (0x3B4-0x3DA).
    fn read(&mut self, port: u16, _: u8) -> u32 {
        let mut r = self.regs.lock().unwrap();
        let v = match port {
            0x3C0 => r.attr_index,
            0x3C1 => r.attr[(r.attr_index & 0x1F) as usize],
            0x3C2 => 0x10, // input status 0: switch sense
            0x3C4 => r.seq_index,
            0x3C5 => r.seq[(r.seq_index & 7) as usize],
            0x3C6 => r.pel_mask,
            0x3C7 => 0x00,
            0x3C8 => (r.dac_write / 3) as u8,
            0x3C9 => {
                let i = r.dac_read as usize % 768;
                r.dac_read = ((i + 1) % 768) as u16;
                r.dac[i]
            }
            0x3CC => r.misc,
            0x3CE => r.gc_index,
            0x3CF => r.gc[(r.gc_index & 0x0F) as usize],
            0x3B4 | 0x3D4 => r.crtc_index,
            0x3B5 | 0x3D5 => r.crtc[(r.crtc_index & 0x1F) as usize],
            0x3BA | 0x3DA => {
                r.attr_flip = false;
                // Fake retrace: 70 Hz frame, ~1.4 ms of vertical retrace.
                let us = self.start.elapsed().as_micros() as u64 % 14_286;
                let vretrace = us < 1_400;
                let hretrace = (us / 16) % 2 == 0;
                (vretrace as u8) << 3 | (hretrace || vretrace) as u8
            }
            _ => 0xFF,
        };
        v as u32
    }

    fn write(&mut self, port: u16, size: u8, value: u32) {
        let mut r = self.regs.lock().unwrap();
        let v = value as u8;
        match port {
            0x3C0 => {
                if r.attr_flip {
                    let i = (r.attr_index & 0x1F) as usize;
                    r.attr[i] = v;
                } else {
                    r.attr_index = v;
                }
                r.attr_flip = !r.attr_flip;
            }
            0x3C2 => r.misc = v,
            0x3C4 => {
                r.seq_index = v;
                if size == 2 {
                    let i = (v & 7) as usize;
                    r.seq[i] = (value >> 8) as u8;
                }
            }
            0x3C5 => {
                let i = (r.seq_index & 7) as usize;
                r.seq[i] = v;
            }
            0x3C6 => r.pel_mask = v,
            0x3C7 => r.dac_read = v as u16 * 3,
            0x3C8 => r.dac_write = v as u16 * 3,
            0x3C9 => {
                let i = r.dac_write as usize % 768;
                r.dac[i] = v & 0x3F;
                r.dac_write = ((i + 1) % 768) as u16;
            }
            0x3CE => {
                r.gc_index = v;
                if size == 2 {
                    let i = (v & 0x0F) as usize;
                    r.gc[i] = (value >> 8) as u8;
                }
            }
            0x3CF => {
                let i = (r.gc_index & 0x0F) as usize;
                r.gc[i] = v;
            }
            0x3B4 | 0x3D4 => {
                r.crtc_index = v;
                if size == 2 {
                    let i = (v & 0x1F) as usize;
                    r.crtc[i] = (value >> 8) as u8;
                }
            }
            0x3B5 | 0x3D5 => {
                let i = (r.crtc_index & 0x1F) as usize;
                r.crtc[i] = v;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_text_screen() {
        let mem = GuestMemory::new(1).unwrap();
        mem.write(0xB8000, &[b'O', 0x07, b'K', 0x07]);
        let mut vga = Vga::new();
        vga.write(0x3D4, 1, 0x0F);
        vga.write(0x3D5, 1, 2);
        let s = vga.text_screen(&mem).unwrap();
        assert_eq!((s.cols, s.rows), (80, 25));
        assert!(s.to_text().starts_with("OK\n"));
        assert_eq!(s.cursor, Some((2, 0)));
        assert_eq!(cp437(0xC9), '╔');
    }
}
