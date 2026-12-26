//! Saved machine state ("Salva lo stato", snapshots of a running machine).
//!
//! A state file is a sequence of named sections: guest memory, each
//! vCPU, each device (by its position on the I/O bus or in the MMIO
//! list, which is the same for the same configuration). Device sections
//! hold the fields the device lists, encoded with postcard. Moments in
//! time are stored relative to the moment of saving, so timers resume
//! where they were.

use crate::{Result, VmmError};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::io::{Read, Write};
use std::time::{Duration, Instant};

const MAGIC: &[u8; 8] = b"CBSTATE1";

/// Encodes the state of one device.
#[derive(Default)]
pub struct StateWriter {
    buf: Vec<u8>,
    now: Option<Instant>,
}

impl StateWriter {
    pub fn new() -> Self {
        Self::at(Instant::now())
    }

    /// For a machine whose clocks stopped at `now`.
    pub fn at(now: Instant) -> Self {
        StateWriter {
            buf: Vec::new(),
            now: Some(now),
        }
    }

    pub fn put<T: Serialize + ?Sized>(&mut self, v: &T) {
        let out = std::mem::take(&mut self.buf);
        self.buf = postcard::to_extend(v, out).expect("state encoding");
    }

    /// A moment, relative to the time of saving.
    pub fn time(&mut self, t: Instant) {
        let now = *self.now.get_or_insert_with(Instant::now);
        let nanos: i64 = if t >= now {
            (t - now).as_nanos().min(i64::MAX as u128) as i64
        } else {
            -((now - t).as_nanos().min(i64::MAX as u128) as i64)
        };
        self.put(&nanos);
    }

    pub fn opt_time(&mut self, t: Option<Instant>) {
        self.put(&t.is_some());
        if let Some(t) = t {
            self.time(t);
        }
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }
}

/// Decodes the state of one device.
pub struct StateReader<'a> {
    data: &'a [u8],
    now: Instant,
}

impl<'a> StateReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self::at(data, Instant::now())
    }

    /// The saved moments become relative to `now`.
    pub fn at(data: &'a [u8], now: Instant) -> Self {
        StateReader { data, now }
    }

    /// Everything was read: a state saved before fields were added.
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    pub fn get<T: DeserializeOwned>(&mut self) -> Result<T> {
        let (v, rest) = postcard::take_from_bytes(self.data)
            .map_err(|e| VmmError::State(format!("corrupt device state: {e}")))?;
        self.data = rest;
        Ok(v)
    }

    /// Fills `out` with a byte array written by `put(&out[..])`.
    pub fn fill(&mut self, out: &mut [u8]) -> Result<()> {
        let v: Vec<u8> = self.get()?;
        if v.len() != out.len() {
            return Err(VmmError::State("device state of the wrong size".into()));
        }
        out.copy_from_slice(&v);
        Ok(())
    }

    pub fn time(&mut self) -> Result<Instant> {
        let nanos: i64 = self.get()?;
        Ok(if nanos >= 0 {
            self.now + Duration::from_nanos(nanos as u64)
        } else {
            self.now
                .checked_sub(Duration::from_nanos(nanos.unsigned_abs()))
                .unwrap_or(self.now)
        })
    }

    pub fn opt_time(&mut self) -> Result<Option<Instant>> {
        Ok(if self.get::<bool>()? {
            Some(self.time()?)
        } else {
            None
        })
    }
}

/// Saves the listed fields of `$s`, in order.
#[macro_export]
macro_rules! save_fields {
    ($w:expr, $s:expr; $($f:ident),* $(,)?) => { $( $w.put(&$s.$f); )* };
}

/// Loads the fields saved by [`save_fields`], in the same order.
#[macro_export]
macro_rules! load_fields {
    ($r:expr, $s:expr; $($f:ident),* $(,)?) => { $( $s.$f = $r.get()?; )* };
}

const PAGE: usize = 4096;

fn bad() -> VmmError {
    VmmError::State("not a CardBox saved state, or a damaged one".into())
}

/// Writes a state file: sections in sequence, then an end marker.
pub struct StateOut<W: Write> {
    w: W,
}

impl<W: Write> StateOut<W> {
    pub fn new(mut w: W) -> std::io::Result<Self> {
        w.write_all(MAGIC)?;
        Ok(StateOut { w })
    }

    fn header(&mut self, name: &str, len: u64) -> std::io::Result<()> {
        assert!(!name.is_empty() && name.len() <= 255);
        self.w.write_all(&[name.len() as u8])?;
        self.w.write_all(name.as_bytes())?;
        self.w.write_all(&len.to_le_bytes())
    }

    pub fn section(&mut self, name: &str, data: &[u8]) -> std::io::Result<()> {
        self.header(name, data.len() as u64)?;
        self.w.write_all(data)
    }

    /// Guest memory as 4 KiB pages; all-zero pages are left out.
    pub fn memory(&mut self, name: &str, mem: &[u8]) -> std::io::Result<()> {
        let pages: Vec<u32> = mem
            .chunks(PAGE)
            .enumerate()
            .filter(|(_, p)| p.iter().any(|&b| b != 0))
            .map(|(i, _)| i as u32)
            .collect();
        let len = 8 + pages
            .iter()
            .map(|&i| 4 + PAGE.min(mem.len() - i as usize * PAGE) as u64)
            .sum::<u64>();
        self.header(name, len)?;
        self.w.write_all(&(mem.len() as u64).to_le_bytes())?;
        for i in pages {
            let start = i as usize * PAGE;
            self.w.write_all(&i.to_le_bytes())?;
            self.w
                .write_all(&mem[start..(start + PAGE).min(mem.len())])?;
        }
        Ok(())
    }

    /// Guest memory like [`memory`](Self::memory), but the page stream is
    /// deflated: far fewer bytes reach the disk, which matters on a slow one
    /// (a few GB of RAM would take minutes uncompressed). The compressed
    /// bytes are gathered first so the section length is known; only the
    /// compressed output is held, never a second copy of the memory.
    pub fn memory_compressed(&mut self, name: &str, mem: &[u8]) -> std::io::Result<()> {
        use flate2::{Compression, write::ZlibEncoder};
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(&(mem.len() as u64).to_le_bytes())?;
        for (i, p) in mem.chunks(PAGE).enumerate() {
            if p.iter().any(|&b| b != 0) {
                enc.write_all(&(i as u32).to_le_bytes())?;
                enc.write_all(p)?;
            }
        }
        self.section(name, &enc.finish()?)
    }

    pub fn finish(mut self) -> std::io::Result<W> {
        self.w.write_all(&[0])?;
        self.w.flush()?;
        Ok(self.w)
    }
}

/// Reads a state file written by [`StateOut`].
pub struct StateIn<R: Read> {
    r: R,
    left: u64,
}

impl<R: Read> StateIn<R> {
    pub fn new(mut r: R) -> Result<Self> {
        let mut magic = [0u8; 8];
        r.read_exact(&mut magic).map_err(|_| bad())?;
        if &magic != MAGIC {
            return Err(bad());
        }
        Ok(StateIn { r, left: 0 })
    }

    /// The next section's name, or None at the end. The previous
    /// section must have been read.
    pub fn next_section(&mut self) -> Result<Option<String>> {
        if self.left != 0 {
            std::io::copy(&mut (&mut self.r).take(self.left), &mut std::io::sink())?;
        }
        let mut n = [0u8; 1];
        self.r.read_exact(&mut n).map_err(|_| bad())?;
        if n[0] == 0 {
            return Ok(None);
        }
        let mut name = vec![0u8; n[0] as usize];
        self.r.read_exact(&mut name).map_err(|_| bad())?;
        let mut len = [0u8; 8];
        self.r.read_exact(&mut len).map_err(|_| bad())?;
        self.left = u64::from_le_bytes(len);
        String::from_utf8(name).map(Some).map_err(|_| bad())
    }

    pub fn data(&mut self) -> Result<Vec<u8>> {
        if self.left > 64 << 20 {
            return Err(bad());
        }
        let mut v = vec![0u8; self.left as usize];
        self.r.read_exact(&mut v).map_err(|_| bad())?;
        self.left = 0;
        Ok(v)
    }

    /// Restores a [`StateOut::memory`] section into `mem` (same size).
    pub fn memory(&mut self, mem: &mut [u8]) -> Result<()> {
        let mut n8 = [0u8; 8];
        self.r.read_exact(&mut n8).map_err(|_| bad())?;
        if u64::from_le_bytes(n8) != mem.len() as u64 {
            return Err(VmmError::State(
                "memory size differs from the saved state".into(),
            ));
        }
        let mut left = self.left.checked_sub(8).ok_or_else(bad)?;
        mem.fill(0);
        while left > 0 {
            let mut n4 = [0u8; 4];
            self.r.read_exact(&mut n4).map_err(|_| bad())?;
            let start = u32::from_le_bytes(n4) as usize * PAGE;
            if start >= mem.len() {
                return Err(bad());
            }
            let end = (start + PAGE).min(mem.len());
            let len = (4 + end - start) as u64;
            if len > left {
                return Err(bad());
            }
            self.r.read_exact(&mut mem[start..end]).map_err(|_| bad())?;
            left -= len;
        }
        self.left = 0;
        Ok(())
    }

    /// Restores a [`StateOut::memory_compressed`] section into `mem`.
    pub fn memory_compressed(&mut self, mem: &mut [u8]) -> Result<()> {
        use flate2::read::ZlibDecoder;
        let mut src = (&mut self.r).take(self.left);
        {
            let mut dec = ZlibDecoder::new(&mut src);
            let mut n8 = [0u8; 8];
            dec.read_exact(&mut n8).map_err(|_| bad())?;
            if u64::from_le_bytes(n8) != mem.len() as u64 {
                return Err(VmmError::State(
                    "memory size differs from the saved state".into(),
                ));
            }
            mem.fill(0);
            loop {
                let mut n4 = [0u8; 4];
                match dec.read_exact(&mut n4) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                    Err(_) => return Err(bad()),
                }
                let start = u32::from_le_bytes(n4) as usize * PAGE;
                if start >= mem.len() {
                    return Err(bad());
                }
                let end = (start + PAGE).min(mem.len());
                dec.read_exact(&mut mem[start..end]).map_err(|_| bad())?;
            }
        }
        // Drop any bytes of the section the decoder did not need.
        std::io::copy(&mut src, &mut std::io::sink())?;
        self.left = 0;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_times_and_file_round_trip() {
        let mut w = StateWriter::new();
        w.put(&42u32);
        w.put(&[1u8, 2, 3][..]);
        let soon = Instant::now() + Duration::from_millis(500);
        w.time(soon);
        w.opt_time(None);
        let mut mem = vec![0u8; 3 * 4096 + 100];
        mem[5000] = 7;
        mem[3 * 4096 + 50] = 9;
        let mut out = StateOut::new(Vec::new()).unwrap();
        out.section("dev", &w.into_bytes()).unwrap();
        out.memory("mem", &mem).unwrap();
        out.section("skipped", &[1, 2, 3]).unwrap();
        let bytes = out.finish().unwrap();
        assert!(bytes.len() < 3 * 4096);

        let mut input = StateIn::new(&bytes[..]).unwrap();
        assert_eq!(input.next_section().unwrap().as_deref(), Some("dev"));
        let dev = input.data().unwrap();
        let mut r = StateReader::new(&dev);
        assert_eq!(r.get::<u32>().unwrap(), 42);
        let mut b = [0u8; 3];
        r.fill(&mut b).unwrap();
        assert_eq!(b, [1, 2, 3]);
        let t = r.time().unwrap();
        let left = t.saturating_duration_since(Instant::now());
        assert!(left > Duration::from_millis(300) && left <= Duration::from_millis(520));
        assert_eq!(r.opt_time().unwrap(), None);
        assert_eq!(input.next_section().unwrap().as_deref(), Some("mem"));
        let mut back = vec![1u8; mem.len()];
        input.memory(&mut back).unwrap();
        assert_eq!(back, mem);
        assert_eq!(input.next_section().unwrap().as_deref(), Some("skipped"));
        assert_eq!(input.next_section().unwrap(), None);
        assert!(StateIn::new(&b"CBSTATE0"[..]).is_err());
    }

    #[test]
    fn compressed_memory_round_trips_and_is_smaller() {
        // Non-zero but repetitive pages (like real guest memory) compress well.
        let mut mem = vec![0u8; 64 * 4096 + 77];
        for (i, b) in mem.iter_mut().enumerate() {
            if (8 * 4096..40 * 4096).contains(&i) {
                *b = (i % 17) as u8;
            }
        }
        mem[60 * 4096 + 10] = 0xAB;

        let mut out = StateOut::new(Vec::new()).unwrap();
        out.memory_compressed("memz.0", &mem).unwrap();
        let bytes = out.finish().unwrap();
        // Only the non-zero pages are kept, and then deflated.
        let raw_pages = (40 - 8 + 1) * (4 + 4096);
        assert!(bytes.len() < raw_pages / 2, "no real compression");

        let mut input = StateIn::new(&bytes[..]).unwrap();
        assert_eq!(input.next_section().unwrap().as_deref(), Some("memz.0"));
        let mut back = vec![0x55u8; mem.len()];
        input.memory_compressed(&mut back).unwrap();
        assert_eq!(back, mem);
        assert_eq!(input.next_section().unwrap(), None);
    }

    #[test]
    fn compressed_memory_rejects_a_size_mismatch() {
        let mem = vec![1u8; 4096];
        let mut out = StateOut::new(Vec::new()).unwrap();
        out.memory_compressed("memz.0", &mem).unwrap();
        let bytes = out.finish().unwrap();
        let mut input = StateIn::new(&bytes[..]).unwrap();
        input.next_section().unwrap();
        let mut back = vec![0u8; 8192];
        assert!(input.memory_compressed(&mut back).is_err());
    }
}
