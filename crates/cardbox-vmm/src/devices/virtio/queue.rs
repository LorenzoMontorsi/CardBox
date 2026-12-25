//! Split virtqueues: the rings the driver and the device share in guest
//! memory.

use crate::memory::GuestMemory;
use std::sync::atomic::{Ordering, fence};

/// Entries of a queue on the legacy interface, where the driver cannot
/// choose (SeaBIOS accepts at most 128).
pub const LEGACY_QUEUE_SIZE: u16 = 128;
/// Entries of a queue on the modern interface, unless the driver asks for
/// fewer.
pub const QUEUE_SIZE: u16 = 256;

pub const DESC_NEXT: u16 = 1;
pub const DESC_WRITE: u16 = 2;
pub const DESC_INDIRECT: u16 = 4;

/// A descriptor chain taken from the available ring.
pub struct Chain {
    pub head: u16,
    /// (guest address, length, device-writable)
    parts: Vec<(u64, u32, bool)>,
}

impl Chain {
    /// Everything the device may read, concatenated.
    pub fn readable(&self, mem: &GuestMemory) -> Vec<u8> {
        let mut out = Vec::new();
        for &(addr, len, w) in &self.parts {
            if !w {
                let start = out.len();
                out.resize(start + len as usize, 0);
                mem.read(addr, &mut out[start..]);
            }
        }
        out
    }

    pub fn writable_len(&self) -> usize {
        self.parts
            .iter()
            .filter(|p| p.2)
            .map(|p| p.1 as usize)
            .sum()
    }

    /// Writes `data` across the writable parts; returns the bytes written.
    pub fn write(&self, mem: &GuestMemory, mut data: &[u8]) -> usize {
        let mut written = 0;
        for &(addr, len, w) in &self.parts {
            if !w || data.is_empty() {
                continue;
            }
            let n = (len as usize).min(data.len());
            mem.write(addr, &data[..n]);
            data = &data[n..];
            written += n;
        }
        written
    }
}

pub struct Queue {
    /// Descriptor table, available ring and used ring.
    pub desc: u64,
    pub avail: u64,
    pub used: u64,
    pub size: u16,
    pub enabled: bool,
    pub last_avail: u16,
    /// MSI-X vector of its interrupts.
    pub vector: u16,
    /// VIRTIO_F_EVENT_IDX: each side says at which index it wants to hear
    /// from the other.
    pub event_idx: bool,
    /// The used index at the last interrupt considered.
    pub signalled: u16,
}

impl Default for Queue {
    fn default() -> Self {
        Queue {
            desc: 0,
            avail: 0,
            used: 0,
            size: QUEUE_SIZE,
            enabled: false,
            last_avail: 0,
            vector: super::NO_VECTOR,
            event_idx: false,
            signalled: 0,
        }
    }
}

fn read16(mem: &GuestMemory, at: u64) -> u16 {
    let mut b = [0u8; 2];
    mem.read(at, &mut b);
    u16::from_le_bytes(b)
}

impl Queue {
    /// Places the queue as the legacy interface does: the descriptor table
    /// at page `pfn`, the available ring, then (at the next page) the used
    /// ring. 0 disables it.
    pub fn set_pfn(&mut self, pfn: u32) {
        let size = LEGACY_QUEUE_SIZE;
        self.desc = (pfn as u64) << 12;
        self.avail = self.desc + 16 * size as u64;
        self.used = (self.avail + 6 + 2 * size as u64 + 4095) & !4095;
        self.size = size;
        self.enabled = pfn != 0;
        self.last_avail = 0;
        self.signalled = 0;
    }

    pub fn pfn(&self) -> u32 {
        (self.desc >> 12) as u32
    }

    /// Takes the next available chain.
    pub fn pop(&mut self, mem: &GuestMemory) -> Option<Chain> {
        if !self.enabled {
            return None;
        }
        if read16(mem, self.avail + 2) == self.last_avail {
            if !self.event_idx {
                return None;
            }
            // Ask to hear about the next one, then look again: the driver
            // may have added it before reading the request.
            let event = self.used + 4 + 8 * self.size as u64;
            mem.write(event, &self.last_avail.to_le_bytes());
            fence(Ordering::SeqCst);
            if read16(mem, self.avail + 2) == self.last_avail {
                return None;
            }
        }
        fence(Ordering::Acquire);
        let slot = self.last_avail % self.size;
        let head = read16(mem, self.avail + 4 + 2 * slot as u64) % self.size;
        self.last_avail = self.last_avail.wrapping_add(1);
        let mut parts = Vec::new();
        walk(mem, self.desc, self.size as u32, head, &mut parts, true);
        Some(Chain { head, parts })
    }

    /// Returns a chain to the driver with `len` bytes written.
    pub fn push(&mut self, mem: &GuestMemory, head: u16, len: u32) {
        let idx = read16(mem, self.used + 2);
        let at = self.used + 4 + 8 * (idx % self.size) as u64;
        let mut e = [0u8; 8];
        e[0..4].copy_from_slice(&(head as u32).to_le_bytes());
        e[4..8].copy_from_slice(&len.to_le_bytes());
        mem.write(at, &e);
        fence(Ordering::Release);
        mem.write(self.used + 2, &idx.wrapping_add(1).to_le_bytes());
    }

    /// Whether the driver wants an interrupt for the chains returned since
    /// the last call.
    pub fn wants_interrupt(&mut self, mem: &GuestMemory) -> bool {
        fence(Ordering::SeqCst); // the used index first, then its wishes
        if !self.event_idx {
            return read16(mem, self.avail) & 1 == 0; // VRING_AVAIL_F_NO_INTERRUPT
        }
        let new = read16(mem, self.used + 2);
        let event = read16(mem, self.avail + 4 + 2 * self.size as u64);
        let old = std::mem::replace(&mut self.signalled, new);
        // The index asked for is among those passed since `old`.
        new.wrapping_sub(event).wrapping_sub(1) < new.wrapping_sub(old)
    }
}

/// Follows a descriptor chain in the table at `table` (`size` entries).
fn walk(
    mem: &GuestMemory,
    table: u64,
    size: u32,
    first: u16,
    parts: &mut Vec<(u64, u32, bool)>,
    allow_indirect: bool,
) {
    let mut i = first as u32;
    for _ in 0..size {
        if i >= size {
            break;
        }
        let mut d = [0u8; 16];
        mem.read(table + 16 * i as u64, &mut d);
        let addr = u64::from_le_bytes(d[0..8].try_into().unwrap());
        let len = u32::from_le_bytes(d[8..12].try_into().unwrap());
        let flags = u16::from_le_bytes([d[12], d[13]]);
        let next = u16::from_le_bytes([d[14], d[15]]);
        if flags & DESC_INDIRECT != 0 && allow_indirect {
            walk(mem, addr, (len / 16).min(1024), 0, parts, false);
        } else {
            parts.push((addr, len, flags & DESC_WRITE != 0));
        }
        if flags & DESC_NEXT == 0 {
            break;
        }
        i = next as u32;
    }
}
