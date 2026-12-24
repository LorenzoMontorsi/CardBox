//! The standard VGA of Bochs/QEMU: VGA registers, the Bochs VBE "dispi"
//! extension (ports 0x1CE/0x1CF) and video RAM behind PCI BAR0, which
//! SeaVGABIOS (`vgabios-stdvga.bin`) and drivers such as Linux bochs-drm
//! program directly.
//!
//! The legacy window (0xA0000-0xBFFFF) is ordinary guest RAM: in text mode
//! the character/attribute pairs at 0xB8000 are read directly, and the
//! chained 256-colour modes (13h) are linear there. VBE modes draw from
//! video RAM, which the guest maps wherever it places BAR0 (a movable
//! memory region, so guest writes never trap). Planar 16-colour modes and
//! the banked VBE window are not emulated yet.

use super::PortDevice;
use crate::memory::{GuestMemory, RegionId};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Video RAM size (as QEMU's default `vgamem_mb=16`).
pub const VRAM_SIZE: u32 = 16 << 20;
/// Bochs VBE index port; the data port follows it.
pub const DISPI_PORT: u16 = 0x1CE;

/// Bochs VBE register indices.
mod dispi {
    pub const ID: usize = 0;
    pub const XRES: usize = 1;
    pub const YRES: usize = 2;
    pub const BPP: usize = 3;
    pub const ENABLE: usize = 4;
    pub const BANK: usize = 5;
    pub const VIRT_WIDTH: usize = 6;
    pub const VIRT_HEIGHT: usize = 7;
    pub const X_OFFSET: usize = 8;
    pub const Y_OFFSET: usize = 9;
    pub const VIDEO_MEMORY_64K: usize = 10;
    pub const COUNT: usize = 11;

    pub const ENABLED: u16 = 0x01;
    pub const GETCAPS: u16 = 0x02;
    pub const DAC_8BIT: u16 = 0x20;
    pub const NOCLEARMEM: u16 = 0x80;

    pub const ID5: u16 = 0xB0C5;
    pub const MAX_XRES: u16 = 16000;
    pub const MAX_YRES: u16 = 12000;
    pub const MAX_BPP: u16 = 32;
}

/// A graphics mode being displayed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GraphicsMode {
    pub width: usize,
    pub height: usize,
    /// 8 (palette), 15, 16, 24 or 32.
    pub bpp: u16,
    /// Bytes between lines.
    pub pitch: usize,
    /// Byte offset of the first pixel in its memory.
    start: u64,
    /// Video RAM (VBE) or the legacy window in guest RAM (VGA).
    vram: bool,
}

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
    vbe_index: u16,
    vbe: [u16; dispi::COUNT],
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
            vbe_index: 0,
            vbe: [0; dispi::COUNT],
        };
        r.vbe[dispi::ID] = dispi::ID5;
        r.vbe[dispi::XRES] = 640;
        r.vbe[dispi::YRES] = 480;
        r.vbe[dispi::BPP] = 8;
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

    fn vbe_enabled(&self) -> bool {
        self.vbe[dispi::ENABLE] & dispi::ENABLED != 0
    }

    /// 0xRRGGBB of DAC entry `i` (6 or 8 bits per component).
    fn dac_rgb(&self, i: u8) -> [u8; 3] {
        let i = (i & self.pel_mask) as usize * 3;
        let c = &self.dac[i..i + 3];
        if self.vbe[dispi::ENABLE] & dispi::DAC_8BIT != 0 {
            [c[0], c[1], c[2]]
        } else {
            let x = |v: u8| (v & 0x3F) << 2 | (v & 0x3F) >> 4;
            [x(c[0]), x(c[1]), x(c[2])]
        }
    }

    /// Keeps the VBE registers consistent, as QEMU's `vbe_fixup_regs`.
    fn vbe_fixup(&mut self, vram: u32) {
        use dispi::*;
        if !self.vbe_enabled() {
            return;
        }
        let r = &mut self.vbe;
        let bits: u32 = match r[BPP] {
            4 | 8 | 16 | 24 | 32 => r[BPP] as u32,
            15 => 16,
            _ => {
                r[BPP] = 8;
                8
            }
        };
        r[XRES] = (r[XRES] & !7).clamp(8, MAX_XRES);
        r[VIRT_WIDTH] = (r[VIRT_WIDTH] & !7).min(MAX_XRES).max(r[XRES]);
        let line = r[VIRT_WIDTH] as u32 * bits / 8;
        let max_y = (vram / line).min(u16::MAX as u32) as u16;
        r[YRES] = r[YRES].clamp(1, MAX_YRES).min(max_y);
        r[X_OFFSET] = r[X_OFFSET].min(MAX_XRES);
        r[Y_OFFSET] = r[Y_OFFSET].min(MAX_YRES);
        let yres = r[YRES] as u32;
        let fits = |x: u16, y: u16| (x as u32 * bits / 8 + y as u32 * line) + yres * line <= vram;
        if !fits(r[X_OFFSET], r[Y_OFFSET]) {
            r[Y_OFFSET] = 0;
            if !fits(r[X_OFFSET], 0) {
                r[X_OFFSET] = 0;
            }
        }
        r[VIRT_HEIGHT] = max_y;
    }

    /// The graphics mode shown, or None in text mode (or a graphics mode
    /// not emulated yet).
    pub fn graphics_mode(&self) -> Option<GraphicsMode> {
        use dispi::*;
        if self.vbe_enabled() {
            let r = &self.vbe;
            let bpp = r[BPP];
            if bpp == 4 {
                return None;
            }
            let bytes = (bpp as usize).div_ceil(8);
            let pitch = r[VIRT_WIDTH] as usize * bytes;
            return Some(GraphicsMode {
                width: r[XRES] as usize,
                height: r[YRES] as usize,
                bpp,
                pitch,
                start: (r[Y_OFFSET] as usize * pitch + r[X_OFFSET] as usize * bytes) as u64,
                vram: true,
            });
        }
        // VGA graphics, chained 256 colours (mode 13h and relatives).
        if self.gc[6] & 1 == 0 || self.gc[5] & 0x40 == 0 || self.seq[4] & 0x08 == 0 {
            return None;
        }
        let ov = self.crtc[0x07] as usize;
        let vde = (self.crtc[0x12] as usize | (ov & 0x02) << 7 | (ov & 0x40) << 3) + 1;
        let mut lines_per_row = (self.crtc[0x09] as usize & 0x1F) + 1;
        if self.crtc[0x09] & 0x80 != 0 {
            lines_per_row *= 2;
        }
        let base: u64 = match (self.gc[6] >> 2) & 3 {
            2 => 0xB0000,
            3 => 0xB8000,
            _ => 0xA0000,
        };
        let start = ((self.crtc[0x0C] as u64) << 8 | self.crtc[0x0D] as u64) * 4;
        Some(GraphicsMode {
            width: ((self.crtc[0x01] as usize + 1) * 4).max(1),
            height: (vde / lines_per_row).max(1),
            bpp: 8,
            pitch: self.crtc[0x13] as usize * 8,
            start: base + start,
            vram: false,
        })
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

/// Video RAM: a movable guest memory region (mapped at PCI BAR0).
#[derive(Clone)]
pub struct Vram {
    mem: Arc<GuestMemory>,
    id: RegionId,
}

impl Vram {
    pub fn new(mem: Arc<GuestMemory>, id: RegionId) -> Self {
        Vram { mem, id }
    }

    fn size(&self) -> u32 {
        self.mem.region(self.id).size as u32
    }

    fn read(&self, off: u64, buf: &mut [u8]) {
        let r = self.mem.region(self.id);
        let n = (r.size.saturating_sub(off) as usize).min(buf.len());
        // SAFETY: in bounds; the guest may write concurrently, which can at
        // worst tear a frame.
        unsafe {
            std::ptr::copy_nonoverlapping(r.host_ptr().add(off as usize), buf.as_mut_ptr(), n)
        };
        buf[n..].fill(0);
    }

    fn clear(&self, len: usize) {
        let r = self.mem.region(self.id);
        // SAFETY: in bounds.
        unsafe { std::ptr::write_bytes(r.host_ptr(), 0, len.min(r.size as usize)) };
    }
}

#[derive(Clone)]
pub struct Vga {
    regs: Arc<Mutex<VgaRegs>>,
    start: Instant,
    vram: Option<Vram>,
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
            vram: None,
        }
    }

    /// A VGA with video RAM (and so VBE modes).
    pub fn with_vram(vram: Vram) -> Self {
        Vga {
            vram: Some(vram),
            ..Vga::new()
        }
    }

    fn vram_size(&self) -> u32 {
        self.vram.as_ref().map_or(0, Vram::size)
    }

    /// Draws the current graphics mode as RGB (3 bytes a pixel) into `out`
    /// and returns the mode, or None in text mode.
    pub fn render(&self, mem: &GuestMemory, out: &mut Vec<u8>) -> Option<GraphicsMode> {
        let r = self.regs.lock().unwrap();
        let mode = r.graphics_mode()?;
        let palette: Vec<[u8; 3]> = if mode.bpp == 8 {
            (0..=255).map(|i| r.dac_rgb(i)).collect()
        } else {
            Vec::new()
        };
        drop(r);
        let bytes = (mode.bpp as usize).div_ceil(8);
        let mut line = vec![0u8; mode.width * bytes];
        out.clear();
        out.reserve(mode.width * mode.height * 3);
        for y in 0..mode.height {
            let addr = mode.start + (y * mode.pitch) as u64;
            if mode.vram {
                match &self.vram {
                    Some(v) => v.read(addr, &mut line),
                    None => line.fill(0),
                }
            } else if !mem.read(addr, &mut line) {
                line.fill(0);
            }
            match mode.bpp {
                8 => out.extend(line.iter().flat_map(|&i| palette[i as usize])),
                15 | 16 => {
                    for p in line.chunks_exact(2) {
                        let v = u16::from_le_bytes([p[0], p[1]]) as u32;
                        let (r, g, b) = if mode.bpp == 15 {
                            ((v >> 10) & 31, (v >> 5) & 31, v & 31)
                        } else {
                            ((v >> 11) & 31, ((v >> 5) & 63) >> 1, v & 31)
                        };
                        let x = |c: u32| (c << 3 | c >> 2) as u8;
                        let g8 = if mode.bpp == 16 {
                            let g6 = (v >> 5) & 63;
                            (g6 << 2 | g6 >> 4) as u8
                        } else {
                            x(g)
                        };
                        out.extend([x(r), g8, x(b)]);
                    }
                }
                24 => out.extend(line.chunks_exact(3).flat_map(|p| [p[2], p[1], p[0]])),
                _ => out.extend(line.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0]])),
            }
        }
        Some(mode)
    }

    pub fn regs(&self) -> VgaRegs {
        self.regs.lock().unwrap().clone()
    }

    /// Current text screen, or None in a graphics mode.
    pub fn text_screen(&self, mem: &GuestMemory) -> Option<TextScreen> {
        let r = self.regs.lock().unwrap();
        if r.gc[6] & 1 != 0 || r.vbe_enabled() {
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
            0x1CE => r.vbe_index as u32 as u8,
            0x1CF | 0x1D0 => {
                use dispi::*;
                let i = r.vbe_index as usize;
                let caps = r.vbe[ENABLE] & GETCAPS != 0;
                let v = match i {
                    XRES if caps => MAX_XRES,
                    YRES if caps => MAX_YRES,
                    BPP if caps => MAX_BPP,
                    VIDEO_MEMORY_64K => (self.vram_size() >> 16) as u16,
                    _ => r.vbe.get(i).copied().unwrap_or(0),
                };
                return v as u32;
            }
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
                r.dac[i] = if r.vbe[dispi::ENABLE] & dispi::DAC_8BIT != 0 {
                    v
                } else {
                    v & 0x3F
                };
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
            0x1CE => r.vbe_index = value as u16,
            0x1CF | 0x1D0 => {
                drop(r);
                self.dispi_write(value as u16);
            }
            _ => {}
        }
    }
}

impl Vga {
    fn dispi_write(&mut self, v: u16) {
        use dispi::*;
        let vram = self.vram_size();
        let mut r = self.regs.lock().unwrap();
        let i = r.vbe_index as usize;
        match i {
            ID => {
                if (0xB0C0..=ID5).contains(&v) {
                    r.vbe[ID] = v;
                }
            }
            XRES | YRES | BPP | BANK | VIRT_WIDTH | X_OFFSET | Y_OFFSET => {
                r.vbe[i] = v;
                r.vbe_fixup(vram);
            }
            ENABLE => {
                if vram == 0 {
                    r.vbe[ENABLE] = v & GETCAPS;
                    return;
                }
                let switching_on = v & ENABLED != 0 && !r.vbe_enabled();
                r.vbe[ENABLE] = v;
                if switching_on {
                    r.vbe[VIRT_WIDTH] = r.vbe[XRES];
                    r.vbe[X_OFFSET] = 0;
                    r.vbe[Y_OFFSET] = 0;
                    r.vbe_fixup(vram);
                    if v & NOCLEARMEM == 0 {
                        let bits = if r.vbe[BPP] == 15 {
                            16
                        } else {
                            r.vbe[BPP] as usize
                        };
                        let len = r.vbe[VIRT_WIDTH] as usize * bits / 8 * r.vbe[YRES] as usize;
                        drop(r);
                        if let Some(v) = &self.vram {
                            v.clear(len);
                        }
                        return;
                    }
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

    fn dispi(vga: &mut Vga, index: u16, value: u16) {
        vga.write(DISPI_PORT, 2, index as u32);
        vga.write(DISPI_PORT + 1, 2, value as u32);
    }

    fn dispi_read(vga: &mut Vga, index: u16) -> u16 {
        vga.write(DISPI_PORT, 2, index as u32);
        vga.read(DISPI_PORT + 1, 2) as u16
    }

    #[test]
    fn vbe_linear_framebuffer() {
        let mut mem = GuestMemory::new(1).unwrap();
        let id = mem.add_movable(VRAM_SIZE as u64).unwrap();
        let mem = Arc::new(mem);
        assert!(mem.relocate(id, Some(0xE000_0000)));
        let mut vga = Vga::with_vram(Vram::new(mem.clone(), id));
        assert_eq!(dispi_read(&mut vga, 0), 0xB0C5);
        assert_eq!(dispi_read(&mut vga, 10), 256, "16 MiB in 64 KiB units");
        dispi(&mut vga, 4, 0x02); // GETCAPS
        assert_eq!(dispi_read(&mut vga, 1), 16000);
        dispi(&mut vga, 4, 0);
        dispi(&mut vga, 1, 800);
        dispi(&mut vga, 2, 600);
        dispi(&mut vga, 3, 32);
        dispi(&mut vga, 4, 0x41); // enabled, LFB
        assert_eq!(vga.text_screen(&mem), None);
        assert_eq!(dispi_read(&mut vga, 6), 800);
        assert_eq!(dispi_read(&mut vga, 7) as u32, VRAM_SIZE / 3200);
        // Pixel (1, 1) in BGRX, written as the guest would, at BAR0.
        mem.write(0xE000_0000 + 3200 + 4, &[0x30, 0x20, 0x10, 0]);
        let mut rgb = Vec::new();
        let mode = vga.render(&mem, &mut rgb).unwrap();
        assert_eq!((mode.width, mode.height, mode.bpp), (800, 600, 32));
        assert_eq!(&rgb[(800 + 1) * 3..(800 + 2) * 3], &[0x10, 0x20, 0x30]);
        // Panning: start one line lower.
        dispi(&mut vga, 9, 1);
        vga.render(&mem, &mut rgb).unwrap();
        assert_eq!(&rgb[3..6], &[0x10, 0x20, 0x30]);
        // 8 bpp through the DAC (6-bit).
        dispi(&mut vga, 4, 0);
        dispi(&mut vga, 3, 8);
        dispi(&mut vga, 4, 0xC1); // keep memory
        vga.write(0x3C8, 1, 5);
        for c in [63, 0, 32] {
            vga.write(0x3C9, 1, c);
        }
        mem.write(0xE000_0000, &[5]);
        vga.render(&mem, &mut rgb).unwrap();
        assert_eq!(&rgb[..3], &[0xFF, 0, 0x82]);
        dispi(&mut vga, 4, 0);
        assert!(vga.render(&mem, &mut rgb).is_none(), "back to text mode");
    }

    #[test]
    fn vga_mode_13h() {
        let mem = GuestMemory::new(1).unwrap();
        let mut vga = Vga::new();
        let out = |vga: &mut Vga, port: u16, idx: u8, v: u8| {
            vga.write(port, 2, (v as u32) << 8 | idx as u32)
        };
        out(&mut vga, 0x3C4, 4, 0x0E); // chain 4
        out(&mut vga, 0x3CE, 5, 0x40); // 256-colour shift
        out(&mut vga, 0x3CE, 6, 0x05); // graphics, A0000 64K
        out(&mut vga, 0x3D4, 0x09, 0x41);
        out(&mut vga, 0x3D4, 0x13, 0x28);
        out(&mut vga, 0x3D4, 0x14, 0x40);
        mem.write(0xA0000 + 321, &[1]);
        vga.write(0x3C8, 1, 1);
        for c in [0, 63, 0] {
            vga.write(0x3C9, 1, c);
        }
        let mut rgb = Vec::new();
        let m = vga.render(&mem, &mut rgb).unwrap();
        assert_eq!((m.width, m.height), (320, 200));
        assert_eq!(&rgb[321 * 3..322 * 3], &[0, 0xFF, 0]);
    }
}
