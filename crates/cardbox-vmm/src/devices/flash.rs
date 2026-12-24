//! Parallel NOR flash with the Intel command set (CFI 0001, 8 bits wide,
//! 4 KiB blocks): the UEFI variable store. In read-array mode the guest
//! reads the chip as plain (read-only) memory; a write is a command, and
//! until the chip is back in read-array mode the memory is unmapped so
//! that reads reach the device too.
//!
//! The contents live in a [`GuestMemory`] region and are written through
//! to a host file, so the variables survive power off.

use super::MmioDevice;
use crate::memory::{GuestMemory, RegionId};
use crate::state::{StateReader, StateWriter};
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::ops::Range;
use std::sync::Arc;

pub const BLOCK: usize = 4096;
const READY: u8 = 0x80;
const ERROR: u8 = 0x30;
/// Largest buffered write.
const BUFFER: usize = 2048;

const READ_ARRAY: u8 = 0xFF;
const READ_ID: u8 = 0x90;
const READ_CFI: u8 = 0x98;

pub struct Flash {
    mem: Arc<GuestMemory>,
    region: RegionId,
    gpa: u64,
    size: usize,
    file: Option<File>,
    /// Changed since the file was last written.
    dirty: Option<Range<usize>>,
    /// Last command; READ_ARRAY while the memory is mapped.
    command: u8,
    /// Bus cycle within the command (0: waiting for a command).
    cycle: u8,
    status: u8,
    /// Buffered write: bytes still to come and those received.
    remaining: u32,
    pending: Vec<(u32, u8)>,
}

impl Flash {
    /// `region` holds the contents and is mapped at `gpa`; changes go to
    /// `file` as well.
    pub fn new(mem: Arc<GuestMemory>, region: RegionId, gpa: u64, file: Option<File>) -> Self {
        let size = mem.region(region).size as usize;
        Flash {
            mem,
            region,
            gpa,
            size,
            file,
            dirty: None,
            command: READ_ARRAY,
            cycle: 0,
            status: READY,
            remaining: 0,
            pending: Vec::new(),
        }
    }

    fn bytes(&self, range: Range<usize>) -> Vec<u8> {
        assert!(range.start <= range.end && range.end <= self.size);
        let mut v = vec![0u8; range.len()];
        // SAFETY: inside the region, which is `size` bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(
                self.mem.region(self.region).host_ptr().add(range.start),
                v.as_mut_ptr(),
                v.len(),
            );
        }
        v
    }

    fn store(&mut self, off: usize, data: &[u8]) {
        let end = off + data.len();
        if end > self.size {
            self.status |= ERROR;
            return;
        }
        // SAFETY: range checked.
        unsafe {
            std::ptr::copy_nonoverlapping(
                data.as_ptr(),
                self.mem.region(self.region).host_ptr().add(off),
                data.len(),
            );
        }
        self.dirty = Some(match self.dirty.take() {
            Some(d) => d.start.min(off)..d.end.max(end),
            None => off..end,
        });
    }

    fn write_back(&mut self) {
        let Some(range) = self.dirty.take() else {
            return;
        };
        let data = self.bytes(range.clone());
        if let Some(f) = &mut self.file {
            let r = f
                .seek(SeekFrom::Start(range.start as u64))
                .and_then(|_| f.write_all(&data));
            if let Err(e) = r {
                log::error!("cannot write the UEFI variables: {e}");
            }
        }
    }

    /// Enters the mode of `command`: only read-array maps the memory.
    fn set_mode(&mut self, command: u8) {
        self.command = command;
        self.cycle = 0;
        let array = command == READ_ARRAY;
        self.mem.relocate(self.region, array.then_some(self.gpa));
        if array {
            self.write_back();
        }
    }

    fn start(&mut self, command: u8) {
        match command {
            // Program, block erase, lock bits, buffered write.
            0x10 | 0x40 | 0x20 | 0x28 | 0x60 | 0xE8 => {
                self.set_mode(command);
                self.cycle = 1;
                if command == 0xE8 {
                    self.status |= READY;
                }
            }
            0x50 => {
                self.status = 0;
                self.set_mode(READ_ARRAY);
            }
            0x70 | READ_ID | READ_CFI => self.set_mode(command),
            _ => self.set_mode(READ_ARRAY),
        }
    }

    fn done(&mut self) {
        self.status |= READY;
        self.cycle = 0; // reads return the status until the next command
    }
}

impl MmioDevice for Flash {
    fn mmio_read(&mut self, offset: u64, data: &mut [u8]) {
        let off = offset as usize;
        match self.command {
            READ_ARRAY => {
                let end = (off + data.len()).min(self.size);
                let v = self.bytes(off.min(end)..end);
                data.fill(0xFF);
                data[..v.len()].copy_from_slice(&v);
            }
            READ_ID => {
                data.fill(0);
                data[0] = match off & 0xFF {
                    0 => 0x89, // Intel
                    1 => 0x18,
                    _ => 0, // not locked
                };
            }
            READ_CFI => {
                for (i, b) in data.iter_mut().enumerate() {
                    *b = cfi((off + i) & 0xFF, self.size);
                }
            }
            _ => {
                data.fill(0);
                data[0] = self.status;
            }
        }
    }

    fn mmio_write(&mut self, offset: u64, data: &[u8]) {
        let off = offset as usize;
        let value = data[0];
        match (self.cycle, self.command) {
            (0, _) => self.start(value),
            (1, 0x10 | 0x40) => {
                self.store(off, data);
                self.done();
            }
            (1, 0x20 | 0x28) if value == 0xD0 => {
                let block = off & !(BLOCK - 1);
                self.store(block, &[0xFF; BLOCK]);
                self.done();
            }
            (1, 0x60) if matches!(value, 0x01 | 0xD0) => self.done(),
            (1, 0xE8) => {
                self.remaining = value as u32 + 1;
                self.pending.clear();
                self.cycle = 2;
            }
            (2, 0xE8) => {
                for (i, b) in data.iter().enumerate() {
                    if self.pending.len() < BUFFER {
                        self.pending.push(((off + i) as u32, *b));
                    }
                }
                self.remaining -= 1;
                if self.remaining == 0 {
                    self.cycle = 3;
                }
            }
            (3, 0xE8) if value == 0xD0 => {
                for (o, b) in std::mem::take(&mut self.pending) {
                    self.store(o as usize, &[b]);
                }
                self.done();
            }
            _ => {
                if value != READ_ARRAY {
                    self.status |= ERROR; // command sequence error
                }
                self.set_mode(READ_ARRAY);
            }
        }
    }

    fn save(&mut self, w: &mut StateWriter) {
        crate::save_fields!(w, self; command, cycle, status, remaining, pending);
    }

    fn load(&mut self, r: &mut StateReader) -> crate::Result<()> {
        crate::load_fields!(r, self; command, cycle, status, remaining, pending);
        let cycle = self.cycle;
        // The file follows the restored contents.
        self.dirty = Some(0..self.size);
        self.write_back();
        self.set_mode(self.command);
        self.cycle = cycle;
        Ok(())
    }

    fn flush(&mut self) {
        self.write_back();
    }
}

/// Common Flash Interface query data.
fn cfi(off: usize, size: usize) -> u8 {
    let blocks = (size / BLOCK - 1) as u32;
    match off {
        0x10 => b'Q',
        0x11 => b'R',
        0x12 => b'Y',
        0x13 => 0x01, // Intel extended command set
        0x15 => 0x31, // extended table
        0x1B => 0x45, // Vcc 4.5-5.5 V
        0x1C => 0x55,
        0x1F => 0x07, // timings
        0x20 => 0x07,
        0x21 => 0x0A,
        0x23..=0x25 => 0x04,
        0x27 => size.next_power_of_two().trailing_zeros() as u8,
        0x2A => 8, // 256-byte write buffer
        0x2C => 1, // one erase region
        0x2D => blocks as u8,
        0x2E => (blocks >> 8) as u8,
        0x2F => (BLOCK >> 8) as u8,
        0x30 => (BLOCK >> 16) as u8,
        0x31 => b'P',
        0x32 => b'R',
        0x33 => b'I',
        0x34 => b'1',
        0x35 => b'0',
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GPA: u64 = 0xFFC0_0000;

    fn flash(file: Option<File>) -> (Arc<GuestMemory>, Flash) {
        let mut mem = GuestMemory::new(2).unwrap();
        let id = mem.add_flash(GPA, 4 * BLOCK as u64).unwrap();
        mem.load(GPA, &[0xAA; 4 * BLOCK]);
        let mem = Arc::new(mem);
        (mem.clone(), Flash::new(mem, id, GPA, file))
    }

    fn read(f: &mut Flash, off: u64) -> u8 {
        let mut b = [0];
        f.mmio_read(off, &mut b);
        b[0]
    }

    #[test]
    fn detection_as_ovmf_does_it() {
        let (mem, mut f) = flash(None);
        f.mmio_write(0, &[0x50]);
        assert_eq!(mem.read_u8(GPA), 0xAA, "not RAM: the array reads back");
        f.mmio_write(0, &[0x70]);
        assert!(!mem.is_mapped(GPA, 1), "reads trap in status mode");
        assert_eq!(read(&mut f, 0), 0x00, "cleared status: flash");
        f.mmio_write(0, &[0xFF]);
        assert_eq!(mem.read_u8(GPA), 0xAA);
    }

    #[test]
    fn program_and_erase_reach_the_file() {
        let path = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(path.path(), [0xAA; 4 * BLOCK]).unwrap();
        let file = File::options().write(true).open(path.path()).unwrap();
        let (mem, mut f) = flash(Some(file));
        // Erase block 1, then program two bytes of it.
        f.mmio_write(BLOCK as u64 + 5, &[0x20]);
        f.mmio_write(BLOCK as u64 + 5, &[0xD0]);
        assert_eq!(read(&mut f, 0), READY);
        for (o, v) in [(10u64, 0x12), (11, 0xFF)] {
            f.mmio_write(BLOCK as u64 + o, &[0x10]);
            f.mmio_write(BLOCK as u64 + o, &[v]);
        }
        // Buffered write of three bytes in block 2.
        let b2 = 2 * BLOCK as u64;
        f.mmio_write(b2, &[0xE8]);
        f.mmio_write(b2, &[2]);
        for i in 0..3 {
            f.mmio_write(b2 + i, &[i as u8]);
        }
        f.mmio_write(b2, &[0xD0]);
        f.mmio_write(0, &[0xFF]);

        let mut want = vec![0xAA; 4 * BLOCK];
        want[BLOCK..2 * BLOCK].fill(0xFF);
        want[BLOCK + 10] = 0x12;
        want[2 * BLOCK..2 * BLOCK + 3].copy_from_slice(&[0, 1, 2]);
        let mut now = vec![0; 4 * BLOCK];
        assert!(mem.read(GPA, &mut now));
        assert_eq!(now, want);
        assert_eq!(std::fs::read(path.path()).unwrap(), want);
    }

    #[test]
    fn state_in_the_middle_of_a_command() {
        let (_, mut f) = flash(None);
        f.mmio_write(3, &[0x40]);
        let mut w = StateWriter::new();
        f.save(&mut w);
        let bytes = w.into_bytes();
        let (mem, mut g) = flash(None);
        g.load(&mut StateReader::new(&bytes)).unwrap();
        assert!(!mem.is_mapped(GPA, 1));
        g.mmio_write(3, &[0x55]);
        g.mmio_write(0, &[0xFF]);
        assert_eq!(mem.read_u8(GPA + 3), 0x55);
    }
}
