//! CardBox Disk (CBD): dynamically allocated image.
//!
//! Layout (all integers little endian):
//! ```text
//! 0      8   magic "CARDBOXD"
//! 8      4   version (1)
//! 12     4   block size in bytes (1 MiB)
//! 16     8   virtual disk size in sectors
//! 24     4   number of blocks in the table
//! 28     4   number of allocated blocks
//! 32     8   offset of the block table
//! 40     8   offset of the first data block
//! 512..      block table: one u32 per virtual block, UNALLOCATED or the
//!            index of the physical block in the data area
//! ```
//! Unallocated blocks read as zeros; the first write to a block appends a
//! new physical block at the end of the file.

use super::{BlockDevice, DiskFormat, SECTOR_SIZE, check_range};
use crate::{Error, Result};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

pub(crate) const MAGIC: &[u8; 8] = b"CARDBOXD";
const VERSION: u32 = 1;
const BLOCK_SIZE: u32 = 1024 * 1024;
const HEADER_SIZE: u64 = 512;
const UNALLOCATED: u32 = u32::MAX;

pub struct CbdDisk {
    file: File,
    sectors: u64,
    block_size: u64,
    table: Vec<u32>,
    allocated: u32,
    table_offset: u64,
    data_offset: u64,
    read_only: bool,
}

impl CbdDisk {
    pub fn create(path: &Path, sectors: u64) -> Result<Self> {
        let block_size = BLOCK_SIZE as u64;
        let blocks = (sectors * SECTOR_SIZE as u64).div_ceil(block_size);
        let blocks = u32::try_from(blocks)
            .ok()
            .filter(|&b| b < UNALLOCATED)
            .ok_or_else(|| Error::Invalid("disk too large for CBD format".into()))?;
        let table_offset = HEADER_SIZE;
        let data_offset = (table_offset + blocks as u64 * 4).next_multiple_of(SECTOR_SIZE as u64);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        let mut disk = CbdDisk {
            file,
            sectors,
            block_size,
            table: vec![UNALLOCATED; blocks as usize],
            allocated: 0,
            table_offset,
            data_offset,
            read_only: false,
        };
        disk.write_header()?;
        let table: Vec<u8> = disk.table.iter().flat_map(|e| e.to_le_bytes()).collect();
        disk.file.seek(SeekFrom::Start(table_offset))?;
        disk.file.write_all(&table)?;
        disk.file.set_len(data_offset)?;
        Ok(disk)
    }

    pub fn open(path: &Path, read_only: bool) -> Result<Self> {
        let mut file = OpenOptions::new().read(true).write(!read_only).open(path)?;
        let mut h = [0u8; 48];
        file.read_exact(&mut h)
            .map_err(|_| Error::InvalidDisk("truncated CBD header".into()))?;
        let u32_at = |o: usize| u32::from_le_bytes(h[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_le_bytes(h[o..o + 8].try_into().unwrap());
        if &h[0..8] != MAGIC {
            return Err(Error::InvalidDisk("bad CBD magic".into()));
        }
        if u32_at(8) != VERSION {
            return Err(Error::InvalidDisk(format!(
                "unsupported CBD version {}",
                u32_at(8)
            )));
        }
        let block_size = u32_at(12) as u64;
        let sectors = u64_at(16);
        let blocks = u32_at(24);
        let allocated = u32_at(28);
        let table_offset = u64_at(32);
        let data_offset = u64_at(40);
        if block_size == 0
            || block_size % SECTOR_SIZE as u64 != 0
            || (sectors * SECTOR_SIZE as u64).div_ceil(block_size) != blocks as u64
            || data_offset < table_offset + blocks as u64 * 4
        {
            return Err(Error::InvalidDisk("inconsistent CBD header".into()));
        }
        let mut raw = vec![0u8; blocks as usize * 4];
        file.seek(SeekFrom::Start(table_offset))?;
        file.read_exact(&mut raw)?;
        let table: Vec<u32> = raw
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect();
        if table.iter().any(|&e| e != UNALLOCATED && e >= allocated) {
            return Err(Error::InvalidDisk(
                "CBD block table points past the data area".into(),
            ));
        }
        Ok(CbdDisk {
            file,
            sectors,
            block_size,
            table,
            allocated,
            table_offset,
            data_offset,
            read_only,
        })
    }

    fn write_header(&mut self) -> Result<()> {
        let mut h = [0u8; HEADER_SIZE as usize];
        h[0..8].copy_from_slice(MAGIC);
        h[8..12].copy_from_slice(&VERSION.to_le_bytes());
        h[12..16].copy_from_slice(&(self.block_size as u32).to_le_bytes());
        h[16..24].copy_from_slice(&self.sectors.to_le_bytes());
        h[24..28].copy_from_slice(&(self.table.len() as u32).to_le_bytes());
        h[28..32].copy_from_slice(&self.allocated.to_le_bytes());
        h[32..40].copy_from_slice(&self.table_offset.to_le_bytes());
        h[40..48].copy_from_slice(&self.data_offset.to_le_bytes());
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(&h)?;
        Ok(())
    }

    fn block_offset(&self, phys: u32) -> u64 {
        self.data_offset + phys as u64 * self.block_size
    }

    fn allocate(&mut self, block: usize) -> Result<u32> {
        let phys = self.allocated;
        // Extend the file with a zeroed block, then publish it in the table
        // and finally in the header.
        self.file
            .set_len(self.block_offset(phys) + self.block_size)?;
        self.file
            .seek(SeekFrom::Start(self.table_offset + block as u64 * 4))?;
        self.file.write_all(&phys.to_le_bytes())?;
        self.table[block] = phys;
        self.allocated += 1;
        self.write_header()?;
        Ok(phys)
    }

    /// Calls `f(byte offset in buffer, block index, offset in block, length)`
    /// for each block-contiguous piece of a request.
    fn split(
        &self,
        lba: u64,
        len: usize,
        mut f: impl FnMut(usize, usize, u64, usize) -> Result<()>,
    ) -> Result<()> {
        let mut pos = lba * SECTOR_SIZE as u64;
        let mut done = 0usize;
        while done < len {
            let block = (pos / self.block_size) as usize;
            let off = pos % self.block_size;
            let n = ((self.block_size - off) as usize).min(len - done);
            f(done, block, off, n)?;
            done += n;
            pos += n as u64;
        }
        Ok(())
    }
}

impl BlockDevice for CbdDisk {
    fn sector_count(&self) -> u64 {
        self.sectors
    }

    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<()> {
        check_range(lba, buf.len(), self.sectors)?;
        let mut pieces = Vec::new();
        self.split(lba, buf.len(), |d, b, o, n| {
            pieces.push((d, b, o, n));
            Ok(())
        })?;
        for (d, b, o, n) in pieces {
            let dst = &mut buf[d..d + n];
            match self.table[b] {
                UNALLOCATED => dst.fill(0),
                phys => {
                    let at = self.block_offset(phys) + o;
                    self.file.seek(SeekFrom::Start(at))?;
                    self.file.read_exact(dst)?;
                }
            }
        }
        Ok(())
    }

    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<()> {
        if self.read_only {
            return Err(Error::Invalid("disk is opened read-only".into()));
        }
        check_range(lba, buf.len(), self.sectors)?;
        let mut pieces = Vec::new();
        self.split(lba, buf.len(), |d, b, o, n| {
            pieces.push((d, b, o, n));
            Ok(())
        })?;
        for (d, b, o, n) in pieces {
            let src = &buf[d..d + n];
            let phys = match self.table[b] {
                UNALLOCATED if src.iter().all(|&x| x == 0) => continue,
                UNALLOCATED => self.allocate(b)?,
                p => p,
            };
            let at = self.block_offset(phys) + o;
            self.file.seek(SeekFrom::Start(at))?;
            self.file.write_all(src)?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        if !self.read_only {
            self.file.sync_data()?;
        }
        Ok(())
    }

    fn format(&self) -> DiskFormat {
        DiskFormat::Cbd
    }

    fn allocated_bytes(&self) -> u64 {
        self.data_offset + self.allocated as u64 * self.block_size
    }
}
