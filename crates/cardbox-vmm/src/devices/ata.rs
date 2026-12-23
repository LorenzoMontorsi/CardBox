//! ATA (IDE) channel, PIO mode, with hard disks and ATAPI CD-ROM drives.
//!
//! Primary channel: ports 0x1F0-0x1F7 + 0x3F6, IRQ 14.
//! Secondary channel: ports 0x170-0x177 + 0x376, IRQ 15.
//! The control port is mapped at offset 8.

use super::PortDevice;
use super::chipset::ChipsetHandle;
use cardbox_core::disk::{BlockDevice, SECTOR_SIZE};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

pub const PRIMARY_CMD: u16 = 0x1F0;
pub const PRIMARY_CTRL: u16 = 0x3F6;
pub const SECONDARY_CMD: u16 = 0x170;
pub const SECONDARY_CTRL: u16 = 0x376;

const ST_ERR: u8 = 0x01;
const ST_DRQ: u8 = 0x08;
const ST_DSC: u8 = 0x10;
const ST_DRDY: u8 = 0x40;
const ST_BSY: u8 = 0x80;
const ERR_ABRT: u8 = 0x04;
const ERR_IDNF: u8 = 0x10;
const ERR_UNC: u8 = 0x40;

const HEADS: u64 = 16;
const SPT: u64 = 63;
const CD_SECTOR: usize = 2048;

// SCSI sense keys / additional sense codes.
const SENSE_NOT_READY: u8 = 0x02;
const SENSE_ILLEGAL_REQUEST: u8 = 0x05;
const ASC_INVALID_OPCODE: u8 = 0x20;
const ASC_LBA_OUT_OF_RANGE: u8 = 0x21;
const ASC_INVALID_FIELD: u8 = 0x24;
const ASC_MEDIUM_NOT_PRESENT: u8 = 0x3A;

/// Read-only CD/DVD image (ISO 9660, 2048-byte sectors).
pub struct Cdrom {
    file: Option<File>,
    sectors: u64,
    sense: (u8, u8),
}

impl Cdrom {
    pub fn open(path: &Path) -> std::io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        Ok(Cdrom {
            file: Some(file),
            sectors: len / CD_SECTOR as u64,
            sense: (0, 0),
        })
    }

    /// A drive with no disc inserted.
    pub fn empty() -> Self {
        Cdrom {
            file: None,
            sectors: 0,
            sense: (0, 0),
        }
    }

    fn read(&mut self, lba: u64, count: usize, out: &mut Vec<u8>) -> std::io::Result<()> {
        let f = self.file.as_mut().ok_or(std::io::ErrorKind::NotFound)?;
        let start = out.len();
        out.resize(start + count * CD_SECTOR, 0);
        f.seek(SeekFrom::Start(lba * CD_SECTOR as u64))?;
        f.read_exact(&mut out[start..])
    }
}

pub enum AtaDevice {
    Disk(Box<dyn BlockDevice>),
    Cdrom(Cdrom),
}

impl AtaDevice {
    fn is_atapi(&self) -> bool {
        matches!(self, AtaDevice::Cdrom(_))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Transfer {
    None,
    /// Guest reads `buf`; then `remaining` more sectors starting at `next_lba`.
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
    /// Receiving a 12-byte ATAPI command packet.
    Packet,
    /// ATAPI data-in: `buf` holds the current chunk; `next_lba`/`remaining`
    /// describe CD sectors still to send (READ commands only).
    PacketData {
        next_lba: u64,
        remaining: u32,
    },
}

pub struct AtaChannel {
    devices: [Option<AtaDevice>; 2],
    irq: u8,
    chipset: Option<ChipsetHandle>,
    error: u8,
    count: u8,
    lba: [u8; 3],
    device: u8,
    status: u8,
    nien: bool,
    buf: Vec<u8>,
    pos: usize,
    transfer: Transfer,
    /// Byte count limit for the current ATAPI command.
    byte_limit: usize,
}

impl AtaChannel {
    pub fn new(
        master: Option<AtaDevice>,
        slave: Option<AtaDevice>,
        irq: u8,
        chipset: Option<ChipsetHandle>,
    ) -> Self {
        let mut c = AtaChannel {
            devices: [master, slave],
            irq,
            chipset,
            error: 0x01,
            count: 1,
            lba: [1, 0, 0],
            device: 0xA0,
            status: ST_DRDY | ST_DSC,
            nien: false,
            buf: vec![0; SECTOR_SIZE],
            pos: 0,
            transfer: Transfer::None,
            byte_limit: 0,
        };
        c.set_signature();
        c
    }

    fn empty(&self) -> bool {
        self.devices.iter().all(Option::is_none)
    }

    fn selected(&self) -> usize {
        ((self.device >> 4) & 1) as usize
    }

    fn dev(&mut self) -> Option<&mut AtaDevice> {
        let i = self.selected();
        self.devices[i].as_mut()
    }

    fn present(&self) -> bool {
        self.devices[self.selected()].is_some()
    }

    fn selected_is_atapi(&self) -> bool {
        self.devices[self.selected()]
            .as_ref()
            .is_some_and(AtaDevice::is_atapi)
    }

    /// Device signature left in the task file after reset/diagnostics.
    fn set_signature(&mut self) {
        self.count = 1;
        self.lba = if self.selected_is_atapi() {
            [1, 0x14, 0xEB]
        } else {
            [1, 0, 0]
        };
        self.device &= 0xF0;
        self.status = if self.selected_is_atapi() {
            0
        } else {
            ST_DRDY | ST_DSC
        };
    }

    fn raise_irq(&self) {
        if !self.nien {
            if let Some(c) = &self.chipset {
                c.pulse_irq(self.irq);
            }
        }
    }

    fn sector_count(&self) -> u32 {
        if self.count == 0 {
            256
        } else {
            self.count as u32
        }
    }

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
        self.raise_irq();
    }

    fn finish(&mut self) {
        self.error = 0;
        self.status = ST_DRDY | ST_DSC;
        self.transfer = Transfer::None;
    }

    fn disk_error(e: &cardbox_core::Error) -> u8 {
        if matches!(e, cardbox_core::Error::OutOfRange { .. }) {
            ERR_IDNF
        } else {
            ERR_UNC
        }
    }

    // ---- ATA disks -----------------------------------------------------

    fn load_sector(&mut self, lba: u64, remaining: u32) {
        let mut buf = std::mem::take(&mut self.buf);
        buf.resize(SECTOR_SIZE, 0);
        let res = match self.dev() {
            Some(AtaDevice::Disk(d)) => Some(d.read_sectors(lba, &mut buf)),
            _ => None,
        };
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
                self.raise_irq();
            }
            Some(Err(e)) => {
                log::warn!("ATA read at lba {lba} failed: {e}");
                self.abort(Self::disk_error(&e));
            }
            None => self.abort(ERR_ABRT),
        }
    }

    fn identify(&mut self, packet: bool) {
        let mut w = [0u16; 256];
        match self.dev() {
            Some(AtaDevice::Disk(d)) if !packet => {
                let total = d.disk_sectors();
                let lba28 = total.min(0x0FFF_FFFF) as u32;
                let cyls = (total / (HEADS * SPT)).clamp(1, 16383) as u16;
                w[0] = 0x0040;
                w[1] = cyls;
                w[3] = HEADS as u16;
                w[6] = SPT as u16;
                put_string(&mut w[27..47], "CardBox HARDDISK");
                w[47] = 0x8001;
                w[49] = 0x0200;
                w[53] = 0x0001;
                w[54] = cyls;
                w[55] = HEADS as u16;
                w[56] = SPT as u16;
                let chs = cyls as u32 * HEADS as u32 * SPT as u32;
                w[57] = chs as u16;
                w[58] = (chs >> 16) as u16;
                w[60] = lba28 as u16;
                w[61] = (lba28 >> 16) as u16;
                w[80] = 0x007E;
            }
            Some(AtaDevice::Cdrom(_)) if packet => {
                w[0] = 0x85C0; // ATAPI, CD-ROM, removable, 50 us DRQ, 12-byte packets
                put_string(&mut w[27..47], "CardBox CD-ROM");
                w[49] = 0x0200;
                w[53] = 0x0003;
                w[80] = 0x007E;
            }
            Some(AtaDevice::Cdrom(_)) => {
                // ATA IDENTIFY on an ATAPI device: abort and show the signature.
                self.set_signature();
                return self.abort(ERR_ABRT);
            }
            _ => return self.abort(ERR_ABRT),
        }
        put_string(&mut w[10..20], "CB0000000001");
        put_string(&mut w[23..27], "0.2");
        self.buf.resize(SECTOR_SIZE, 0);
        for (i, word) in w.iter().enumerate() {
            self.buf[i * 2..i * 2 + 2].copy_from_slice(&word.to_le_bytes());
        }
        self.pos = 0;
        self.transfer = Transfer::Identify;
        self.status = ST_DRDY | ST_DSC | ST_DRQ;
        self.raise_irq();
    }

    fn command(&mut self, cmd: u8) {
        if !self.present() {
            return;
        }
        self.error = 0;
        let atapi = self.selected_is_atapi();
        match cmd {
            0x20 | 0x21 if !atapi => {
                let n = self.sector_count();
                self.load_sector(self.address(), n - 1);
            }
            0x30 | 0x31 if !atapi => {
                self.pos = 0;
                self.buf.resize(SECTOR_SIZE, 0);
                self.transfer = Transfer::Write {
                    lba: self.address(),
                    remaining: self.sector_count() - 1,
                };
                self.status = ST_DRDY | ST_DSC | ST_DRQ;
            }
            0xEC => self.identify(false),
            0xA1 => self.identify(true),
            0xA0 if atapi => {
                if self.error & 1 != 0 {
                    return self.abort(ERR_ABRT);
                }
                let limit = self.lba[1] as usize | (self.lba[2] as usize) << 8;
                self.byte_limit = if limit == 0 || limit == 0xFFFF {
                    0xFFFE
                } else {
                    limit & !1
                };
                self.buf.clear();
                self.buf.resize(12, 0);
                self.pos = 0;
                self.count = 0x01; // CoD=1, IO=0: send the command packet
                self.transfer = Transfer::Packet;
                self.status = ST_DRDY | ST_DRQ;
            }
            0x90 => {
                // EXECUTE DEVICE DIAGNOSTIC
                self.set_signature();
                self.error = 0x01;
                self.raise_irq();
            }
            0x08 if atapi => {
                // DEVICE RESET
                self.set_signature();
                self.error = 0x01;
            }
            0xE7 | 0xEA => {
                let ok = match self.dev() {
                    Some(AtaDevice::Disk(d)) => d.flush().is_ok(),
                    _ => true,
                };
                if ok {
                    self.finish();
                    self.raise_irq();
                } else {
                    self.abort(ERR_ABRT)
                }
            }
            0x91 | 0xEF | 0x10..=0x1F | 0x40 | 0x41 | 0x70 | 0xE0..=0xE3 | 0xE5 | 0xC6 => {
                if cmd == 0xE5 {
                    self.count = 0xFF; // CHECK POWER MODE: active
                }
                self.finish();
                self.raise_irq();
            }
            _ => {
                log::debug!("ATA: unsupported command {cmd:#04x}");
                self.abort(ERR_ABRT)
            }
        }
    }

    // ---- ATAPI -----------------------------------------------------------

    fn atapi_check_condition(&mut self, key: u8, asc: u8) {
        if let Some(AtaDevice::Cdrom(cd)) = self.dev() {
            cd.sense = (key, asc);
        }
        self.error = key << 4 | ERR_ABRT;
        self.status = ST_DRDY | ST_ERR;
        self.count = 0x03;
        self.transfer = Transfer::None;
        self.raise_irq();
    }

    fn atapi_complete(&mut self) {
        self.error = 0;
        self.status = ST_DRDY | ST_DSC;
        self.count = 0x03; // IO=1, CoD=1: status phase
        self.transfer = Transfer::None;
        self.raise_irq();
    }

    /// Starts a data-in phase with `data` (already truncated by the caller).
    fn atapi_send(&mut self, data: Vec<u8>) {
        if data.is_empty() {
            return self.atapi_complete();
        }
        self.buf = data;
        self.start_chunk(Transfer::PacketData {
            next_lba: 0,
            remaining: 0,
        });
    }

    fn start_chunk(&mut self, t: Transfer) {
        let n = self.buf.len().min(self.byte_limit.max(2));
        self.lba[1] = n as u8;
        self.lba[2] = (n >> 8) as u8;
        self.pos = 0;
        self.count = 0x02; // IO=1, CoD=0: data to host
        self.status = ST_DRDY | ST_DSC | ST_DRQ;
        self.transfer = t;
        self.raise_irq();
    }

    /// Loads the next CD sectors of a READ into `buf`.
    fn atapi_read_chunk(&mut self, lba: u64, remaining: u32) {
        let per_chunk = (self.byte_limit / CD_SECTOR).clamp(1, 32) as u32;
        let n = per_chunk.min(remaining);
        let mut buf = Vec::with_capacity(n as usize * CD_SECTOR);
        let res = match self.dev() {
            Some(AtaDevice::Cdrom(cd)) => cd.read(lba, n as usize, &mut buf),
            _ => Err(std::io::ErrorKind::NotFound.into()),
        };
        match res {
            Ok(()) => {
                self.buf = buf;
                let saved = self.byte_limit;
                self.byte_limit = self.buf.len();
                self.start_chunk(Transfer::PacketData {
                    next_lba: lba + n as u64,
                    remaining: remaining - n,
                });
                self.byte_limit = saved;
            }
            Err(e) => {
                log::warn!("CD-ROM read at {lba} failed: {e}");
                self.atapi_check_condition(SENSE_ILLEGAL_REQUEST, ASC_LBA_OUT_OF_RANGE);
            }
        }
    }

    fn atapi_command(&mut self) {
        let cdb: [u8; 12] = self.buf[..12].try_into().unwrap();
        let Some(AtaDevice::Cdrom(cd)) = self.dev() else {
            return self.abort(ERR_ABRT);
        };
        let sectors = cd.sectors;
        let has_media = cd.file.is_some();
        let be16 = |i: usize| u16::from_be_bytes([cdb[i], cdb[i + 1]]) as usize;
        let be32 = |i: usize| u32::from_be_bytes([cdb[i], cdb[i + 1], cdb[i + 2], cdb[i + 3]]);
        let needs_media = matches!(cdb[0], 0x00 | 0x25 | 0x28 | 0xA8 | 0x43);
        if needs_media && !has_media {
            return self.atapi_check_condition(SENSE_NOT_READY, ASC_MEDIUM_NOT_PRESENT);
        }
        let reply =
            |data: Vec<u8>, alloc: usize| -> Vec<u8> { data.into_iter().take(alloc).collect() };
        match cdb[0] {
            0x00 | 0x1B | 0x1E | 0x35 | 0xBB | 0x55 => self.atapi_complete(),
            0x03 => {
                let (key, asc) = std::mem::take(&mut cd.sense);
                let mut s = vec![0u8; 18];
                s[0] = 0x70;
                s[2] = key;
                s[7] = 10;
                s[12] = asc;
                self.atapi_send(reply(s, cdb[4] as usize));
            }
            0x12 => {
                let mut d = vec![0x05, 0x80, 0x00, 0x21, 31, 0, 0, 0];
                d.extend_from_slice(b"CardBox CD-ROM          0.2 ");
                d.resize(36, b' ');
                self.atapi_send(reply(d, cdb[4] as usize));
            }
            0x25 => {
                let mut d = (sectors.saturating_sub(1) as u32).to_be_bytes().to_vec();
                d.extend_from_slice(&(CD_SECTOR as u32).to_be_bytes());
                self.atapi_send(d);
            }
            0x28 | 0xA8 => {
                let lba = be32(2) as u64;
                let count = if cdb[0] == 0x28 {
                    be16(7) as u32
                } else {
                    be32(6)
                };
                if count == 0 {
                    return self.atapi_complete();
                }
                if lba + count as u64 > sectors {
                    return self.atapi_check_condition(SENSE_ILLEGAL_REQUEST, ASC_LBA_OUT_OF_RANGE);
                }
                self.atapi_read_chunk(lba, count);
            }
            0x43 => {
                let msf = cdb[1] & 2 != 0;
                let format = if cdb[2] & 0x0F != 0 {
                    cdb[2] & 0x0F
                } else {
                    cdb[9] >> 6
                };
                let addr = |lba: u64| -> [u8; 4] {
                    if msf {
                        let f = lba + 150;
                        [0, (f / 75 / 60) as u8, (f / 75 % 60) as u8, (f % 75) as u8]
                    } else {
                        (lba as u32).to_be_bytes()
                    }
                };
                let d = match format {
                    0 => {
                        let mut d = vec![0, 0, 1, 1];
                        d.extend_from_slice(&[0, 0x14, 1, 0]);
                        d.extend_from_slice(&addr(0));
                        d.extend_from_slice(&[0, 0x14, 0xAA, 0]);
                        d.extend_from_slice(&addr(sectors));
                        d
                    }
                    1 => {
                        let mut d = vec![0, 0, 1, 1, 0, 0x14, 1, 0];
                        d.extend_from_slice(&addr(0));
                        d
                    }
                    _ => {
                        return self.atapi_check_condition(SENSE_ILLEGAL_REQUEST, ASC_INVALID_FIELD);
                    }
                };
                let mut d = d;
                let len = (d.len() - 2) as u16;
                d[0..2].copy_from_slice(&len.to_be_bytes());
                self.atapi_send(reply(d, be16(7)));
            }
            0x46 => {
                let mut d = vec![0u8; 8];
                d[3] = 4;
                d[7] = if has_media { 0x08 } else { 0 }; // current profile: CD-ROM
                self.atapi_send(reply(d, be16(7)));
            }
            0x4A => {
                if cdb[1] & 1 == 0 {
                    return self.atapi_check_condition(SENSE_ILLEGAL_REQUEST, ASC_INVALID_FIELD);
                }
                let d = vec![0, 6, 0x04, 0x10, 0, if has_media { 0x02 } else { 0 }, 0, 0];
                self.atapi_send(reply(d, be16(7)));
            }
            0x5A => {
                let page = cdb[2] & 0x3F;
                let mut d = vec![0u8; 8];
                d[2] = 0x70; // medium type unknown / no disc reported via event status
                if page == 0x2A || page == 0x3F {
                    let mut p = vec![0u8; 20];
                    p[0] = 0x2A;
                    p[1] = 18;
                    p[2] = 0x03; // reads CD-R/RW
                    p[4] = 0x71;
                    p[6] = 0x29; // tray, eject, lock
                    p[8..10].copy_from_slice(&(706u16).to_be_bytes());
                    d.extend_from_slice(&p);
                }
                let len = (d.len() - 2) as u16;
                d[0..2].copy_from_slice(&len.to_be_bytes());
                self.atapi_send(reply(d, be16(7)));
            }
            0xBD => self.atapi_send(reply(vec![0u8; 8], be16(8))),
            op => {
                log::debug!("ATAPI: unsupported command {op:#04x}");
                self.atapi_check_condition(SENSE_ILLEGAL_REQUEST, ASC_INVALID_OPCODE);
            }
        }
    }

    // ---- data port -------------------------------------------------------

    fn data_read16(&mut self) -> u16 {
        if self.status & ST_DRQ == 0 {
            return 0xFFFF;
        }
        let limit = match self.transfer {
            Transfer::Read { .. } | Transfer::Identify => SECTOR_SIZE,
            Transfer::PacketData { .. } => self.lba[1] as usize | (self.lba[2] as usize) << 8,
            _ => return 0xFFFF,
        };
        let b0 = self.buf.get(self.pos).copied().unwrap_or(0);
        let b1 = self.buf.get(self.pos + 1).copied().unwrap_or(0);
        self.pos += 2;
        if self.pos >= limit {
            match self.transfer {
                Transfer::Read {
                    next_lba,
                    remaining,
                } if remaining > 0 => self.load_sector(next_lba, remaining - 1),
                Transfer::PacketData {
                    next_lba,
                    remaining,
                } => {
                    if self.pos < self.buf.len() {
                        // More bytes of the current reply than the byte limit.
                        self.buf.drain(..self.pos);
                        self.start_chunk(self.transfer);
                    } else if remaining > 0 {
                        self.atapi_read_chunk(next_lba, remaining);
                    } else {
                        self.atapi_complete();
                    }
                }
                _ => self.finish(),
            }
        }
        u16::from_le_bytes([b0, b1])
    }

    fn data_write16(&mut self, v: u16) {
        if self.status & ST_DRQ == 0 {
            return;
        }
        match self.transfer {
            Transfer::Packet => {
                self.buf[self.pos..self.pos + 2].copy_from_slice(&v.to_le_bytes());
                self.pos += 2;
                if self.pos >= 12 {
                    self.status = ST_DRDY | ST_BSY;
                    self.atapi_command();
                }
            }
            Transfer::Write { lba, remaining } => {
                self.buf[self.pos..self.pos + 2].copy_from_slice(&v.to_le_bytes());
                self.pos += 2;
                if self.pos < SECTOR_SIZE {
                    return;
                }
                let buf = std::mem::take(&mut self.buf);
                let res = match self.dev() {
                    Some(AtaDevice::Disk(d)) => Some(d.write_sectors(lba, &buf)),
                    _ => None,
                };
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
                        self.raise_irq();
                    }
                    Some(Err(e)) => {
                        log::warn!("ATA write at lba {lba} failed: {e}");
                        self.abort(Self::disk_error(&e));
                    }
                    None => self.abort(ERR_ABRT),
                }
            }
            _ => {}
        }
    }

    fn status(&self) -> u8 {
        if self.present() { self.status } else { 0 }
    }

    fn soft_reset(&mut self) {
        self.transfer = Transfer::None;
        self.error = 0x01;
        self.device = 0xA0;
        self.set_signature();
    }
}

trait DiskSectors {
    fn disk_sectors(&self) -> u64;
}

impl DiskSectors for Box<dyn BlockDevice> {
    fn disk_sectors(&self) -> u64 {
        self.sector_count()
    }
}

fn put_string(words: &mut [u16], s: &str) {
    let mut bytes = s.as_bytes().to_vec();
    bytes.resize(words.len() * 2, b' ');
    for (w, pair) in words.iter_mut().zip(bytes.chunks(2)) {
        *w = (pair[0] as u16) << 8 | pair[1] as u16;
    }
}

impl PortDevice for AtaChannel {
    /// Offsets 0..=7 are the command block; offset 8 is the control port.
    fn read(&mut self, offset: u16, size: u8) -> u32 {
        if self.empty() {
            return 0xFF; // floating bus: no devices on this channel
        }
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
            7 | 8 => self.status() as u32,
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
            1 => {} // features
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

    fn disk_channel() -> (tempfile::TempDir, AtaChannel) {
        let dir = tempfile::tempdir().unwrap();
        let mut d = create_disk(&dir.path().join("d.cbd"), 8 << 20, DiskFormat::Cbd).unwrap();
        let mut s = vec![0u8; 1024];
        s[0] = 0x11;
        s[512] = 0x22;
        d.write_sectors(5, &s).unwrap();
        (
            dir,
            AtaChannel::new(Some(AtaDevice::Disk(d)), None, 14, None),
        )
    }

    fn setup_lba(c: &mut AtaChannel, lba: u32, count: u8) {
        c.write(6, 1, 0xE0 | (lba >> 24) & 0xF);
        c.write(2, 1, count as u32);
        c.write(3, 1, lba & 0xFF);
        c.write(4, 1, (lba >> 8) & 0xFF);
        c.write(5, 1, (lba >> 16) & 0xFF);
    }

    #[test]
    fn read_two_sectors() {
        let (_d, mut c) = disk_channel();
        setup_lba(&mut c, 5, 2);
        c.write(7, 1, 0x20);
        assert_eq!(c.read(7, 1) as u8 & ST_DRQ, ST_DRQ);
        let first: Vec<u32> = (0..256).map(|_| c.read(0, 2)).collect();
        assert_eq!(first[0], 0x11);
        let second: Vec<u32> = (0..128).map(|_| c.read(0, 4)).collect();
        assert_eq!(second[0], 0x22);
        assert_eq!(c.read(7, 1) as u8, ST_DRDY | ST_DSC);
    }

    #[test]
    fn write_then_read_chs() {
        let (_d, mut c) = disk_channel();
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
    fn identify_signature_and_empty_channel() {
        let (_d, mut c) = disk_channel();
        c.write(6, 1, 0xA0);
        c.write(7, 1, 0xEC);
        let w: Vec<u32> = (0..256).map(|_| c.read(0, 2)).collect();
        assert_eq!(w[49] & 0x200, 0x200);
        assert_eq!(w[60] | w[61] << 16, 16384);
        setup_lba(&mut c, 1 << 20, 1);
        c.write(7, 1, 0x20);
        assert_eq!(c.read(1, 1) as u8, ERR_IDNF);
        c.write(6, 1, 0xB0);
        assert_eq!(c.read(7, 1), 0, "absent slave");
        let mut empty = AtaChannel::new(None, None, 15, None);
        assert_eq!(empty.read(7, 1), 0xFF);
        empty.write(2, 1, 0x55);
        assert_eq!(empty.read(2, 1), 0xFF);
    }

    fn packet(c: &mut AtaChannel, cdb: [u8; 12], limit: u16) {
        c.write(4, 1, (limit & 0xFF) as u32);
        c.write(5, 1, (limit >> 8) as u32);
        c.write(7, 1, 0xA0);
        assert_eq!(c.read(2, 1), 1, "CoD");
        for pair in cdb.chunks(2) {
            c.write(0, 2, u16::from_le_bytes([pair[0], pair[1]]) as u32);
        }
    }

    fn read_bytes(c: &mut AtaChannel) -> Vec<u8> {
        let n = c.read(4, 1) as usize | (c.read(5, 1) as usize) << 8;
        (0..n / 2)
            .flat_map(|_| (c.read(0, 2) as u16).to_le_bytes())
            .collect()
    }

    #[test]
    fn atapi_signature_inquiry_capacity_read() {
        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("x.iso");
        let mut data = vec![0u8; CD_SECTOR * 40];
        data[CD_SECTOR * 16] = 1;
        data[CD_SECTOR * 16 + 1..CD_SECTOR * 16 + 6].copy_from_slice(b"CD001");
        data[CD_SECTOR * 39] = 0x99;
        std::fs::write(&iso, &data).unwrap();
        let mut c = AtaChannel::new(
            Some(AtaDevice::Cdrom(Cdrom::open(&iso).unwrap())),
            None,
            15,
            None,
        );
        assert_eq!((c.read(4, 1), c.read(5, 1)), (0x14, 0xEB));
        c.write(7, 1, 0xEC);
        assert_eq!(c.read(1, 1) as u8 & ERR_ABRT, ERR_ABRT);
        c.write(7, 1, 0xA1);
        let w0 = c.read(0, 2);
        assert_eq!(w0, 0x85C0);
        for _ in 1..256 {
            c.read(0, 2);
        }

        packet(&mut c, [0x12, 0, 0, 0, 36, 0, 0, 0, 0, 0, 0, 0], 0xFFFE);
        let inq = read_bytes(&mut c);
        assert_eq!(inq[0], 5);
        assert_eq!(&inq[8..15], b"CardBox");
        assert_eq!(c.read(2, 1), 3, "status phase");

        packet(&mut c, [0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], 0xFFFE);
        assert_eq!(read_bytes(&mut c), [0, 0, 0, 39, 0, 0, 8, 0]);

        // READ(10) 24 sectors from LBA 16 with a 8 KB byte limit: 3 chunks.
        packet(&mut c, [0x28, 0, 0, 0, 0, 16, 0, 0, 24, 0, 0, 0], 8192);
        let mut all = Vec::new();
        while c.read(7, 1) as u8 & ST_DRQ != 0 {
            all.extend(read_bytes(&mut c));
        }
        assert_eq!(all.len(), 24 * CD_SECTOR);
        assert_eq!(&all[1..6], b"CD001");
        assert_eq!(all[23 * CD_SECTOR], 0x99);
        assert_eq!(c.read(7, 1) as u8 & ST_ERR, 0);

        packet(&mut c, [0x28, 0, 0, 0, 0, 39, 0, 0, 2, 0, 0, 0], 0xFFFE);
        assert_eq!(c.read(7, 1) as u8 & ST_ERR, ST_ERR);
        packet(&mut c, [0x03, 0, 0, 0, 18, 0, 0, 0, 0, 0, 0, 0], 0xFFFE);
        let sense = read_bytes(&mut c);
        assert_eq!(
            (sense[2], sense[12]),
            (SENSE_ILLEGAL_REQUEST, ASC_LBA_OUT_OF_RANGE)
        );
    }
}
