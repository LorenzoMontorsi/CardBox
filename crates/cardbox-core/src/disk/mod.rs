//! Virtual disk images.
//!
//! Two formats are supported:
//! * **raw** (`.img`): a flat byte-for-byte image;
//! * **CBD** (`.cbd`, CardBox Disk): a dynamically allocated image that only
//!   stores blocks the guest has written, similar in spirit to VDI.

mod cbd;
mod raw;

pub use cbd::CbdDisk;
pub use raw::RawDisk;

use crate::{Error, Result};
use std::fs::File;
use std::io::Read;
use std::path::Path;

pub const SECTOR_SIZE: usize = 512;

/// A sector-addressed block device.
pub trait BlockDevice: Send {
    /// Number of 512-byte sectors.
    fn sector_count(&self) -> u64;
    /// Reads `buf.len() / 512` sectors starting at `lba`.
    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<()>;
    /// Writes `buf.len() / 512` sectors starting at `lba`.
    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<()>;
    fn flush(&mut self) -> Result<()>;
    fn format(&self) -> DiskFormat;
    /// Bytes actually used on the host.
    fn allocated_bytes(&self) -> u64;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskFormat {
    Raw,
    Cbd,
}

impl std::str::FromStr for DiskFormat {
    type Err = String;
    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "raw" | "img" => Ok(DiskFormat::Raw),
            "cbd" => Ok(DiskFormat::Cbd),
            _ => Err(format!("unknown disk format '{s}' (raw, cbd)")),
        }
    }
}

impl std::fmt::Display for DiskFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            DiskFormat::Raw => "raw",
            DiskFormat::Cbd => "cbd",
        })
    }
}

pub(crate) fn check_range(lba: u64, len: usize, total: u64) -> Result<u64> {
    if len % SECTOR_SIZE != 0 {
        return Err(Error::Invalid(
            "buffer is not a multiple of 512 bytes".into(),
        ));
    }
    let count = (len / SECTOR_SIZE) as u64;
    match lba.checked_add(count) {
        Some(end) if end <= total => Ok(count),
        _ => Err(Error::OutOfRange { lba, count, total }),
    }
}

/// Creates a new, empty image. `size_bytes` is rounded up to whole sectors.
pub fn create_disk(
    path: &Path,
    size_bytes: u64,
    format: DiskFormat,
) -> Result<Box<dyn BlockDevice>> {
    if size_bytes == 0 {
        return Err(Error::Invalid("disk size must be greater than zero".into()));
    }
    let sectors = size_bytes.div_ceil(SECTOR_SIZE as u64);
    Ok(match format {
        DiskFormat::Raw => Box::new(RawDisk::create(path, sectors)?),
        DiskFormat::Cbd => Box::new(CbdDisk::create(path, sectors)?),
    })
}

/// Detects the format of an existing image.
pub fn detect_format(path: &Path) -> Result<DiskFormat> {
    let mut magic = [0u8; 8];
    let mut f = File::open(path)?;
    let n = f.read(&mut magic)?;
    Ok(if n == 8 && &magic == cbd::MAGIC {
        DiskFormat::Cbd
    } else {
        DiskFormat::Raw
    })
}

/// Opens an existing image, detecting its format.
pub fn open_disk(path: &Path, read_only: bool) -> Result<Box<dyn BlockDevice>> {
    Ok(match detect_format(path)? {
        DiskFormat::Raw => Box::new(RawDisk::open(path, read_only)?),
        DiskFormat::Cbd => Box::new(CbdDisk::open(path, read_only)?),
    })
}

/// Copies the contents of `src` into a new image at `dst`, skipping
/// all-zero chunks so that CBD targets stay sparse.
pub fn convert_disk(src: &Path, dst: &Path, format: DiskFormat) -> Result<()> {
    let mut input = open_disk(src, true)?;
    let total = input.sector_count();
    let mut output = create_disk(dst, total * SECTOR_SIZE as u64, format)?;
    const CHUNK: u64 = 2048; // 1 MiB
    let mut buf = vec![0u8; CHUNK as usize * SECTOR_SIZE];
    let mut lba = 0;
    while lba < total {
        let n = CHUNK.min(total - lba);
        let b = &mut buf[..n as usize * SECTOR_SIZE];
        input.read_sectors(lba, b)?;
        if b.iter().any(|&x| x != 0) {
            output.write_sectors(lba, b)?;
        }
        lba += n;
    }
    output.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(format: DiskFormat) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d");
        let size = 5 * 1024 * 1024 + 512;
        {
            let mut d = create_disk(&path, size, format).unwrap();
            assert_eq!(d.sector_count(), size / 512);
            let mut buf = vec![0u8; 1024];
            d.read_sectors(10, &mut buf).unwrap();
            assert!(buf.iter().all(|&b| b == 0));
            let data: Vec<u8> = (0..1536).map(|i| (i % 251) as u8).collect();
            // Straddles the 1 MiB CBD block boundary (sector 2048).
            d.write_sectors(2047, &data).unwrap();
            d.write_sectors(d.sector_count() - 1, &[0xAB; 512]).unwrap();
            assert!(d.write_sectors(d.sector_count(), &[0; 512]).is_err());
            d.flush().unwrap();
        }
        assert_eq!(detect_format(&path).unwrap(), format);
        let mut d = open_disk(&path, true).unwrap();
        let mut out = vec![0u8; 1536];
        d.read_sectors(2047, &mut out).unwrap();
        assert!(out.iter().enumerate().all(|(i, &b)| b == (i % 251) as u8));
        let mut last = [0u8; 512];
        d.read_sectors(d.sector_count() - 1, &mut last).unwrap();
        assert_eq!(last, [0xAB; 512]);
        assert!(d.write_sectors(0, &[1; 512]).is_err(), "read-only");
    }

    #[test]
    fn raw_roundtrip() {
        roundtrip(DiskFormat::Raw);
    }

    #[test]
    fn cbd_roundtrip() {
        roundtrip(DiskFormat::Cbd);
    }

    #[test]
    fn cbd_is_sparse_and_convert_works() {
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join("a.img");
        let cbd = dir.path().join("a.cbd");
        let back = dir.path().join("b.img");
        let mut d = create_disk(&raw, 64 * 1024 * 1024, DiskFormat::Raw).unwrap();
        d.write_sectors(100_000, &[7; 512]).unwrap();
        drop(d);
        convert_disk(&raw, &cbd, DiskFormat::Cbd).unwrap();
        let c = open_disk(&cbd, true).unwrap();
        assert!(
            c.allocated_bytes() < 2 * 1024 * 1024,
            "{}",
            c.allocated_bytes()
        );
        drop(c);
        convert_disk(&cbd, &back, DiskFormat::Raw).unwrap();
        let mut b = open_disk(&back, true).unwrap();
        let mut s = [0u8; 512];
        b.read_sectors(100_000, &mut s).unwrap();
        assert_eq!(s, [7; 512]);
    }
}
