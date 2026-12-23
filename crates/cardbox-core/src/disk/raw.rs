use super::{BlockDevice, DiskFormat, SECTOR_SIZE, check_range};
use crate::{Error, Result};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Flat image: sector N lives at byte N * 512.
pub struct RawDisk {
    file: File,
    sectors: u64,
    read_only: bool,
}

impl RawDisk {
    pub fn create(path: &Path, sectors: u64) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        file.set_len(sectors * SECTOR_SIZE as u64)?;
        Ok(RawDisk {
            file,
            sectors,
            read_only: false,
        })
    }

    pub fn open(path: &Path, read_only: bool) -> Result<Self> {
        let file = OpenOptions::new().read(true).write(!read_only).open(path)?;
        let len = file.metadata()?.len();
        if len == 0 || len % SECTOR_SIZE as u64 != 0 {
            return Err(Error::InvalidDisk(format!(
                "{}: size {len} is not a non-zero multiple of 512",
                path.display()
            )));
        }
        Ok(RawDisk {
            file,
            sectors: len / SECTOR_SIZE as u64,
            read_only,
        })
    }
}

impl BlockDevice for RawDisk {
    fn sector_count(&self) -> u64 {
        self.sectors
    }

    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<()> {
        check_range(lba, buf.len(), self.sectors)?;
        self.file.seek(SeekFrom::Start(lba * SECTOR_SIZE as u64))?;
        self.file.read_exact(buf)?;
        Ok(())
    }

    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<()> {
        if self.read_only {
            return Err(Error::Invalid("disk is opened read-only".into()));
        }
        check_range(lba, buf.len(), self.sectors)?;
        self.file.seek(SeekFrom::Start(lba * SECTOR_SIZE as u64))?;
        self.file.write_all(buf)?;
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        if !self.read_only {
            self.file.sync_data()?;
        }
        Ok(())
    }

    fn format(&self) -> DiskFormat {
        DiskFormat::Raw
    }

    fn allocated_bytes(&self) -> u64 {
        self.sectors * SECTOR_SIZE as u64
    }
}
