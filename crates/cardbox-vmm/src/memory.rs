//! Guest physical memory: a set of regions (RAM below and above the 4 GiB
//! PCI hole, firmware ROM) backed by page-aligned host allocations.

use crate::{Result, VmmError};
use std::alloc::{Layout, alloc_zeroed, dealloc};

pub const PAGE_SIZE: usize = 4096;
/// RAM above this address is moved above 4 GiB (room for PCI/MMIO/ROM).
pub const LOW_RAM_LIMIT: u64 = 0xE000_0000;
pub const HIGH_RAM_BASE: u64 = 0x1_0000_0000;

struct HostBuffer {
    ptr: *mut u8,
    layout: Layout,
}

impl HostBuffer {
    fn new(size: usize) -> Option<Self> {
        let layout =
            Layout::from_size_align(size.max(PAGE_SIZE).next_multiple_of(PAGE_SIZE), PAGE_SIZE)
                .ok()?;
        // SAFETY: non-zero size.
        let ptr = unsafe { alloc_zeroed(layout) };
        (!ptr.is_null()).then_some(HostBuffer { ptr, layout })
    }
}

impl Drop for HostBuffer {
    fn drop(&mut self) {
        // SAFETY: allocated with this layout.
        unsafe { dealloc(self.ptr, self.layout) }
    }
}

pub struct Region {
    pub gpa: u64,
    pub size: u64,
    pub read_only: bool,
    buf: HostBuffer,
}

impl Region {
    pub fn host_ptr(&self) -> *mut u8 {
        self.buf.ptr
    }

    fn contains(&self, addr: u64, len: u64) -> bool {
        addr >= self.gpa
            && addr
                .checked_add(len)
                .is_some_and(|end| end <= self.gpa + self.size)
    }
}

/// The buffers are shared with the hypervisor, which writes to them while
/// the vCPU runs, so access goes through raw pointers. CardBox runs one
/// vCPU and touches RAM only during exits (or from the interpreter, which
/// *is* the vCPU) and from read-only observers such as the display.
pub struct GuestMemory {
    regions: Vec<Region>,
    ram_bytes: u64,
}

// SAFETY: see the type-level comment; the memory is plain bytes.
unsafe impl Send for GuestMemory {}
unsafe impl Sync for GuestMemory {}

impl GuestMemory {
    /// RAM of `megabytes`, split around the PCI hole when needed.
    pub fn new(megabytes: u32) -> Result<Self> {
        let total = (megabytes as u64) * 1024 * 1024;
        if total == 0 {
            return Err(VmmError::OutOfMemory(megabytes));
        }
        let low = total.min(LOW_RAM_LIMIT);
        let mut mem = GuestMemory {
            regions: Vec::new(),
            ram_bytes: total,
        };
        mem.add_region(0, low, false)
            .map_err(|_| VmmError::OutOfMemory(megabytes))?;
        if total > low {
            mem.add_region(HIGH_RAM_BASE, total - low, false)
                .map_err(|_| VmmError::OutOfMemory(megabytes))?;
        }
        Ok(mem)
    }

    /// Adds a region (e.g. a ROM). Must not overlap existing ones.
    pub fn add_region(&mut self, gpa: u64, size: u64, read_only: bool) -> Result<&Region> {
        if size == 0
            || gpa % PAGE_SIZE as u64 != 0
            || self
                .regions
                .iter()
                .any(|r| gpa < r.gpa + r.size && r.gpa < gpa + size)
        {
            return Err(VmmError::Backend(format!(
                "invalid memory region {gpa:#x}+{size:#x}"
            )));
        }
        let size_usize =
            usize::try_from(size).map_err(|_| VmmError::OutOfMemory((size >> 20) as u32))?;
        let buf = HostBuffer::new(size_usize).ok_or(VmmError::OutOfMemory((size >> 20) as u32))?;
        self.regions.push(Region {
            gpa,
            size,
            read_only,
            buf,
        });
        self.regions.sort_by_key(|r| r.gpa);
        Ok(self.regions.iter().find(|r| r.gpa == gpa).unwrap())
    }

    pub fn regions(&self) -> &[Region] {
        &self.regions
    }

    /// Total RAM (excluding ROMs).
    pub fn ram_bytes(&self) -> u64 {
        self.ram_bytes
    }

    /// RAM below 4 GiB.
    pub fn low_ram_bytes(&self) -> u64 {
        self.ram_bytes.min(LOW_RAM_LIMIT)
    }

    fn find(&self, addr: u64, len: usize) -> Option<(&Region, usize)> {
        self.regions
            .iter()
            .find(|r| r.contains(addr, len as u64))
            .map(|r| (r, (addr - r.gpa) as usize))
    }

    /// True if `addr..addr+len` is backed by memory (RAM or ROM).
    pub fn is_mapped(&self, addr: u64, len: usize) -> bool {
        self.find(addr, len).is_some()
    }

    /// Copies guest memory into `buf`. Returns false if not fully mapped.
    pub fn read(&self, addr: u64, buf: &mut [u8]) -> bool {
        match self.find(addr, buf.len()) {
            // SAFETY: range checked.
            Some((r, off)) => unsafe {
                std::ptr::copy_nonoverlapping(r.buf.ptr.add(off), buf.as_mut_ptr(), buf.len());
                true
            },
            None => false,
        }
    }

    /// Writes guest memory as the guest would: ROM regions are skipped.
    pub fn write(&self, addr: u64, buf: &[u8]) -> bool {
        match self.find(addr, buf.len()) {
            Some((r, _)) if r.read_only => true,
            Some((r, off)) => unsafe {
                // SAFETY: range checked.
                std::ptr::copy_nonoverlapping(buf.as_ptr(), r.buf.ptr.add(off), buf.len());
                true
            },
            None => false,
        }
    }

    /// Writes even into ROM regions (used to load firmware).
    pub fn load(&self, addr: u64, buf: &[u8]) -> bool {
        match self.find(addr, buf.len()) {
            Some((r, off)) => unsafe {
                // SAFETY: range checked.
                std::ptr::copy_nonoverlapping(buf.as_ptr(), r.buf.ptr.add(off), buf.len());
                true
            },
            None => false,
        }
    }

    /// Reads a byte; unmapped addresses read as 0xFF like an open bus.
    pub fn read_u8(&self, addr: u64) -> u8 {
        let mut b = [0xFF];
        self.read(addr, &mut b);
        b[0]
    }

    pub fn write_u8(&self, addr: u64, v: u8) {
        self.write(addr, &[v]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_and_rom() {
        let mut m = GuestMemory::new(1).unwrap();
        assert_eq!(m.regions()[0].host_ptr() as usize % PAGE_SIZE, 0);
        assert!(m.write(0xFFFFF, &[1]));
        assert!(!m.write(0xFFFFF, &[1, 2]));
        assert_eq!(m.read_u8(0xFFFFF), 1);
        assert_eq!(m.read_u8(0x100000), 0xFF);
        assert!(!m.read(u64::MAX, &mut [0]));
        m.add_region(0xFFFF_0000, 0x10000, true).unwrap();
        assert!(m.load(0xFFFF_FFF0, &[0xEA]));
        m.write_u8(0xFFFF_FFF0, 0x90);
        assert_eq!(
            m.read_u8(0xFFFF_FFF0),
            0xEA,
            "ROM is read-only for the guest"
        );
        assert!(m.add_region(0x8000, 0x1000, false).is_err(), "overlap");
    }

    #[test]
    fn pci_hole_split() {
        // Only checks the layout arithmetic, without allocating 4 GiB.
        assert_eq!(4096u64 * 1024 * 1024 - LOW_RAM_LIMIT, 512 * 1024 * 1024);
    }
}
