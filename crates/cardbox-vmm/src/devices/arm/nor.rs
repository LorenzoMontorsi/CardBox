//! The flash chips that hold the UEFI variables: two 16-bit chips side by
//! side with the Intel command set, as on QEMU's `virt` board and as edk2's
//! ArmVirtQemu firmware expects.
//!
//! While the chips show their contents, the guest reads them as plain
//! read-only memory; writes are commands and always come here. During a
//! command the memory is hidden, so that reads (of the status) come here too.
//!
//! (`devices/flash.rs` is the single 8-bit chip of a PC.)

use crate::backend::hvf_arm::HostPages;
use crate::devices::MmioDevice;
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::ops::Range;
use std::sync::Arc;

pub const BLOCK: usize = 256 * 1024;
/// Largest buffered write, in 32-bit words.
const BUFFER: usize = 1024;

const READ_ID: u16 = 0x90;
const READY: u32 = 0x80;
const ERROR: u32 = 0x30;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    /// The contents are visible as memory.
    Array,
    /// Reads return the status.
    Status,
    Id,
    Erase,
    Lock,
    Program,
    /// Buffered write: the next word is the number of words, less one.
    BufferCount,
    /// Words still to come.
    BufferData(usize),
    BufferConfirm,
}

pub struct NorFlash {
    contents: Arc<HostPages>,
    /// Shows (true) or hides the contents as guest memory.
    show: Box<dyn FnMut(bool) + Send>,
    shown: bool,
    file: Option<File>,
    /// Changed since the file was last written.
    dirty: Option<Range<usize>>,
    state: State,
    status: u32,
    buffer: Vec<(usize, u32)>,
}

impl NorFlash {
    /// The contents start visible. Changes also go to `file`.
    pub fn new(
        contents: Arc<HostPages>,
        show: Box<dyn FnMut(bool) + Send>,
        file: Option<File>,
    ) -> Self {
        NorFlash {
            contents,
            show,
            shown: true,
            file,
            dirty: None,
            state: State::Array,
            status: READY,
            buffer: Vec::new(),
        }
    }

    fn enter(&mut self, state: State) {
        self.state = state;
        let array = state == State::Array;
        if array {
            self.write_back();
        }
        if array != self.shown {
            self.shown = array;
            (self.show)(array);
        }
    }

    fn write_back(&mut self) {
        let Some(range) = self.dirty.take() else {
            return;
        };
        let mut data = vec![0; range.len()];
        self.contents.read(range.start, &mut data);
        if let Some(f) = &mut self.file {
            let r = f
                .seek(SeekFrom::Start(range.start as u64))
                .and_then(|_| f.write_all(&data));
            if let Err(e) = r {
                log::error!("cannot write the UEFI variables: {e}");
            }
        }
    }

    fn store(&mut self, at: usize, data: &[u8]) {
        if !self.contents.write(at, data) {
            self.status |= ERROR;
            return;
        }
        let end = at + data.len();
        self.dirty = Some(match self.dirty.take() {
            Some(d) => d.start.min(at)..d.end.max(end),
            None => at..end,
        });
    }

    /// Programming can only clear bits; erasing sets them all.
    fn program(&mut self, at: usize, value: u32) {
        let mut old = [0; 4];
        self.contents.read(at, &mut old);
        self.store(at, &(u32::from_le_bytes(old) & value).to_le_bytes());
    }

    fn command(&mut self, command: u16) {
        let next = match command {
            0x20 => State::Erase,
            0x60 => State::Lock,
            0x10 | 0x40 => State::Program,
            0xE8 => State::BufferCount,
            0x70 => State::Status,
            READ_ID => State::Id,
            0x50 => {
                self.status = READY;
                // Reads go on returning what they did.
                return;
            }
            _ => State::Array, // 0xFF, or unknown
        };
        self.enter(next);
    }

    fn write_word(&mut self, at: usize, value: u32) {
        // Both chips get the same commands.
        let command = value as u16;
        match self.state {
            State::Array | State::Status | State::Id => self.command(command),
            State::Erase | State::Lock | State::BufferConfirm => {
                match (self.state, command) {
                    (State::Erase, 0xD0) => {
                        let block = at & !(BLOCK - 1);
                        self.store(block, &[0xFF; BLOCK]);
                    }
                    (State::Lock, _) => {} // blocks are never locked
                    (State::BufferConfirm, 0xD0) => {
                        for (at, value) in std::mem::take(&mut self.buffer) {
                            self.program(at, value);
                        }
                    }
                    _ => self.status |= ERROR,
                }
                self.enter(State::Status);
            }
            State::Program => {
                self.program(at, value);
                self.enter(State::Status);
            }
            State::BufferCount => {
                self.buffer.clear();
                let words = command as usize + 1;
                if words <= BUFFER {
                    self.enter(State::BufferData(words));
                } else {
                    self.status |= ERROR;
                    self.enter(State::Status);
                }
            }
            State::BufferData(left) => {
                self.buffer.push((at, value));
                self.enter(match left - 1 {
                    0 => State::BufferConfirm,
                    left => State::BufferData(left),
                });
            }
        }
    }

    fn read_word(&self, at: usize) -> u32 {
        let chip = match self.state {
            State::Array => {
                let mut b = [0; 4];
                self.contents.read(at, &mut b);
                return u32::from_le_bytes(b);
            }
            State::Id => match at / 4 & 0xFF {
                0 => 0x89, // Intel
                1 => 0x18,
                _ => 0, // not locked
            },
            _ => self.status,
        };
        chip << 16 | chip
    }
}

impl MmioDevice for NorFlash {
    fn mmio_read(&mut self, offset: u64, data: &mut [u8]) {
        for (i, b) in data.iter_mut().enumerate() {
            let at = offset as usize + i;
            *b = self.read_word(at & !3).to_le_bytes()[at & 3];
        }
    }

    fn mmio_write(&mut self, offset: u64, data: &[u8]) {
        // The firmware writes whole words; a narrower write is a command.
        for (i, chunk) in data.chunks(4).enumerate() {
            let mut b = [0; 4];
            b[..chunk.len()].copy_from_slice(chunk);
            self.write_word((offset as usize & !3) + 4 * i, u32::from_le_bytes(b));
        }
    }

    fn flush(&mut self) {
        self.write_back();
    }
}

impl Drop for NorFlash {
    fn drop(&mut self) {
        self.write_back();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn both(v: u32) -> [u8; 4] {
        (v << 16 | v).to_le_bytes()
    }

    fn read(f: &mut NorFlash, at: u64) -> [u8; 4] {
        let mut b = [0; 4];
        f.mmio_read(at, &mut b);
        b
    }

    #[test]
    fn erase_and_program_as_edk2_does() {
        let path = tempfile::NamedTempFile::new().unwrap();
        let old = vec![0x55; 2 * BLOCK];
        std::fs::write(path.path(), &old).unwrap();
        let file = File::options().write(true).open(path.path()).unwrap();
        let visible = Arc::new(AtomicBool::new(true));
        let v = visible.clone();
        let mut f = NorFlash::new(
            Arc::new(HostPages::new(&old).unwrap()),
            Box::new(move |show| v.store(show, Ordering::Relaxed)),
            Some(file),
        );
        let b = BLOCK as u64;
        f.mmio_write(b, &both(0x60)); // unlock
        f.mmio_write(b, &both(0xD0));
        f.mmio_write(b, &both(0x20)); // erase
        f.mmio_write(b, &both(0xD0));
        assert!(!visible.load(Ordering::Relaxed));
        assert_eq!(read(&mut f, b), both(0x80));
        f.mmio_write(b + 4, &both(0x40)); // program a word
        f.mmio_write(b + 4, &[1, 2, 3, 4]);
        f.mmio_write(b + 8, &both(0xE8)); // write two through the buffer
        assert_eq!(read(&mut f, b + 8), both(0x80));
        f.mmio_write(b + 8, &both(1));
        f.mmio_write(b + 8, &[5, 6, 7, 8]);
        f.mmio_write(b + 12, &[9, 10, 11, 12]);
        f.mmio_write(b + 8, &both(0xD0));
        assert_eq!(read(&mut f, b), both(0x80));
        f.mmio_write(b, &both(0xFF));
        assert!(visible.load(Ordering::Relaxed));

        let saved = std::fs::read(path.path()).unwrap();
        assert_eq!(saved[..BLOCK], old[..BLOCK]);
        assert_eq!(
            saved[BLOCK..BLOCK + 20],
            [
                255, 255, 255, 255, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 255, 255, 255, 255
            ]
        );
        assert_eq!(read(&mut f, b + 4), [1, 2, 3, 4]);
    }

    #[test]
    fn bad_sequences_report_an_error() {
        let pages = Arc::new(HostPages::new(&[0; BLOCK]).unwrap());
        let mut f = NorFlash::new(pages, Box::new(|_| {}), None);
        f.mmio_write(0, &both(0x20));
        f.mmio_write(0, &both(0x12));
        assert_eq!(read(&mut f, 0), both(READY | ERROR));
        f.mmio_write(0, &both(0x50));
        assert_eq!(read(&mut f, 0), both(READY));
        // Outside the chip.
        f.mmio_write(BLOCK as u64, &both(0x40));
        f.mmio_write(BLOCK as u64, &both(0));
        assert_eq!(read(&mut f, 0), both(READY | ERROR));
    }
}
