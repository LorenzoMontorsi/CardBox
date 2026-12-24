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
//!
//! Version 2 is a *differential* image: unallocated blocks read from a
//! parent image (of any format), which is never written. It adds
//! ```text
//! 48     4   length of the parent path
//! 52..512    parent path (UTF-8, `/` separators), relative to the folder
//!            of this image unless absolute
//! ```

use super::{BlockDevice, DiskFormat, SECTOR_SIZE, check_range, open_chain};
use crate::{Error, Result};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub(crate) const MAGIC: &[u8; 8] = b"CARDBOXD";
const VERSION: u32 = 1;
const VERSION_DIFF: u32 = 2;
const PARENT_AT: usize = 52;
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
    parent: Option<Parent>,
}

struct Parent {
    /// As stored in the header.
    path: String,
    disk: Box<dyn BlockDevice>,
}

/// How `parent` is stored in an image at `child`.
fn stored_path(child: &Path, parent: &Path) -> Result<String> {
    let child = std::path::absolute(child)?;
    let parent = std::path::absolute(parent)?;
    let rel = child.parent().and_then(|d| parent.strip_prefix(d).ok());
    let text = match rel {
        Some(r) => r
            .iter()
            .map(|c| c.to_str())
            .collect::<Option<Vec<_>>>()
            .map(|c| c.join("/")),
        None => parent.to_str().map(str::to_string),
    };
    text.filter(|t| t.len() <= HEADER_SIZE as usize - PARENT_AT)
        .ok_or_else(|| Error::Invalid(format!("path too long: {}", parent.display())))
}

/// The parent path in the header of the image at `path`, if differential.
fn header_parent(path: &Path, h: &[u8]) -> Result<Option<(String, PathBuf)>> {
    if u32::from_le_bytes(h[8..12].try_into().unwrap()) != VERSION_DIFF {
        return Ok(None);
    }
    let len = u32::from_le_bytes(h[48..52].try_into().unwrap()) as usize;
    let text = h
        .get(PARENT_AT..PARENT_AT.saturating_add(len))
        .and_then(|b| std::str::from_utf8(b).ok())
        .filter(|t| !t.is_empty())
        .ok_or_else(|| Error::InvalidDisk("bad parent path in CBD header".into()))?;
    let dir = path.parent().unwrap_or(Path::new(""));
    Ok(Some((text.to_string(), dir.join(text))))
}

fn put_parent(h: &mut [u8; HEADER_SIZE as usize], stored: &str) {
    h[48..].fill(0);
    h[48..52].copy_from_slice(&(stored.len() as u32).to_le_bytes());
    h[PARENT_AT..PARENT_AT + stored.len()].copy_from_slice(stored.as_bytes());
}

/// The parent of a differential image; None for any other image.
pub(crate) fn parent_of(path: &Path) -> Result<Option<PathBuf>> {
    let mut h = [0u8; HEADER_SIZE as usize];
    match File::open(path)?.read_exact(&mut h) {
        Ok(()) if &h[0..8] == MAGIC => Ok(header_parent(path, &h)?.map(|p| p.1)),
        _ => Ok(None),
    }
}

impl CbdDisk {
    /// Creates an empty differential image over `parent`.
    pub fn create_diff(path: &Path, parent: &Path) -> Result<Self> {
        let stored = stored_path(path, parent)?;
        let base = open_chain(parent, true, 1)?;
        let mut disk = Self::create(path, base.sector_count())?;
        disk.parent = Some(Parent {
            path: stored,
            disk: base,
        });
        disk.write_header()?;
        Ok(disk)
    }

    /// Points the differential image at `path` to another parent, whose
    /// contents must be the same as the current one's.
    pub(crate) fn set_parent(path: &Path, parent: &Path) -> Result<()> {
        let stored = stored_path(path, parent)?;
        let mut file = OpenOptions::new().read(true).write(true).open(path)?;
        let mut h = [0u8; HEADER_SIZE as usize];
        file.read_exact(&mut h)?;
        if &h[0..8] != MAGIC || header_parent(path, &h)?.is_none() {
            return Err(Error::InvalidDisk("not a differential image".into()));
        }
        put_parent(&mut h, &stored);
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&h)?;
        file.sync_data()?;
        Ok(())
    }

    /// Writes the blocks stored in this image itself into `target`.
    pub(crate) fn copy_own_blocks(&mut self, target: &mut dyn BlockDevice) -> Result<()> {
        let per_block = self.block_size / SECTOR_SIZE as u64;
        let mut buf = vec![0u8; self.block_size as usize];
        for b in 0..self.table.len() {
            if self.table[b] == UNALLOCATED {
                continue;
            }
            let lba = b as u64 * per_block;
            let n = per_block.min(self.sectors - lba) as usize * SECTOR_SIZE;
            self.read_sectors(lba, &mut buf[..n])?;
            target.write_sectors(lba, &buf[..n])?;
        }
        target.flush()
    }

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
            parent: None,
        };
        disk.write_header()?;
        let table: Vec<u8> = disk.table.iter().flat_map(|e| e.to_le_bytes()).collect();
        disk.file.seek(SeekFrom::Start(table_offset))?;
        disk.file.write_all(&table)?;
        disk.file.set_len(data_offset)?;
        Ok(disk)
    }

    pub fn open(path: &Path, read_only: bool) -> Result<Self> {
        Self::open_at(path, read_only, 0)
    }

    /// `depth`: how many images are open above this one.
    pub(crate) fn open_at(path: &Path, read_only: bool, depth: usize) -> Result<Self> {
        let mut file = OpenOptions::new().read(true).write(!read_only).open(path)?;
        let mut h = [0u8; HEADER_SIZE as usize];
        file.read_exact(&mut h)
            .map_err(|_| Error::InvalidDisk("truncated CBD header".into()))?;
        let u32_at = |o: usize| u32::from_le_bytes(h[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_le_bytes(h[o..o + 8].try_into().unwrap());
        if &h[0..8] != MAGIC {
            return Err(Error::InvalidDisk("bad CBD magic".into()));
        }
        if !matches!(u32_at(8), VERSION | VERSION_DIFF) {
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
        let parent = match header_parent(path, &h)? {
            Some((stored, full)) => {
                let disk = open_chain(&full, true, depth + 1).map_err(|e| {
                    Error::InvalidDisk(format!(
                        "{}: cannot open its parent {}: {e}",
                        path.display(),
                        full.display()
                    ))
                })?;
                if disk.sector_count() != sectors {
                    return Err(Error::InvalidDisk(format!(
                        "{}: its parent has a different size",
                        path.display()
                    )));
                }
                Some(Parent { path: stored, disk })
            }
            None => None,
        };
        Ok(CbdDisk {
            file,
            sectors,
            block_size,
            table,
            allocated,
            table_offset,
            data_offset,
            read_only,
            parent,
        })
    }

    fn write_header(&mut self) -> Result<()> {
        let mut h = [0u8; HEADER_SIZE as usize];
        h[0..8].copy_from_slice(MAGIC);
        h[8..12].copy_from_slice(&VERSION.to_le_bytes());
        if let Some(p) = &self.parent {
            h[8..12].copy_from_slice(&VERSION_DIFF.to_le_bytes());
            put_parent(&mut h, &p.path);
        }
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

    /// Allocates `block` with `data` at `offset`; the rest comes from the
    /// parent, or is zero.
    fn allocate(&mut self, block: usize, offset: u64, data: &[u8]) -> Result<()> {
        let phys = self.allocated;
        let at = self.block_offset(phys);
        // The data first, then the block count and the table entry: a crash
        // in between only wastes the new block.
        self.file.set_len(at + self.block_size)?;
        if let Some(p) = &mut self.parent {
            let lba = block as u64 * (self.block_size / SECTOR_SIZE as u64);
            let bytes = ((self.sectors - lba) * SECTOR_SIZE as u64).min(self.block_size);
            let mut whole = vec![0u8; bytes as usize];
            if data.len() < whole.len() {
                p.disk.read_sectors(lba, &mut whole)?;
            }
            whole[offset as usize..offset as usize + data.len()].copy_from_slice(data);
            self.file.seek(SeekFrom::Start(at))?;
            self.file.write_all(&whole)?;
        } else {
            self.file.seek(SeekFrom::Start(at + offset))?;
            self.file.write_all(data)?;
        }
        self.allocated += 1;
        self.write_header()?;
        self.file
            .seek(SeekFrom::Start(self.table_offset + block as u64 * 4))?;
        self.file.write_all(&phys.to_le_bytes())?;
        self.table[block] = phys;
        Ok(())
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
                UNALLOCATED => match &mut self.parent {
                    Some(p) => {
                        let at = (b as u64 * self.block_size + o) / SECTOR_SIZE as u64;
                        p.disk.read_sectors(at, dst)?;
                    }
                    None => dst.fill(0),
                },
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
                UNALLOCATED if self.parent.is_none() && src.iter().all(|&x| x == 0) => continue,
                UNALLOCATED => {
                    self.allocate(b, o, src)?;
                    continue;
                }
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
