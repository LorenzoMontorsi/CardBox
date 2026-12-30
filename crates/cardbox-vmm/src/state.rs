//! Saved machine state ("Salva lo stato", snapshots of a running machine).
//!
//! A state file is a sequence of named sections: guest memory, each
//! vCPU, each device (by its position on the I/O bus or in the MMIO
//! list, which is the same for the same configuration). Device sections
//! hold the fields the device lists, encoded with postcard. Moments in
//! time are stored relative to the moment of saving, so timers resume
//! where they were.

use crate::{Result, VmmError};
use serde::de::DeserializeOwned;
use serde::Serialize;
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
/// How much memory is compressed at a time by one thread.
const BLOCK: usize = 4 << 20;
/// Name of the sections with the blocks of a [`StateOut::memory_compressed`].
const BLOCK_SECTION: &str = "block";
/// How the section before the blocks begins; versions up to 0.1.0 wrote all
/// the memory there, as one zlib stream, which begins with 0x78.
const BLOCKS_MAGIC: &[u8; 4] = b"CBMB";

/// Threads for the memory, which has the processors for itself: the machine
/// is stopped.
fn threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

/// The pages of `block` that are not all zero, each after its number, deflated.
fn pack(block: &[u8]) -> std::io::Result<Vec<u8>> {
    use flate2::{write::ZlibEncoder, Compression};
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
    for (i, p) in block.chunks(PAGE).enumerate() {
        if p.iter().any(|&b| b != 0) {
            enc.write_all(&(i as u32).to_le_bytes())?;
            enc.write_all(p)?;
        }
    }
    enc.finish()
}

/// Puts the pages written by [`pack`] back; the others become zero.
fn unpack(data: &[u8], block: &mut [u8]) -> Result<()> {
    let mut dec = flate2::read::ZlibDecoder::new(data);
    block.fill(0);
    let mut number = [0u8; 4];
    loop {
        // The end is only where a page would begin.
        if dec.read(&mut number[..1]).map_err(|_| bad())? == 0 {
            return Ok(());
        }
        dec.read_exact(&mut number[1..]).map_err(|_| bad())?;
        let page = block
            .chunks_mut(PAGE)
            .nth(u32::from_le_bytes(number) as usize)
            .ok_or_else(bad)?;
        dec.read_exact(page).map_err(|_| bad())?;
    }
}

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

    /// Guest memory in blocks, each deflated by itself: all the processors
    /// work at it, and the blocks reach the disk as they are ready, so little
    /// memory is needed. All-zero pages are left out. The section `name` tells
    /// how many blocks follow, in sections of their own, in any order.
    pub fn memory_compressed(&mut self, name: &str, mem: &[u8]) -> std::io::Result<()> {
        use std::sync::{atomic::AtomicUsize, atomic::Ordering, mpsc};
        let blocks = mem.len().div_ceil(BLOCK);
        let mut head = BLOCKS_MAGIC.to_vec();
        head.extend_from_slice(&(mem.len() as u64).to_le_bytes());
        head.extend_from_slice(&(blocks as u32).to_le_bytes());
        self.section(name, &head)?;
        let next = AtomicUsize::new(0);
        let threads = threads().min(blocks);
        std::thread::scope(|s| {
            let (ready, done) = mpsc::sync_channel(threads);
            for _ in 0..threads {
                let (ready, next) = (ready.clone(), &next);
                s.spawn(move || {
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(block) = mem.chunks(BLOCK).nth(i) else {
                            return;
                        };
                        // Nobody listens after an error on the disk.
                        if ready.send((i, pack(block))).is_err() {
                            return;
                        }
                    }
                });
            }
            drop(ready);
            for (i, data) in done {
                let data = data?;
                self.header(BLOCK_SECTION, 4 + data.len() as u64)?;
                self.w.write_all(&(i as u32).to_le_bytes())?;
                self.w.write_all(&data)?;
            }
            Ok(())
        })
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

    /// Restores a [`StateOut::memory_compressed`] section, and the blocks after
    /// it, into `mem`.
    pub fn memory_compressed(&mut self, mem: &mut [u8]) -> Result<()> {
        let mut magic = [0u8; 4];
        self.left = self.left.checked_sub(4).ok_or_else(bad)?;
        self.r.read_exact(&mut magic).map_err(|_| bad())?;
        if &magic == BLOCKS_MAGIC {
            self.memory_blocks(mem)
        } else {
            self.memory_stream(&magic, mem)
        }
    }

    fn memory_blocks(&mut self, mem: &mut [u8]) -> Result<()> {
        use std::sync::{mpsc, Mutex};
        let head = self.data()?;
        let blocks = mem.len().div_ceil(BLOCK);
        if head.len() != 12 {
            return Err(bad());
        }
        if head[..8] != (mem.len() as u64).to_le_bytes() {
            return Err(VmmError::State(
                "memory size differs from the saved state".into(),
            ));
        }
        if head[8..] != (blocks as u32).to_le_bytes() {
            return Err(bad());
        }
        let mut to: Vec<Option<&mut [u8]>> = mem.chunks_mut(BLOCK).map(Some).collect();
        let threads = threads().min(blocks);
        std::thread::scope(|s| {
            let (read, work) = mpsc::sync_channel::<(Vec<u8>, &mut [u8])>(threads);
            let work = std::sync::Arc::new(Mutex::new(work));
            let workers: Vec<_> = (0..threads)
                .map(|_| {
                    let work = work.clone();
                    s.spawn(move || loop {
                        let job = work.lock().unwrap_or_else(|e| e.into_inner()).recv();
                        let Ok((data, block)) = job else {
                            return Ok(());
                        };
                        unpack(&data[4..], block)?;
                    })
                })
                .collect();
            // With no worker left, there is nobody to send to.
            drop(work);
            let mut result = Ok(());
            for _ in 0..blocks {
                match self.block(&mut to) {
                    Ok(job) => {
                        // No worker is left: they tell why below.
                        if read.send(job).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        result = Err(e);
                        break;
                    }
                }
            }
            drop(read);
            for w in workers {
                let done: Result<()> = w.join().unwrap_or_else(|_| Err(bad()));
                result = result.and(done);
            }
            result
        })
    }

    /// The next block, and its place, which is taken out of `to`.
    fn block<'a>(&mut self, to: &mut [Option<&'a mut [u8]>]) -> Result<(Vec<u8>, &'a mut [u8])> {
        if self.next_section()?.as_deref() != Some(BLOCK_SECTION) {
            return Err(bad());
        }
        let data = self.data()?;
        let i = data.first_chunk().ok_or_else(bad)?;
        let place = to.get_mut(u32::from_le_bytes(*i) as usize);
        let place = place.and_then(Option::take).ok_or_else(bad)?;
        Ok((data, place))
    }

    /// The memory as versions up to 0.1.0 wrote it, after its first bytes.
    fn memory_stream(&mut self, start: &[u8], mem: &mut [u8]) -> Result<()> {
        use flate2::read::ZlibDecoder;
        let mut src = start.chain((&mut self.r).take(self.left));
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

    /// What version 0.1.0 saved can still be loaded.
    #[test]
    fn memory_as_one_stream_loads() {
        use flate2::{write::ZlibEncoder, Compression};
        let mut mem = vec![0u8; 9 * 4096 + 10];
        mem[2 * 4096 + 3] = 7;
        *mem.last_mut().unwrap() = 9;
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(&(mem.len() as u64).to_le_bytes()).unwrap();
        for i in [2usize, 9] {
            enc.write_all(&(i as u32).to_le_bytes()).unwrap();
            let end = ((i + 1) * 4096).min(mem.len());
            enc.write_all(&mem[i * 4096..end]).unwrap();
        }
        let mut out = StateOut::new(Vec::new()).unwrap();
        out.section("memz.0", &enc.finish().unwrap()).unwrap();
        out.section("after", &[1]).unwrap();
        let bytes = out.finish().unwrap();
        let mut input = StateIn::new(&bytes[..]).unwrap();
        assert_eq!(input.next_section().unwrap().as_deref(), Some("memz.0"));
        let mut back = vec![0x55u8; mem.len()];
        input.memory_compressed(&mut back).unwrap();
        assert!(back == mem);
        assert_eq!(input.next_section().unwrap().as_deref(), Some("after"));
    }

    #[test]
    fn blocks_of_memory_round_trip() {
        // Some blocks full of noise, some empty, the last one not whole.
        let mut mem = vec![0u8; 5 * BLOCK + 4096 + 77];
        let mut x = 1u32;
        for b in &mut mem[BLOCK + 5000..3 * BLOCK] {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *b = (x >> 24) as u8;
        }
        *mem.last_mut().unwrap() = 0xAB;
        for len in [mem.len(), 2 * BLOCK, 100, 0] {
            let mem = &mem[..len];
            let mut out = StateOut::new(Vec::new()).unwrap();
            out.memory_compressed("memp.0", mem).unwrap();
            out.section("after", &[1]).unwrap();
            let bytes = out.finish().unwrap();
            let load = |bytes: &[u8], back: &mut [u8]| {
                let mut input = StateIn::new(bytes)?;
                assert_eq!(input.next_section()?.as_deref(), Some("memp.0"));
                input.memory_compressed(back)?;
                input.next_section()
            };
            let mut back = vec![0x55u8; len];
            assert_eq!(load(&bytes, &mut back).unwrap().as_deref(), Some("after"));
            assert!(back == mem);
            assert!(load(&bytes, &mut vec![0; len + 1]).is_err());
            // Cut short, or damaged: an error, and it does not wait forever.
            if len > 0 {
                assert!(load(&bytes[..bytes.len() - 20], &mut back).is_err());
                let mut bytes = bytes.clone();
                let middle = bytes.len() / 2;
                bytes[middle] ^= 0xFF;
                assert!(load(&bytes, &mut back).is_err());
            }
        }
    }

    #[test]
    fn a_full_disk_is_an_error() {
        struct Full(usize);
        impl Write for Full {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0 = self
                    .0
                    .checked_sub(b.len())
                    .ok_or(std::io::ErrorKind::StorageFull)?;
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mem = vec![1u8; 40 * BLOCK];
        let mut out = StateOut::new(Full(100_000)).unwrap();
        let error = out.memory_compressed("memp.0", &mem).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::StorageFull);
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
