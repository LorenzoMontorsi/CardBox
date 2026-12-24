//! Guest physical memory: a set of regions (RAM below and above the 4 GiB
//! PCI hole, firmware ROM, device memory such as video RAM) backed by
//! page-aligned host allocations.
//!
//! Device memory behind a PCI BAR is *movable*: the guest decides where it
//! appears (or whether it appears at all). [`GuestMemory::relocate`] moves
//! it and bumps [`GuestMemory::generation`], which the hardware backends
//! poll to update the hypervisor's mappings before running the vCPU again.

use crate::{Result, VmmError};
use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::sync::atomic::{AtomicU64, Ordering};

pub const PAGE_SIZE: usize = 4096;
/// RAM above this address is moved above 4 GiB (room for PCI/MMIO/ROM).
pub const LOW_RAM_LIMIT: u64 = 0xE000_0000;
pub const HIGH_RAM_BASE: u64 = 0x1_0000_0000;
/// The legacy VGA window (0xA0000-0xBFFFF), a region of its own.
pub const VGA_WINDOW: u64 = 0xA0000;
pub const VGA_WINDOW_SIZE: u64 = 0x20000;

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

const UNMAPPED: u64 = u64::MAX;

pub struct Region {
    gpa: AtomicU64,
    pub size: u64,
    pub read_only: bool,
    pub movable: bool,
    buf: HostBuffer,
}

impl Region {
    pub fn host_ptr(&self) -> *mut u8 {
        self.buf.ptr
    }

    /// Where the guest sees the region, or None while it is not mapped.
    pub fn gpa(&self) -> Option<u64> {
        let g = self.gpa.load(Ordering::Acquire);
        (g != UNMAPPED).then_some(g)
    }

    fn contains(&self, addr: u64, len: u64) -> bool {
        self.gpa().is_some_and(|gpa| {
            addr >= gpa
                && addr
                    .checked_add(len)
                    .is_some_and(|end| end <= gpa + self.size)
        })
    }

    fn overlaps(&self, gpa: u64, size: u64) -> bool {
        self.gpa()
            .is_some_and(|g| gpa < g + self.size && g < gpa.saturating_add(size))
    }
}

/// Index of a movable region, from [`GuestMemory::add_movable`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegionId(usize);

/// The buffers are shared with the hypervisor, which writes to them while
/// the vCPU runs, so access goes through raw pointers. CardBox runs one
/// vCPU and touches RAM only during exits (or from the interpreter, which
/// *is* the vCPU) and from read-only observers such as the display.
pub struct GuestMemory {
    regions: Vec<Region>,
    ram_bytes: u64,
    generation: AtomicU64,
    vga_window: Option<RegionId>,
}

// SAFETY: see the type-level comment; the memory is plain bytes.
unsafe impl Send for GuestMemory {}
unsafe impl Sync for GuestMemory {}

impl GuestMemory {
    /// RAM of `megabytes`, split around the PCI hole when needed. The VGA
    /// window is a movable region of its own (mapped at first) so that the
    /// video card can trap it in the modes it must emulate.
    pub fn new(megabytes: u32) -> Result<Self> {
        let total = (megabytes as u64) * 1024 * 1024;
        if total == 0 {
            return Err(VmmError::OutOfMemory(megabytes));
        }
        let low = total.min(LOW_RAM_LIMIT);
        let mut mem = GuestMemory {
            regions: Vec::new(),
            ram_bytes: total,
            generation: AtomicU64::new(0),
            vga_window: None,
        };
        let oom = |_| VmmError::OutOfMemory(megabytes);
        let window_end = VGA_WINDOW + VGA_WINDOW_SIZE;
        if low > window_end {
            mem.add_region(0, VGA_WINDOW, false).map_err(oom)?;
            let id = mem.add_movable(VGA_WINDOW_SIZE).map_err(oom)?;
            mem.relocate(id, Some(VGA_WINDOW));
            mem.vga_window = Some(id);
            mem.add_region(window_end, low - window_end, false)
                .map_err(oom)?;
        } else {
            mem.add_region(0, low, false).map_err(oom)?;
        }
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
            || self.regions.iter().any(|r| r.overlaps(gpa, size))
        {
            return Err(VmmError::Backend(format!(
                "invalid memory region {gpa:#x}+{size:#x}"
            )));
        }
        self.push(gpa, size, read_only, false)?;
        Ok(self.regions.last().unwrap())
    }

    /// Adds device memory that starts unmapped; see [`Self::relocate`].
    pub fn add_movable(&mut self, size: u64) -> Result<RegionId> {
        if size == 0 || size % PAGE_SIZE as u64 != 0 {
            return Err(VmmError::Backend(format!(
                "invalid movable region size {size:#x}"
            )));
        }
        self.push(UNMAPPED, size, false, true)?;
        Ok(RegionId(self.regions.len() - 1))
    }

    /// Adds a flash chip mapped at `gpa`: read-only memory that its device
    /// unmaps while a command runs; see [`Self::relocate`].
    pub fn add_flash(&mut self, gpa: u64, size: u64) -> Result<RegionId> {
        self.add_region(gpa, size, true)?;
        let id = self.regions.len() - 1;
        self.regions[id].movable = true;
        Ok(RegionId(id))
    }

    fn push(&mut self, gpa: u64, size: u64, read_only: bool, movable: bool) -> Result<()> {
        let oom = || VmmError::OutOfMemory((size >> 20) as u32);
        let size_usize = usize::try_from(size).map_err(|_| oom())?;
        let buf = HostBuffer::new(size_usize).ok_or_else(oom)?;
        self.regions.push(Region {
            gpa: AtomicU64::new(gpa),
            size,
            read_only,
            movable,
            buf,
        });
        Ok(())
    }

    /// Maps a movable region at `gpa` (None unmaps it). A placement that
    /// overlaps other memory or is misaligned leaves the region unmapped,
    /// as a BAR the guest is still sizing or has put in a silly place.
    /// Returns whether the region is now mapped.
    pub fn relocate(&self, id: RegionId, gpa: Option<u64>) -> bool {
        let r = &self.regions[id.0];
        let ok = gpa.filter(|&g| {
            g % PAGE_SIZE as u64 == 0
                && g.checked_add(r.size).is_some_and(|e| e <= 1 << 52)
                && !self
                    .regions
                    .iter()
                    .enumerate()
                    .any(|(i, o)| i != id.0 && o.overlaps(g, r.size))
        });
        if ok != r.gpa() {
            r.gpa.store(ok.unwrap_or(UNMAPPED), Ordering::Release);
            self.generation.fetch_add(1, Ordering::AcqRel);
            log::debug!(
                "memory region {} ({} KiB) now at {ok:x?}",
                id.0,
                r.size >> 10
            );
        }
        ok.is_some()
    }

    /// The legacy VGA window region (absent with less than 1 MiB of RAM).
    pub fn vga_window(&self) -> Option<RegionId> {
        self.vga_window
    }

    /// Changes whenever a movable region moves.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Host view of a region (for devices that own it, like video RAM).
    pub fn region(&self, id: RegionId) -> &Region {
        &self.regions[id.0]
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

    /// True if `addr..addr+len` is mapped read-only (ROM, flash).
    pub fn is_read_only(&self, addr: u64, len: usize) -> bool {
        self.find(addr, len).is_some_and(|(r, _)| r.read_only)
    }

    fn find(&self, addr: u64, len: usize) -> Option<(&Region, usize)> {
        self.regions
            .iter()
            .find(|r| r.contains(addr, len as u64))
            .map(|r| (r, (addr - r.gpa.load(Ordering::Acquire)) as usize))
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
    fn movable_regions() {
        let mut m = GuestMemory::new(1).unwrap();
        let id = m.add_movable(0x2000).unwrap();
        let g0 = m.generation();
        assert_eq!(m.region(id).gpa(), None);
        assert_eq!(m.read_u8(0xE000_0000), 0xFF);
        assert!(m.relocate(id, Some(0xE000_0000)));
        assert!(m.generation() > g0);
        m.write_u8(0xE000_1FFF, 7);
        assert!(!m.relocate(id, Some(0x8000)), "overlaps RAM");
        assert_eq!(m.region(id).gpa(), None);
        assert!(m.relocate(id, Some(0xF000_0000)));
        assert_eq!(m.read_u8(0xF000_1FFF), 7, "contents move with the region");
        let g = m.generation();
        assert!(m.relocate(id, Some(0xF000_0000)));
        assert_eq!(m.generation(), g, "no change, no new generation");
    }

    #[test]
    fn pci_hole_split() {
        // Only checks the layout arithmetic, without allocating 4 GiB.
        assert_eq!(4096u64 * 1024 * 1024 - LOW_RAM_LIMIT, 512 * 1024 * 1024);
    }
}
