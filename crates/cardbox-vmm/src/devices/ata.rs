//! ATA (IDE) controller, PIO mode, primary channel.
//!
//! Ports `0x1F0..=0x1F7` (command block) and `0x3F6` (control block).
//! Supports READ/WRITE SECTORS (LBA28 and CHS), IDENTIFY DEVICE,
//! FLUSH CACHE, SET FEATURES and INITIALIZE DEVICE PARAMETERS.

use super::PortDevice;
use cardbox_core::disk::{BlockDevice, SECTOR_SIZE};

pub const CMD_BASE: u16 = 0x1F0;
pub const CTRL_PORT: u16 = 0x3F6;

const ST_ERR: u8 = 0x01;
const ST_DRQ: u8 = 0x08;
const ST_DSC: u8 = 0x10;
const ST_DRDY: u8 = 0x40;
const ERR_ABRT: u8 = 0x04;
const ERR_IDNF: u8 = 0x10;
const ERR_UNC: u8 = 0x40;

const HEADS: u64 = 16;
const SPT: u64 = 63;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Transfer {
    None,
    /// Guest reads `buf`; `remaining` sectors follow the current one.
    Read {
        next_lba: u64,
        remaining: u32,
    },
    /// Guest fills `buf`, which is then written at `lba`.
    Write {
        lba: u64,
        remaining: u32,
    },
    /// IDENTIFY data in `buf`.
    Identify,
}

struct Drive {
    disk: Box<dyn BlockDevice>,
}

pub struct AtaController {
    drives: [Option<Drive>; 2],
    features: u8,
    error: u8,
    count: u8,
    lba: [u8; 3],
    device: u8,
    status: u8,
    nien: bool,
    buf: Vec<u8>,
    pos: usize,
    transfer: Transfer,
}

impl AtaController {
    pub fn new(master: Option<Box<dyn BlockDevice>>, slave: Option<Box<dyn BlockDevice>>) -> Self {
        AtaController {
            drives: [
                master.map(|disk| Drive { disk }),
                slave.map(|disk| Drive { disk }),
            ],
            features: 0,
            error: 0x01, // diagnostics passed
            count: 1,
            lba: [1, 0, 0],
            device: 0xA0,
            status: ST_DRDY | ST_DSC,
            nien: false,
            buf: vec![0; SECTOR_SIZE],
            pos: 0,
            transfer: Transfer::None,
        }
    }

    fn selected(&self) -> usize {
        ((self.device >> 4) & 1) as usize
    }

    fn drive(&mut self) -> Option<&mut Drive> {
        let i = self.selected();
        self.drives[i].as_mut()
    }

    fn present(&self) -> bool {
        self.drives[self.selected()].is_some()
    }

    fn sector_count(&self) -> u32 {
        if self.count == 0 {
            256
        } else {
            self.count as u32
        }
    }

    /// Start sector from the task file, in LBA or CHS addressing.
    fn address(&self) -> u64 {
        if self.device & 0x40 != 0 {
            (self.lba[0] as u64)
                | (self.lba[1] as u64) << 8
                | (self.lba[2] as u64) << 16
                | ((self.device & 0x0F) as u64) << 24
        } else {
            let sector = self.lba[0] as u64;
            let cyl = self.lba[1] as u64 | (self.lba[2] as u64) << 8;
            let head = (self.device & 0x0F) as u64;
            (cyl * HEADS + head) * SPT + sector.saturating_sub(1)
        }
    }

    fn set_address(&mut self, lba: u64) {
        if self.device & 0x40 != 0 {
            self.lba = [lba as u8, (lba >> 8) as u8, (lba >> 16) as u8];
            self.device = (self.device & 0xF0) | ((lba >> 24) as u8 & 0x0F);
        }
    }

    fn abort(&mut self, err: u8) {
        self.error = err;
        self.status = ST_DRDY | ST_ERR;
        self.transfer = Transfer::None;
    }

    fn finish(&mut self) {
        self.error = 0;
        self.status = ST_DRDY | ST_DSC;
        self.transfer = Transfer::None;
    }

    fn load_sector(&mut self, lba: u64, remaining: u32) {
        let mut buf = std::mem::take(&mut self.buf);
        let res = self.drive().map(|d| d.disk.read_sectors(lba, &mut buf));
        self.buf = buf;
        match res {
            Some(Ok(())) => {
                self.pos = 0;
                self.transfer = Transfer::Read {
                    next_lba: lba + 1,
                    remaining,
                };
                self.status = ST_DRDY | ST_DSC | ST_DRQ;
                self.set_address(lba);
            }
            Some(Err(e)) => {
                log::warn!("ATA read at lba {lba} failed: {e}");
                self.abort(if matches!(e, cardbox_core::Error::OutOfRange { .. }) {
                    ERR_IDNF
                } else {
                    ERR_UNC
                });
            }
            None => self.abort(ERR_ABRT),
        }
    }

    fn identify(&mut self) {
        let Some(d) = self.drive() else {
            return self.abort(ERR_ABRT);
        };
        let total = d.disk.sector_count();
        let mut w = [0u16; 256];
        let lba28 = total.min(0x0FFF_FFFF) as u32;
        let cyls = (total / (HEADS * SPT)).clamp(1, 16383) as u16;
        w[0] = 0x0040; // fixed device
        w[1] = cyls;
        w[3] = HEADS as u16;
        w[6] = SPT as u16;
        put_string(&mut w[10..20], "CB0000000001");
        put_string(&mut w[23..27], "0.1");
        put_string(&mut w[27..47], "CardBox HARDDISK");
        w[47] = 0x8001; // READ/WRITE MULTIPLE: 1 sector
        w[49] = 0x0200; // LBA supported
        w[53] = 0x0001; // words 54-58 valid
        w[54] = cyls;
        w[55] = HEADS as u16;
        w[56] = SPT as u16;
        let chs = cyls as u32 * HEADS as u32 * SPT as u32;
        w[57] = chs as u16;
        w[58] = (chs >> 16) as u16;
        w[60] = lba28 as u16;
        w[61] = (lba28 >> 16) as u16;
        w[80] = 0x007E; // ATA-1..ATA-6
        for (i, word) in w.iter().enumerate() {
            self.buf[i * 2..i * 2 + 2].copy_from_slice(&word.to_le_bytes());
        }
        self.pos = 0;
        self.transfer = Transfer::Identify;
        self.status = ST_DRDY | ST_DSC | ST_DRQ;
    }

    fn command(&mut self, cmd: u8) {
        if !self.present() {
            // Commands to a missing drive are ignored; status reads 0.
            return;
        }
        self.error = 0;
        match cmd {
            0x20 | 0x21 => {
                let n = self.sector_count();
                self.load_sector(self.address(), n - 1);
            }
            0x30 | 0x31 => {
                self.pos = 0;
                self.transfer = Transfer::Write {
                    lba: self.address(),
                    remaining: self.sector_count() - 1,
                };
                self.status = ST_DRDY | ST_DSC | ST_DRQ;
            }
            0xEC => self.identify(),
            0xE7 | 0xEA => {
                let ok = self
                    .drive()
                    .map(|d| d.disk.flush().is_ok())
                    .unwrap_or(false);
                if ok {
                    self.finish()
                } else {
                    self.abort(ERR_ABRT)
                }
            }
            0x91 | 0xEF | 0x10..=0x1F | 0x40 | 0x41 | 0x70 => self.finish(), // accepted no-ops
            0x08 => {
                // DEVICE RESET (ATAPI only)
                self.abort(ERR_ABRT)
            }
            _ => {
                log::debug!("ATA: unsupported command {cmd:#04x}");
                self.abort(ERR_ABRT)
            }
        }
    }

    fn data_read16(&mut self) -> u16 {
        if self.status & ST_DRQ == 0
            || matches!(self.transfer, Transfer::Write { .. } | Transfer::None)
        {
            return 0xFFFF;
        }
        let v = u16::from_le_bytes([self.buf[self.pos], self.buf[self.pos + 1]]);
        self.pos += 2;
        if self.pos >= SECTOR_SIZE {
            match self.transfer {
                Transfer::Read {
                    next_lba,
                    remaining,
                } if remaining > 0 => self.load_sector(next_lba, remaining - 1),
                _ => self.finish(),
            }
        }
        v
    }

    fn data_write16(&mut self, v: u16) {
        let Transfer::Write { lba, remaining } = self.transfer else {
            return;
        };
        if self.status & ST_DRQ == 0 {
            return;
        }
        self.buf[self.pos..self.pos + 2].copy_from_slice(&v.to_le_bytes());
        self.pos += 2;
        if self.pos < SECTOR_SIZE {
            return;
        }
        let buf = std::mem::take(&mut self.buf);
        let res = self.drive().map(|d| d.disk.write_sectors(lba, &buf));
        self.buf = buf;
        match res {
            Some(Ok(())) => {
                self.set_address(lba);
                if remaining > 0 {
                    self.pos = 0;
                    self.transfer = Transfer::Write {
                        lba: lba + 1,
                        remaining: remaining - 1,
                    };
                } else {
                    self.finish();
                }
            }
            Some(Err(e)) => {
                log::warn!("ATA write at lba {lba} failed: {e}");
                self.abort(if matches!(e, cardbox_core::Error::OutOfRange { .. }) {
                    ERR_IDNF
                } else {
                    ERR_UNC
                });
            }
            None => self.abort(ERR_ABRT),
        }
    }

    fn status(&self) -> u8 {
        if self.present() { self.status } else { 0 }
    }

    fn soft_reset(&mut self) {
        self.transfer = Transfer::None;
        self.status = ST_DRDY | ST_DSC;
        self.error = 0x01;
        self.count = 1;
        self.lba = [1, 0, 0];
        self.device = 0xA0;
    }
}

fn put_string(words: &mut [u16], s: &str) {
    let mut bytes = s.as_bytes().to_vec();
    bytes.resize(words.len() * 2, b' ');
    for (w, pair) in words.iter_mut().zip(bytes.chunks(2)) {
        *w = (pair[0] as u16) << 8 | pair[1] as u16;
    }
}

impl PortDevice for AtaController {
    /// Offsets 0..=7 are the command block; offset 8 is the control port.
    fn read(&mut self, offset: u16, size: u8) -> u32 {
        match offset {
            0 => match size {
                1 => self.data_read16() as u32 & 0xFF,
                2 => self.data_read16() as u32,
                _ => self.data_read16() as u32 | (self.data_read16() as u32) << 16,
            },
            1 => self.error as u32,
            2 => self.count as u32,
            3..=5 => self.lba[offset as usize - 3] as u32,
            6 => self.device as u32,
            7 | 8 => self.status() as u32, // 8 = alternate status
            _ => 0xFF,
        }
    }

    fn write(&mut self, offset: u16, size: u8, value: u32) {
        match offset {
            0 => {
                self.data_write16(value as u16);
                if size == 4 {
                    self.data_write16((value >> 16) as u16);
                }
            }
            1 => self.features = value as u8,
            2 => self.count = value as u8,
            3..=5 => self.lba[offset as usize - 3] = value as u8,
            6 => self.device = value as u8 | 0xA0,
            7 => self.command(value as u8),
            8 => {
                self.nien = value & 0x02 != 0;
                if value & 0x04 != 0 {
                    self.soft_reset();
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cardbox_core::disk::{DiskFormat, create_disk};

    fn ctrl() -> (tempfile::TempDir, AtaController) {
        let dir = tempfile::tempdir().unwrap();
        let mut d = create_disk(&dir.path().join("d.cbd"), 8 << 20, DiskFormat::Cbd).unwrap();
        let mut s = vec![0u8; 1024];
        s[0] = 0x11;
        s[512] = 0x22;
        d.write_sectors(5, &s).unwrap();
        (dir, AtaController::new(Some(d), None))
    }

    fn setup_lba(c: &mut AtaController, lba: u32, count: u8) {
        c.write(6, 1, 0xE0 | (lba >> 24) & 0xF);
        c.write(2, 1, count as u32);
        c.write(3, 1, lba & 0xFF);
        c.write(4, 1, (lba >> 8) & 0xFF);
        c.write(5, 1, (lba >> 16) & 0xFF);
    }

    #[test]
    fn read_two_sectors() {
        let (_d, mut c) = ctrl();
        setup_lba(&mut c, 5, 2);
        c.write(7, 1, 0x20);
        assert_eq!(c.read(7, 1) as u8 & ST_DRQ, ST_DRQ);
        let first: Vec<u32> = (0..256).map(|_| c.read(0, 2)).collect();
        assert_eq!(first[0], 0x11);
        assert_eq!(c.read(7, 1) as u8 & ST_DRQ, ST_DRQ, "second sector ready");
        let second: Vec<u32> = (0..128).map(|_| c.read(0, 4)).collect();
        assert_eq!(second[0], 0x22);
        assert_eq!(c.read(7, 1) as u8, ST_DRDY | ST_DSC);
    }

    #[test]
    fn write_then_read_chs() {
        let (_d, mut c) = ctrl();
        // CHS 0/0/1 is LBA 0
        c.write(6, 1, 0xA0);
        c.write(2, 1, 1);
        c.write(3, 1, 1);
        c.write(4, 1, 0);
        c.write(5, 1, 0);
        c.write(7, 1, 0x30);
        for i in 0..256u32 {
            c.write(0, 2, i);
        }
        assert_eq!(c.read(7, 1) as u8 & (ST_DRQ | ST_ERR), 0);
        setup_lba(&mut c, 0, 1);
        c.write(7, 1, 0x20);
        assert_eq!(c.read(0, 2), 0);
        assert_eq!(c.read(0, 2), 1);
    }

    #[test]
    fn identify_and_errors() {
        let (_d, mut c) = ctrl();
        c.write(6, 1, 0xA0);
        c.write(7, 1, 0xEC);
        let w: Vec<u32> = (0..256).map(|_| c.read(0, 2)).collect();
        assert_eq!(w[49] & 0x200, 0x200);
        assert_eq!(w[60] | w[61] << 16, 16384);
        assert_eq!(w[27], u32::from(u16::from_be_bytes(*b"Ca")));
        setup_lba(&mut c, 1 << 20, 1);
        c.write(7, 1, 0x20);
        assert_eq!(c.read(7, 1) as u8 & ST_ERR, ST_ERR);
        assert_eq!(c.read(1, 1) as u8, ERR_IDNF);
        c.write(6, 1, 0xB0); // slave: absent
        assert_eq!(c.read(7, 1), 0);
    }
}
