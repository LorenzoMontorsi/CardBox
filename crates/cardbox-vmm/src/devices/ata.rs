//! ATA (IDE) channel, PIO mode, with hard disks and ATAPI CD-ROM drives.
//!
//! Primary channel: ports 0x1F0-0x1F7 + 0x3F6, IRQ 14.
//! Secondary channel: ports 0x170-0x177 + 0x376, IRQ 15.
//! The control port is mapped at offset 8.

use super::PortDevice;
use super::chipset::ChipsetHandle;
use crate::memory::GuestMemory;
use cardbox_core::disk::{BlockDevice, SECTOR_SIZE};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, Weak, mpsc};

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
const SENSE_UNIT_ATTENTION: u8 = 0x06;
const ASC_INVALID_OPCODE: u8 = 0x20;
const ASC_LBA_OUT_OF_RANGE: u8 = 0x21;
const ASC_INVALID_FIELD: u8 = 0x24;
const ASC_MEDIUM_CHANGED: u8 = 0x28;
const ASC_MEDIUM_NOT_PRESENT: u8 = 0x3A;

/// Read-only CD/DVD image (ISO 9660, 2048-byte sectors).
pub struct Cdrom {
    file: Option<File>,
    sectors: u64,
    pub(crate) sense: (u8, u8),
    /// The disc was changed: to be told as an error to the next command
    /// that is not a question about it...
    attention: bool,
    /// ...and as an event (2 new disc, 3 removed; 0 none) when asked.
    event: u8,
}

impl Cdrom {
    pub fn open(path: &Path) -> std::io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        Ok(Cdrom {
            file: Some(file),
            sectors: len / CD_SECTOR as u64,
            sense: (0, 0),
            attention: false,
            event: 0,
        })
    }

    /// A drive with no disc inserted.
    pub fn empty() -> Self {
        Cdrom {
            file: None,
            sectors: 0,
            sense: (0, 0),
            attention: false,
            event: 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.file.is_none()
    }

    /// Puts the disc of `other` in this drive while the machine runs, or
    /// takes the disc out if `other` is empty.
    pub(crate) fn change(&mut self, other: Cdrom) {
        self.event = if other.is_empty() { 3 } else { 2 };
        self.attention = true;
        self.file = other.file;
        self.sectors = other.sectors;
    }

    pub(crate) fn read(
        &mut self,
        lba: u64,
        count: usize,
        out: &mut Vec<u8>,
    ) -> std::io::Result<()> {
        let f = self.file.as_mut().ok_or(std::io::ErrorKind::NotFound)?;
        let start = out.len();
        out.resize(start + count * CD_SECTOR, 0);
        f.seek(SeekFrom::Start(lba * CD_SECTOR as u64))?;
        f.read_exact(&mut out[start..])
    }
}

/// Outcome of a SCSI command to the CD drive.
pub(crate) enum Scsi {
    /// Data for the host (empty: none); the command succeeded.
    Data(Vec<u8>),
    /// Send `count` CD sectors from `lba` (already checked against the
    /// disc size).
    Read { lba: u64, count: u32 },
    /// CHECK CONDITION with this sense key and additional sense code.
    Check(u8, u8),
}

impl Cdrom {
    /// Runs a SCSI/ATAPI command. On CHECK CONDITION the sense data is
    /// kept for REQUEST SENSE.
    pub(crate) fn scsi(&mut self, cdb: &[u8; 12]) -> Scsi {
        let r = self.scsi_inner(cdb);
        if let Scsi::Check(key, asc) = r {
            self.sense = (key, asc);
        }
        r
    }

    fn scsi_inner(&mut self, cdb: &[u8; 12]) -> Scsi {
        let cd = self;
        let sectors = cd.sectors;
        let has_media = cd.file.is_some();
        let be16 = |i: usize| u16::from_be_bytes([cdb[i], cdb[i + 1]]) as usize;
        let be32 = |i: usize| u32::from_be_bytes([cdb[i], cdb[i + 1], cdb[i + 2], cdb[i + 3]]);
        let needs_media = matches!(cdb[0], 0x00 | 0x25 | 0x28 | 0xA8 | 0x43);
        if cd.attention && !matches!(cdb[0], 0x03 | 0x12 | 0x46 | 0x4A) {
            cd.attention = false;
            if has_media {
                return Scsi::Check(SENSE_UNIT_ATTENTION, ASC_MEDIUM_CHANGED);
            }
        }
        if needs_media && !has_media {
            return Scsi::Check(SENSE_NOT_READY, ASC_MEDIUM_NOT_PRESENT);
        }
        let reply =
            |data: Vec<u8>, alloc: usize| -> Vec<u8> { data.into_iter().take(alloc).collect() };
        match cdb[0] {
            0x00 | 0x1B | 0x1E | 0x35 | 0xBB | 0x55 => Scsi::Data(Vec::new()),
            0x03 => {
                let (key, asc) = std::mem::take(&mut cd.sense);
                let mut s = vec![0u8; 18];
                s[0] = 0x70;
                s[2] = key;
                s[7] = 10;
                s[12] = asc;
                Scsi::Data(reply(s, cdb[4] as usize))
            }
            0x12 => {
                let mut d = vec![0x05, 0x80, 0x00, 0x21, 31, 0, 0, 0];
                d.extend_from_slice(b"CardBox CD-ROM          0.2 ");
                d.resize(36, b' ');
                Scsi::Data(reply(d, cdb[4] as usize))
            }
            0x25 => {
                let mut d = (sectors.saturating_sub(1) as u32).to_be_bytes().to_vec();
                d.extend_from_slice(&(CD_SECTOR as u32).to_be_bytes());
                Scsi::Data(d)
            }
            0x28 | 0xA8 => {
                let lba = be32(2) as u64;
                let count = if cdb[0] == 0x28 {
                    be16(7) as u32
                } else {
                    be32(6)
                };
                if count == 0 {
                    return Scsi::Data(Vec::new());
                }
                if lba + count as u64 > sectors {
                    return Scsi::Check(SENSE_ILLEGAL_REQUEST, ASC_LBA_OUT_OF_RANGE);
                }
                Scsi::Read { lba, count }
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
                        return Scsi::Check(SENSE_ILLEGAL_REQUEST, ASC_INVALID_FIELD);
                    }
                };
                let mut d = d;
                let len = (d.len() - 2) as u16;
                d[0..2].copy_from_slice(&len.to_be_bytes());
                Scsi::Data(reply(d, be16(7)))
            }
            0x46 => {
                let mut d = vec![0u8; 8];
                d[3] = 4;
                d[7] = if has_media { 0x08 } else { 0 }; // current profile: CD-ROM
                Scsi::Data(reply(d, be16(7)))
            }
            0x4A => {
                if cdb[1] & 1 == 0 {
                    return Scsi::Check(SENSE_ILLEGAL_REQUEST, ASC_INVALID_FIELD);
                }
                let media = if has_media { 0x02 } else { 0 };
                let event = std::mem::take(&mut cd.event);
                let d = vec![0, 6, 0x04, 0x10, event, media, 0, 0];
                Scsi::Data(reply(d, be16(7)))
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
                Scsi::Data(reply(d, be16(7)))
            }
            0xBD => Scsi::Data(reply(vec![0u8; 8], be16(8))),
            0x51 => {
                // READ DISC INFORMATION: a finalized single-session disc.
                let mut d = vec![0u8; 34];
                d[1] = 32; // length of the following data
                d[2] = 0x0E; // last session complete, disc complete
                d[3] = 1; // first track
                d[4] = 1; // sessions
                d[5] = 1; // first track of the last session
                d[6] = 1; // last track of the last session
                Scsi::Data(reply(d, be16(7)))
            }
            op => {
                log::debug!("ATAPI: unsupported command {op:#04x}");
                Scsi::Check(SENSE_ILLEGAL_REQUEST, ASC_INVALID_OPCODE)
            }
        }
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

#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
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

/// A DMA transfer waiting for (or started by) the bus master.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
enum DmaOp {
    /// Disk sectors to guest memory (READ DMA).
    DiskRead { lba: u64, count: u32 },
    /// Guest memory to disk sectors (WRITE DMA).
    DiskWrite { lba: u64, count: u32 },
    /// CD sectors to guest memory (ATAPI READ with DMA).
    CdRead { lba: u64, count: u32 },
    /// The reply in `buf` to guest memory (other ATAPI commands with DMA).
    Reply,
}

const BM_CMD_START: u8 = 0x01;
const BM_ST_ACTIVE: u8 = 0x01;
const BM_ST_ERROR: u8 = 0x02;
const BM_ST_IRQ: u8 = 0x04;

/// Work of a device that may take long on a slow host disk.
#[derive(Clone, Copy, Debug)]
enum Work {
    Flush,
    Dma(DmaOp),
}

/// How a [`Work`] went.
enum Outcome {
    Done,
    /// The transfer is over, but the PRD table did not match its size.
    BadTable,
    DiskError(u8),
    CdError,
}

struct Job {
    device: AtaDevice,
    work: Work,
    mem: Option<Arc<GuestMemory>>,
    prd: u32,
}

/// Where the thread leaves the device and the result.
type Finished = Arc<(Mutex<Option<(AtaDevice, Outcome)>>, Condvar)>;

struct Worker {
    jobs: mpsc::Sender<Job>,
    finished: Finished,
}

/// Work in progress: the thread has the device.
struct Busy {
    slot: usize,
    work: Work,
    /// The guest reset the channel meanwhile.
    reset: bool,
}

pub struct AtaChannel {
    devices: [Option<AtaDevice>; 2],
    /// None: work is done at once, by the caller.
    worker: Option<Worker>,
    busy: Option<Busy>,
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
    features: u8,
    /// The current ATAPI command moves its data by DMA.
    packet_dma: bool,
    /// Bus-master DMA (PIIX IDE function): guest memory and registers.
    mem: Option<Arc<GuestMemory>>,
    dma: Option<DmaOp>,
    bm_cmd: u8,
    bm_status: u8,
    bm_prd: u32,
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
            worker: None,
            busy: None,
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
            features: 0,
            packet_dma: false,
            mem: None,
            dma: None,
            bm_cmd: 0,
            bm_status: 0,
            bm_prd: 0,
        };
        c.set_signature();
        c
    }

    /// Enables bus-master DMA into `mem` (devices then report DMA support).
    pub fn with_dma(mut self, mem: Arc<GuestMemory>) -> Self {
        self.mem = Some(mem);
        self
    }

    /// Shares the channel and gives it a thread for DMA transfers and
    /// flushes, so a slow host disk never holds a vCPU.
    pub fn threaded(self) -> Arc<Mutex<Self>> {
        let empty = self.empty();
        let channel = Arc::new(Mutex::new(self));
        if empty {
            return channel;
        }
        let (jobs, queue) = mpsc::channel::<Job>();
        let finished = Finished::default();
        let (weak, results): (Weak<Mutex<Self>>, _) = (Arc::downgrade(&channel), finished.clone());
        std::thread::Builder::new()
            .name("cardbox-ide".into())
            .spawn(move || {
                for mut job in queue {
                    let outcome = execute(&mut job.device, job.work, job.mem.as_deref(), job.prd);
                    drop(job.mem);
                    *results.0.lock().unwrap() = Some((job.device, outcome));
                    results.1.notify_all();
                    if let Some(c) = weak.upgrade() {
                        c.lock().unwrap_or_else(|e| e.into_inner()).collect();
                    }
                }
            })
            .expect("cannot start a disk thread");
        channel.lock().unwrap().worker = Some(Worker { jobs, finished });
        channel
    }

    /// Runs `work` on the selected device, on the thread if there is one.
    fn run(&mut self, work: Work) {
        let slot = self.selected();
        let Some(mut device) = self.devices[slot].take() else {
            return self.abort(ERR_ABRT);
        };
        let (mem, prd) = (self.mem.clone(), self.bm_prd);
        match &self.worker {
            Some(w) => {
                self.status = ST_BSY;
                self.busy = Some(Busy {
                    slot,
                    work,
                    reset: false,
                });
                let job = Job {
                    device,
                    work,
                    mem,
                    prd,
                };
                w.jobs.send(job).expect("the disk thread is gone");
            }
            None => {
                let outcome = execute(&mut device, work, mem.as_deref(), prd);
                self.devices[slot] = Some(device);
                self.complete(work, outcome);
            }
        }
    }

    /// Takes the result of the thread, if it is ready.
    fn collect(&mut self) {
        let Some(w) = &self.worker else { return };
        let result = w.finished.0.lock().unwrap().take();
        if let Some((device, outcome)) = result {
            self.finish_job(device, outcome);
        }
    }

    /// Waits for the work in progress.
    fn drain(&mut self) {
        let (Some(_), Some(w)) = (&self.busy, &self.worker) else {
            return;
        };
        let ready = w
            .finished
            .1
            .wait_while(w.finished.0.lock().unwrap(), |r| r.is_none());
        let result = ready.unwrap().take();
        if let Some((device, outcome)) = result {
            self.finish_job(device, outcome);
        }
    }

    /// Changes the disc of the CD drive, if the channel has one.
    pub fn change_disc(&mut self, disc: Cdrom) -> bool {
        self.drain();
        for d in self.devices.iter_mut().flatten() {
            if let AtaDevice::Cdrom(cd) = d {
                cd.change(disc);
                return true;
            }
        }
        false
    }

    fn finish_job(&mut self, device: AtaDevice, outcome: Outcome) {
        let Some(busy) = self.busy.take() else { return };
        self.devices[busy.slot] = Some(device);
        if busy.reset {
            self.bm_status &= !BM_ST_ACTIVE;
            self.soft_reset();
        } else {
            self.complete(busy.work, outcome);
        }
    }

    fn empty(&self) -> bool {
        self.busy.is_none() && self.devices.iter().all(Option::is_none)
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

    fn raise_irq(&mut self) {
        if !self.nien {
            // The controller remembers every interrupt of the disks, not
            // only those of DMA: ReactOS looks at it for each command.
            if self.mem.is_some() {
                self.bm_status |= BM_ST_IRQ;
            }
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
                w[53] = 0x0003;
                w[54] = cyls;
                w[55] = HEADS as u16;
                w[56] = SPT as u16;
                let chs = cyls as u32 * HEADS as u32 * SPT as u32;
                w[57] = chs as u16;
                w[58] = (chs >> 16) as u16;
                w[60] = lba28 as u16;
                w[61] = (lba28 >> 16) as u16;
                w[64] = 0x0003; // PIO modes 3 and 4
                w[65..69].fill(120); // and their cycle times, in ns
                w[80] = 0x007E;
            }
            Some(AtaDevice::Cdrom(_)) if packet => {
                w[0] = 0x85C0; // ATAPI, CD-ROM, removable, 50 us DRQ, 12-byte packets
                put_string(&mut w[27..47], "CardBox CD-ROM");
                w[49] = 0x0200;
                w[53] = 0x0003;
                w[64] = 0x0003;
                w[65..69].fill(120);
                w[80] = 0x007E;
            }
            Some(AtaDevice::Cdrom(_)) => {
                // ATA IDENTIFY on an ATAPI device: abort and show the signature.
                self.set_signature();
                return self.abort(ERR_ABRT);
            }
            _ => return self.abort(ERR_ABRT),
        }
        if self.mem.is_some() {
            w[49] |= 0x0100; // DMA supported
            w[63] = 0x0407; // multiword DMA 0-2 supported, mode 2 selected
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
            0xC8 | 0xC9 if !atapi && self.mem.is_some() => {
                let (lba, count) = (self.address(), self.sector_count());
                self.queue_dma(DmaOp::DiskRead { lba, count });
            }
            0xCA | 0xCB if !atapi && self.mem.is_some() => {
                let (lba, count) = (self.address(), self.sector_count());
                self.queue_dma(DmaOp::DiskWrite { lba, count });
            }
            0xEC => self.identify(false),
            0xA1 => self.identify(true),
            0xA0 if atapi => {
                if self.error & 1 != 0 {
                    return self.abort(ERR_ABRT);
                }
                self.packet_dma = self.features & 1 != 0 && self.mem.is_some();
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
                self.run(Work::Flush);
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
        if self.packet_dma {
            return self.queue_dma(DmaOp::Reply);
        }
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
        match cd.scsi(&cdb) {
            Scsi::Data(d) => self.atapi_send(d),
            Scsi::Read { lba, count } => {
                if self.packet_dma {
                    self.queue_dma(DmaOp::CdRead { lba, count })
                } else {
                    self.atapi_read_chunk(lba, count)
                }
            }
            Scsi::Check(key, asc) => self.atapi_check_condition(key, asc),
        }
    }

    // ---- bus-master DMA ---------------------------------------------------

    /// The command is ready to move data; the transfer runs as soon as the
    /// driver starts the bus master (or now, if it already has).
    fn queue_dma(&mut self, op: DmaOp) {
        self.dma = Some(op);
        self.status = ST_DRDY | ST_DSC | ST_DRQ;
        if self.selected_is_atapi() {
            self.count = 0x02; // IO=1, CoD=0: data to host
        }
        if self.bm_cmd & BM_CMD_START != 0 {
            self.run_dma();
        }
    }

    fn run_dma(&mut self) {
        match (self.dma.take(), self.mem.clone()) {
            (Some(op @ DmaOp::Reply), Some(mem)) => {
                let data = std::mem::take(&mut self.buf);
                let outcome = if dma_to_memory(&mem, self.bm_prd, &data) {
                    Outcome::Done
                } else {
                    Outcome::BadTable
                };
                self.complete(Work::Dma(op), outcome);
            }
            (Some(op), Some(_)) => self.run(Work::Dma(op)),
            _ => {}
        }
    }

    /// Reports the end of `work` to the guest.
    fn complete(&mut self, work: Work, outcome: Outcome) {
        let Work::Dma(op) = work else {
            if matches!(outcome, Outcome::Done) {
                self.finish();
                self.raise_irq();
            } else {
                self.abort(ERR_ABRT);
            }
            return;
        };
        // The bus master is idle and has an interrupt.
        self.bm_status = (self.bm_status & !BM_ST_ACTIVE) | BM_ST_IRQ;
        match outcome {
            Outcome::DiskError(e) => {
                self.bm_status |= BM_ST_ERROR;
                return self.abort(e);
            }
            Outcome::CdError => {
                self.bm_status |= BM_ST_ERROR;
                return self.atapi_check_condition(SENSE_ILLEGAL_REQUEST, ASC_LBA_OUT_OF_RANGE);
            }
            Outcome::BadTable => {
                log::debug!("bus master: PRD table smaller than the transfer")
            }
            Outcome::Done => {}
        }
        match op {
            DmaOp::CdRead { .. } | DmaOp::Reply => self.atapi_complete(),
            DmaOp::DiskRead { lba, count } | DmaOp::DiskWrite { lba, count } => {
                self.set_address(lba + count as u64 - 1);
                self.finish();
                self.raise_irq();
            }
        }
    }

    /// Bus-master register read (offset within this channel's 8 ports).
    pub fn bm_read(&self, offset: u16) -> u8 {
        match offset {
            0 => self.bm_cmd,
            2 => self.bm_status,
            4..=7 => (self.bm_prd >> (8 * (offset - 4))) as u8,
            _ => 0,
        }
    }

    pub fn bm_write(&mut self, offset: u16, v: u8) {
        match offset {
            0 => {
                let starting = v & BM_CMD_START != 0 && self.bm_cmd & BM_CMD_START == 0;
                self.bm_cmd = v & 0x09;
                if v & BM_CMD_START == 0 {
                    self.bm_status &= !BM_ST_ACTIVE;
                } else if starting {
                    self.bm_status |= BM_ST_ACTIVE;
                    self.run_dma();
                }
            }
            2 => {
                // Bits 5-6 (drive DMA capable) are R/W, bits 1-2 write-1-to-clear.
                self.bm_status = (self.bm_status & !0x60 & !(v & 0x06)) | (v & 0x60);
            }
            4..=7 => {
                let shift = 8 * (offset - 4);
                self.bm_prd = (self.bm_prd & !(0xFF << shift)) | (v as u32) << shift;
            }
            _ => {}
        }
    }

    // ---- data port -------------------------------------------------------

    /// Bytes of the current data transfer the guest may read, if any.
    fn data_limit(&self) -> Option<usize> {
        if self.status & ST_DRQ == 0 {
            return None;
        }
        match self.transfer {
            Transfer::Read { .. } | Transfer::Identify => Some(SECTOR_SIZE),
            Transfer::PacketData { .. } => Some(self.lba[1] as usize | (self.lba[2] as usize) << 8),
            _ => None,
        }
    }

    /// The guest has read the whole current chunk: load the next one or
    /// complete the command.
    fn data_chunk_done(&mut self) {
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

    fn data_read16(&mut self) -> u16 {
        let Some(limit) = self.data_limit() else {
            return 0xFFFF;
        };
        let b0 = self.buf.get(self.pos).copied().unwrap_or(0);
        let b1 = self.buf.get(self.pos + 1).copied().unwrap_or(0);
        self.pos += 2;
        if self.pos >= limit {
            self.data_chunk_done();
        }
        u16::from_le_bytes([b0, b1])
    }

    /// `rep insw`/`insd` in one go: copies whole runs of the buffer.
    fn data_read_bulk(&mut self, out: &mut [u8]) {
        let mut done = 0;
        while done < out.len() {
            let Some(limit) = self.data_limit() else {
                out[done..].fill(0xFF);
                return;
            };
            let n = (limit.saturating_sub(self.pos)).min(out.len() - done) & !1;
            if n == 0 {
                // Odd tail or exhausted chunk: fall back to one word.
                let w = self.data_read16().to_le_bytes();
                let k = (out.len() - done).min(2);
                out[done..done + k].copy_from_slice(&w[..k]);
                done += k;
                continue;
            }
            let src_end = (self.pos + n).min(self.buf.len());
            let avail = src_end.saturating_sub(self.pos);
            out[done..done + avail].copy_from_slice(&self.buf[self.pos..src_end]);
            out[done + avail..done + n].fill(0);
            self.pos += n;
            done += n;
            if self.pos >= limit {
                self.data_chunk_done();
            }
        }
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
        if self.busy.is_some() || self.present() {
            self.status
        } else {
            0
        }
    }

    fn soft_reset(&mut self) {
        if let Some(b) = &mut self.busy {
            b.reset = true; // done when the device ends its work
            return;
        }
        self.dma = None;
        self.transfer = Transfer::None;
        self.error = 0x01;
        self.device = 0xA0;
        self.set_signature();
    }
}

/// Runs `work` on its device, away from the channel's state.
fn execute(device: &mut AtaDevice, work: Work, mem: Option<&GuestMemory>, prd: u32) -> Outcome {
    let table = |fits| {
        if fits {
            Outcome::Done
        } else {
            Outcome::BadTable
        }
    };
    let (op, mem) = match (work, mem) {
        (Work::Dma(op), Some(mem)) => (op, mem),
        _ => {
            let flushed = match device {
                AtaDevice::Disk(d) => d.flush().is_ok(),
                AtaDevice::Cdrom(_) => true,
            };
            return if flushed {
                Outcome::Done
            } else {
                Outcome::DiskError(ERR_ABRT)
            };
        }
    };
    match (op, device) {
        (DmaOp::DiskRead { lba, count }, AtaDevice::Disk(d)) => {
            let mut data = vec![0u8; count as usize * SECTOR_SIZE];
            match d.read_sectors(lba, &mut data) {
                Ok(()) => table(dma_to_memory(mem, prd, &data)),
                Err(e) => Outcome::DiskError(AtaChannel::disk_error(&e)),
            }
        }
        (DmaOp::DiskWrite { lba, count }, AtaDevice::Disk(d)) => {
            let mut data = vec![0u8; count as usize * SECTOR_SIZE];
            let fits = dma_from_memory(mem, prd, &mut data);
            match d.write_sectors(lba, &data) {
                Ok(()) => table(fits),
                Err(e) => Outcome::DiskError(AtaChannel::disk_error(&e)),
            }
        }
        (DmaOp::CdRead { lba, count }, AtaDevice::Cdrom(cd)) => {
            let mut data = Vec::with_capacity(count as usize * CD_SECTOR);
            match cd.read(lba, count as usize, &mut data) {
                Ok(()) => table(dma_to_memory(mem, prd, &data)),
                Err(e) => {
                    log::warn!("CD-ROM DMA read at {lba} failed: {e}");
                    Outcome::CdError
                }
            }
        }
        _ => Outcome::DiskError(ERR_ABRT),
    }
}

/// Calls `f(gpa, len)` for each region of the PRD table until it returns
/// false or the table ends.
fn prd_walk(mem: &GuestMemory, prd: u32, mut f: impl FnMut(u64, usize) -> bool) {
    let mut addr = (prd & !3) as u64;
    for _ in 0..8192 {
        let mut e = [0u8; 8];
        if !mem.read(addr, &mut e) {
            return;
        }
        let base = (u32::from_le_bytes([e[0], e[1], e[2], e[3]]) & !1) as u64;
        let len = match u16::from_le_bytes([e[4], e[5]]) {
            0 => 0x10000,
            n => n as usize,
        };
        if !f(base, len) || e[7] & 0x80 != 0 {
            return;
        }
        addr += 8;
    }
}

/// Copies `data` into the buffers of the PRD table; false if it was
/// too small.
fn dma_to_memory(mem: &GuestMemory, prd: u32, data: &[u8]) -> bool {
    let mut pos = 0;
    prd_walk(mem, prd, |gpa, len| {
        let n = len.min(data.len() - pos);
        mem.write(gpa, &data[pos..pos + n]);
        pos += n;
        pos < data.len()
    });
    pos == data.len()
}

fn dma_from_memory(mem: &GuestMemory, prd: u32, out: &mut [u8]) -> bool {
    let mut pos = 0;
    let total = out.len();
    prd_walk(mem, prd, |gpa, len| {
        let n = len.min(total - pos);
        if !mem.read(gpa, &mut out[pos..pos + n]) {
            out[pos..pos + n].fill(0);
        }
        pos += n;
        pos < total
    });
    pos == total
}

impl Drop for AtaChannel {
    fn drop(&mut self) {
        self.drain(); // the disk image is no longer in use afterwards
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

pub(crate) fn put_string(words: &mut [u16], s: &str) {
    let mut bytes = s.as_bytes().to_vec();
    bytes.resize(words.len() * 2, b' ');
    for (w, pair) in words.iter_mut().zip(bytes.chunks(2)) {
        *w = (pair[0] as u16) << 8 | pair[1] as u16;
    }
}

impl PortDevice for AtaChannel {
    fn save(&mut self, w: &mut crate::state::StateWriter) {
        self.drain();
        crate::save_fields!(w, self; error, count, lba, device, status, nien, buf, pos, transfer,
            byte_limit, features, packet_dma, dma, bm_cmd, bm_status, bm_prd);
        for d in &self.devices {
            w.put(&match d {
                Some(AtaDevice::Cdrom(cd)) => cd.sense,
                _ => (0, 0),
            });
        }
    }

    fn load(&mut self, r: &mut crate::state::StateReader) -> crate::Result<()> {
        self.drain();
        crate::load_fields!(r, self; error, count, lba, device, status, nien, buf, pos, transfer,
            byte_limit, features, packet_dma, dma, bm_cmd, bm_status, bm_prd);
        for d in &mut self.devices {
            let sense: (u8, u8) = r.get()?;
            if let Some(AtaDevice::Cdrom(cd)) = d {
                cd.sense = sense;
            }
        }
        Ok(())
    }

    fn flush(&mut self) {
        self.drain();
        for d in self.devices.iter_mut().flatten() {
            if let AtaDevice::Disk(disk) = d {
                if let Err(e) = disk.flush() {
                    log::warn!("IDE disk flush: {e}");
                }
            }
        }
    }

    fn read_bulk(&mut self, offset: u16, size: u8, out: &mut [u8]) {
        if offset == 0 && size >= 2 && !self.empty() {
            self.data_read_bulk(out);
        } else {
            super::read_bulk_by_element(self, offset, size, out);
        }
    }

    /// Offsets 0..=7 are the command block; offset 8 is the control port.
    fn read(&mut self, offset: u16, size: u8) -> u32 {
        if self.empty() {
            return 0; // BSY clear (pulled down) and no signature: no devices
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
        if self.busy.is_some() && offset != 8 {
            return; // as real drives do while BSY is set
        }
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

/// The PIIX bus-master IDE registers (PCI BAR4): ports 0-7 drive the
/// primary channel, 8-15 the secondary.
pub struct BusMaster {
    pub primary: Arc<std::sync::Mutex<AtaChannel>>,
    pub secondary: Arc<std::sync::Mutex<AtaChannel>>,
}

impl PortDevice for BusMaster {
    fn read(&mut self, offset: u16, size: u8) -> u32 {
        let mut v = 0u32;
        for i in 0..size as u16 {
            let o = offset + i;
            let ch = if o < 8 {
                &self.primary
            } else {
                &self.secondary
            };
            v |= (ch.lock().unwrap().bm_read(o & 7) as u32) << (8 * i);
        }
        v
    }

    fn write(&mut self, offset: u16, size: u8, value: u32) {
        for i in 0..size as u16 {
            let o = offset + i;
            let ch = if o < 8 {
                &self.primary
            } else {
                &self.secondary
            };
            ch.lock().unwrap().bm_write(o & 7, (value >> (8 * i)) as u8);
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
    fn bus_master_dma_read_and_write() {
        let (_dir, c) = disk_channel();
        let mem = Arc::new(GuestMemory::new(1).unwrap());
        let mut c = c.with_dma(mem.clone());
        // PRD table at 0x1000: 512 bytes at 0x2000, then 512 at 0x3000 (EOT).
        mem.write(
            0x1000,
            &[
                0x00, 0x20, 0, 0, 0x00, 0x02, 0, 0, 0x00, 0x30, 0, 0, 0x00, 0x02, 0, 0x80,
            ],
        );
        for (i, b) in 0x1000u32.to_le_bytes().iter().enumerate() {
            c.bm_write(4 + i as u16, *b);
        }
        setup_lba(&mut c, 5, 2);
        c.write(7, 1, 0xC8); // READ DMA: waits for the bus master
        assert_eq!(c.bm_read(2) & BM_ST_IRQ, 0);
        c.bm_write(0, 0x09); // start, device to memory
        assert_eq!(c.bm_read(2) & (BM_ST_IRQ | BM_ST_ACTIVE), BM_ST_IRQ);
        assert_eq!(c.status() & (ST_BSY | ST_DRQ | ST_ERR), 0);
        assert_eq!(mem.read_u8(0x2000), 0x11);
        assert_eq!(mem.read_u8(0x3000), 0x22);
        c.bm_write(2, BM_ST_IRQ); // write 1 to clear
        assert_eq!(c.bm_read(2) & BM_ST_IRQ, 0);
        c.bm_write(0, 0x00);

        // WRITE DMA of the first buffer to sector 9, read back by PIO.
        mem.write(0x1000, &[0x00, 0x20, 0, 0, 0x00, 0x02, 0, 0x80]);
        mem.write(0x2000, &[0x77]);
        setup_lba(&mut c, 9, 1);
        c.bm_write(0, 0x01); // start first: the command runs immediately
        c.write(7, 1, 0xCA);
        assert_eq!(c.bm_read(2) & BM_ST_IRQ, BM_ST_IRQ);
        setup_lba(&mut c, 9, 1);
        c.write(7, 1, 0x20);
        assert_eq!(c.read(0, 2) & 0xFF, 0x77);
    }

    #[test]
    fn threaded_dma_and_reset() {
        let (_dir, c) = disk_channel();
        let mem = Arc::new(GuestMemory::new(1).unwrap());
        let c = c.with_dma(mem.clone()).threaded();
        mem.write(0x1000, &[0x00, 0x20, 0, 0, 0x00, 0x02, 0, 0x80]);
        let start = || {
            let mut c = c.lock().unwrap();
            for (i, b) in 0x1000u32.to_le_bytes().iter().enumerate() {
                c.bm_write(4 + i as u16, *b);
            }
            setup_lba(&mut c, 5, 1);
            c.write(7, 1, 0xC8);
            c.bm_write(0, 0x09);
        };
        start();
        while c.lock().unwrap().status() & ST_BSY != 0 {
            std::thread::yield_now();
        }
        assert_eq!(mem.read_u8(0x2000), 0x11);
        assert_eq!(c.lock().unwrap().bm_read(2) & 0x05, BM_ST_IRQ);
        c.lock().unwrap().bm_write(2, BM_ST_IRQ);
        c.lock().unwrap().bm_write(0, 0);
        start();
        let mut c = c.lock().unwrap();
        c.write(8, 1, 4); // soft reset, perhaps with the transfer running
        c.drain();
        assert_eq!(c.status(), ST_DRDY | ST_DSC);
        assert_eq!(c.read(2, 1), 1); // signature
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

    /// ReactOS waits for the interrupt of each command there.
    #[test]
    fn the_controller_sees_every_interrupt() {
        let (_d, c) = disk_channel();
        let mut c = c.with_dma(Arc::new(GuestMemory::new(1).unwrap()));
        c.write(6, 1, 0xA0);
        c.write(1, 1, 3); // SET FEATURES: PIO mode 4
        c.write(2, 1, 0x0C);
        c.write(7, 1, 0xEF);
        assert_eq!(c.bm_read(2) & (BM_ST_IRQ | BM_ST_ACTIVE), BM_ST_IRQ);
        c.bm_write(2, BM_ST_IRQ);
        assert_eq!(c.bm_read(2) & BM_ST_IRQ, 0);
        // The cycle times go with the modes.
        c.write(7, 1, 0xEC);
        let w: Vec<u32> = (0..256).map(|_| c.read(0, 2)).collect();
        assert!(w[53] & 2 != 0 && w[65..69].iter().all(|&ns| ns == 120));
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
        assert_eq!(empty.read(7, 1), 0);
        empty.write(2, 1, 0x55);
        assert_eq!(empty.read(2, 1), 0);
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
    fn changing_the_disc_tells_the_guest() {
        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("x.iso");
        std::fs::write(&iso, vec![0; 3 * CD_SECTOR]).unwrap();
        let mut c = AtaChannel::new(Some(AtaDevice::Cdrom(Cdrom::empty())), None, 15, None);
        let ready = |c: &mut AtaChannel| {
            packet(c, [0; 12], 0xFFFE);
            c.read(1, 1) as u8 >> 4 // sense key
        };
        let event = |c: &mut AtaChannel| {
            packet(c, [0x4A, 1, 0, 0, 0x10, 0, 0, 0, 8, 0, 0, 0], 0xFFFE);
            let d = read_bytes(c);
            (d[4], d[5])
        };
        assert_eq!(ready(&mut c), SENSE_NOT_READY);
        assert_eq!(event(&mut c), (0, 0));
        assert!(c.change_disc(Cdrom::open(&iso).unwrap()));
        assert_eq!(event(&mut c), (2, 2), "new disc");
        assert_eq!(event(&mut c), (0, 2), "said once");
        assert_eq!(ready(&mut c), SENSE_UNIT_ATTENTION);
        assert_eq!(ready(&mut c), 0);
        packet(&mut c, [0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], 0xFFFE);
        assert_eq!(read_bytes(&mut c)[..4], [0, 0, 0, 2]);
        assert!(c.change_disc(Cdrom::empty()));
        assert_eq!(event(&mut c), (3, 0));
        assert_eq!(ready(&mut c), SENSE_NOT_READY);
        assert!(!AtaChannel::new(None, None, 14, None).change_disc(Cdrom::empty()));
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
