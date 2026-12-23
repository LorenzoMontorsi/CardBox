use crate::{Result, VmmError};
use std::alloc::{Layout, alloc_zeroed, dealloc};

/// Guest physical memory starting at address 0.
///
/// The buffer is shared with the hypervisor, which writes to it while the
/// vCPU runs, so access goes through raw pointers. CardBox runs a single
/// vCPU, and the monitor only touches RAM while the vCPU is stopped in an
/// exit (or from the interpreter, which *is* the vCPU).
pub struct GuestMemory {
    ptr: *mut u8,
    layout: Layout,
}

// SAFETY: see the type-level comment; the memory is plain bytes.
unsafe impl Send for GuestMemory {}
unsafe impl Sync for GuestMemory {}

pub const PAGE_SIZE: usize = 4096;

impl GuestMemory {
    pub fn new(megabytes: u32) -> Result<Self> {
        let size = (megabytes as usize)
            .checked_mul(1024 * 1024)
            .filter(|&s| s > 0)
            .ok_or(VmmError::OutOfMemory(megabytes))?;
        let layout = Layout::from_size_align(size, PAGE_SIZE)
            .map_err(|_| VmmError::OutOfMemory(megabytes))?;
        // SAFETY: layout has non-zero size.
        let ptr = unsafe { alloc_zeroed(layout) };
        if ptr.is_null() {
            return Err(VmmError::OutOfMemory(megabytes));
        }
        Ok(GuestMemory { ptr, layout })
    }

    pub fn size(&self) -> usize {
        self.layout.size()
    }

    /// Host address of guest physical address 0 (page aligned).
    pub fn host_ptr(&self) -> *mut u8 {
        self.ptr
    }

    fn range(&self, addr: u64, len: usize) -> Option<usize> {
        let a = usize::try_from(addr).ok()?;
        (a.checked_add(len)? <= self.size()).then_some(a)
    }

    /// Copies guest memory into `buf`. Returns false if out of range.
    pub fn read(&self, addr: u64, buf: &mut [u8]) -> bool {
        match self.range(addr, buf.len()) {
            // SAFETY: range checked.
            Some(a) => unsafe {
                std::ptr::copy_nonoverlapping(self.ptr.add(a), buf.as_mut_ptr(), buf.len());
                true
            },
            None => false,
        }
    }

    /// Copies `buf` into guest memory. Returns false if out of range.
    pub fn write(&self, addr: u64, buf: &[u8]) -> bool {
        match self.range(addr, buf.len()) {
            // SAFETY: range checked.
            Some(a) => unsafe {
                std::ptr::copy_nonoverlapping(buf.as_ptr(), self.ptr.add(a), buf.len());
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

impl Drop for GuestMemory {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with this layout.
        unsafe { dealloc(self.ptr, self.layout) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds() {
        let m = GuestMemory::new(1).unwrap();
        assert_eq!(m.host_ptr() as usize % PAGE_SIZE, 0);
        assert!(m.write(0xFFFFF, &[1]));
        assert!(!m.write(0xFFFFF, &[1, 2]));
        assert_eq!(m.read_u8(0xFFFFF), 1);
        assert_eq!(m.read_u8(0x100000), 0xFF);
        assert!(!m.read(u64::MAX, &mut [0]));
    }
}
