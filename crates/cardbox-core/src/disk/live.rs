//! Disks whose image can be replaced while a machine uses them.

use super::{BlockDevice, DiskFormat};
use crate::Result;
use std::sync::{Arc, Mutex, MutexGuard};

/// A disk in use. Clones share the image, so whoever keeps one can make
/// the machine go on with another image (a snapshot does).
#[derive(Clone)]
pub struct LiveDisk(Arc<Mutex<Box<dyn BlockDevice>>>);

/// The disks of a running machine, by slot.
pub type LiveDisks = Vec<(u8, LiveDisk)>;

impl LiveDisk {
    pub fn new(disk: Box<dyn BlockDevice>) -> Self {
        LiveDisk(Arc::new(Mutex::new(disk)))
    }

    fn disk(&self) -> MutexGuard<'_, Box<dyn BlockDevice>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Goes on with `disk`, which must hold the same data.
    pub fn switch(&self, disk: Box<dyn BlockDevice>) {
        *self.disk() = disk;
    }
}

impl BlockDevice for LiveDisk {
    fn sector_count(&self) -> u64 {
        self.disk().sector_count()
    }

    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<()> {
        self.disk().read_sectors(lba, buf)
    }

    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<()> {
        self.disk().write_sectors(lba, buf)
    }

    fn flush(&mut self) -> Result<()> {
        self.disk().flush()
    }

    fn format(&self) -> DiskFormat {
        self.disk().format()
    }

    fn allocated_bytes(&self) -> u64 {
        self.disk().allocated_bytes()
    }
}
