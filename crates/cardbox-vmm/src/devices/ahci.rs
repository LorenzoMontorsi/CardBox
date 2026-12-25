//! AHCI SATA controller (Intel ICH9, 8086:2922), as VirtualBox's "SATA".
//!
//! The registers live in a 4 KiB memory BAR (ABAR, BAR 5): the generic
//! host control block, then 0x80 bytes per port. Software builds a command
//! list in guest memory (32 headers, each pointing to a command table with
//! the command FIS, the ATAPI packet and a scatter/gather list) and issues
//! commands by setting bits in PxCI. Each port runs its commands on a thread
//! of its own, so a slow host disk never holds a vCPU; the device's answer
//! is written into the port's received-FIS area. Supports disks (LBA48, NCQ)
//! and the ATAPI CD drive.

use super::MmioDevice;
use super::ata::{Cdrom, Scsi, put_string};
use super::pci::{BarSink, PciFunction, PciIrq};
use crate::memory::GuestMemory;
use cardbox_core::disk::{BlockDevice, SECTOR_SIZE};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;

pub const ABAR_SIZE: u32 = 0x1000;
/// Ports of the controller: disks and the CD drive use ports 0-3.
pub const PORTS: usize = 4;

// Generic host control.
const CAP: u64 = 0x00;
const GHC: u64 = 0x04;
const IS: u64 = 0x08;
const PI: u64 = 0x0C;
const VS: u64 = 0x10;

const GHC_HR: u32 = 1 << 0;
const GHC_IE: u32 = 1 << 1;
const GHC_AE: u32 = 1 << 31;

// Port registers (offsets inside the port block).
const P_CLB: u64 = 0x00;
const P_CLBU: u64 = 0x04;
const P_FB: u64 = 0x08;
const P_FBU: u64 = 0x0C;
const P_IS: u64 = 0x10;
const P_IE: u64 = 0x14;
const P_CMD: u64 = 0x18;
const P_TFD: u64 = 0x20;
const P_SIG: u64 = 0x24;
const P_SSTS: u64 = 0x28;
const P_SCTL: u64 = 0x2C;
const P_SERR: u64 = 0x30;
const P_SACT: u64 = 0x34;
const P_CI: u64 = 0x38;

const CMD_ST: u32 = 1 << 0;
const CMD_SUD: u32 = 1 << 1;
const CMD_POD: u32 = 1 << 2;
const CMD_CLO: u32 = 1 << 3;
const CMD_FRE: u32 = 1 << 4;
const CMD_FR: u32 = 1 << 14;
const CMD_CR: u32 = 1 << 15;

const IS_DHRS: u32 = 1 << 0;
const IS_SDBS: u32 = 1 << 3;
const IS_TFES: u32 = 1 << 30;

const ST_ERR: u8 = 0x01;
const ST_DSC: u8 = 0x10;
const ST_DRDY: u8 = 0x40;
const ST_BSY: u8 = 0x80;
const ERR_ABRT: u8 = 0x04;
const ERR_IDNF: u8 = 0x10;
const ERR_UNC: u8 = 0x40;

const SIG_DISK: u32 = 0x0000_0101;
const SIG_ATAPI: u32 = 0xEB14_0101;

pub fn pci_function(abar: BarSink) -> PciFunction {
    // Mass storage, SATA, AHCI 1.0.
    let mut f = PciFunction::new(0x8086, 0x2922, 0x02, 0x01_06_01, 0x00);
    f.set16(0x2C, 0x8086);
    f.set16(0x2E, 0x2922);
    f.set8(0x3D, 1); // INTA#
    f.add_mem_bar(5, ABAR_SIZE, false, abar);
    f
}

pub enum SataDevice {
    Disk(Box<dyn BlockDevice>),
    Cdrom(Cdrom),
}

/// What is attached to a port.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Kind {
    #[default]
    None,
    Disk,
    Cdrom,
}

#[derive(Default)]
struct Port {
    kind: Kind,
    /// Issued slots not started yet, in order of issue.
    queue: VecDeque<u32>,
    /// A command is running, without the controller's lock.
    busy: bool,
    /// Changes when the issued commands are forgotten (stop, reset): the
    /// result of one still running is then dropped.
    epoch: u64,
    clb: u64,
    fb: u64,
    is: u32,
    ie: u32,
    cmd: u32,
    tfd: u32,
    sig: u32,
    ssts: u32,
    sctl: u32,
    serr: u32,
    sact: u32,
    ci: u32,
}

impl Port {
    fn forget_commands(&mut self) {
        self.ci = 0;
        self.sact = 0;
        self.queue.clear();
        self.epoch += 1;
        self.tfd &= !(ST_BSY as u32);
    }

    /// Whether the next command of the queue can start.
    fn runnable(&self) -> bool {
        !self.busy
            && !self.queue.is_empty()
            && self.cmd & CMD_ST != 0
            && self.tfd & ST_ERR as u32 == 0
    }
}

/// A command taken from the list.
struct Command {
    slot: u32,
    header_at: u64,
    table: u64,
    prdtl: usize,
    atapi: bool,
    fis: [u8; 20],
}

impl Command {
    fn ncq(&self) -> bool {
        matches!(self.fis[2], 0x60 | 0x61)
    }
}

/// The result of one command.
struct Done {
    status: u8,
    error: u8,
    /// Bytes moved through the scatter/gather list.
    bytes: u32,
}

impl Done {
    fn ok(bytes: usize) -> Self {
        Done {
            status: ST_DRDY | ST_DSC,
            error: 0,
            bytes: bytes as u32,
        }
    }

    fn err(error: u8) -> Self {
        Done {
            status: ST_DRDY | ST_ERR,
            error,
            bytes: 0,
        }
    }
}

/// The scatter/gather list of a command: (guest address, length) pairs,
/// read or written in order.
struct Sg<'a> {
    mem: &'a GuestMemory,
    entries: Vec<(u64, usize)>,
    index: usize,
    offset: usize,
    moved: usize,
}

impl<'a> Sg<'a> {
    fn new(mem: &'a GuestMemory, table: u64, count: usize) -> Self {
        let mut entries = Vec::with_capacity(count);
        for i in 0..count.min(65535) {
            let mut e = [0u8; 16];
            mem.read(table + 0x80 + i as u64 * 16, &mut e);
            let addr = u64::from_le_bytes(e[0..8].try_into().unwrap()) & !1;
            let len = (u32::from_le_bytes(e[12..16].try_into().unwrap()) & 0x3F_FFFF) as usize + 1;
            entries.push((addr, len));
        }
        Sg {
            mem,
            entries,
            index: 0,
            offset: 0,
            moved: 0,
        }
    }

    fn capacity(&self) -> usize {
        self.entries.iter().map(|e| e.1).sum()
    }

    /// Copies `data` to guest memory; false if the list is too short.
    fn write(&mut self, mut data: &[u8]) -> bool {
        while !data.is_empty() {
            let Some(&(addr, len)) = self.entries.get(self.index) else {
                return false;
            };
            let n = (len - self.offset).min(data.len());
            self.mem.write(addr + self.offset as u64, &data[..n]);
            self.advance(n, len);
            data = &data[n..];
        }
        true
    }

    /// Fills `out` from guest memory; false if the list is too short.
    fn read(&mut self, mut out: &mut [u8]) -> bool {
        while !out.is_empty() {
            let Some(&(addr, len)) = self.entries.get(self.index) else {
                return false;
            };
            let n = (len - self.offset).min(out.len());
            self.mem.read(addr + self.offset as u64, &mut out[..n]);
            self.advance(n, len);
            out = &mut out[n..];
        }
        true
    }

    fn advance(&mut self, n: usize, len: usize) {
        self.offset += n;
        self.moved += n;
        if self.offset == len {
            self.index += 1;
            self.offset = 0;
        }
    }
}

/// The registers of the controller.
struct Hba {
    mem: Arc<GuestMemory>,
    irq: PciIrq,
    ghc: u32,
    is: u32,
    ports: [Port; PORTS],
    /// A controller reset is waiting for the commands still running.
    resetting: bool,
    stop: bool,
}

struct Shared {
    hba: Mutex<Hba>,
    /// Taken only while running a command (never waiting for `hba`).
    devices: [Mutex<Option<SataDevice>>; PORTS],
    /// A command was issued, or the threads must stop.
    issued: Condvar,
    /// A command ended.
    ended: Condvar,
}

impl Shared {
    fn hba(&self) -> MutexGuard<'_, Hba> {
        self.hba.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits until every issued command has run.
    fn drain(&self) -> MutexGuard<'_, Hba> {
        self.ended
            .wait_while(self.hba(), |h| {
                h.ports.iter().any(|p| p.busy || p.runnable())
            })
            .unwrap_or_else(|e| e.into_inner())
    }

    /// The thread of port `p`: runs its commands one at a time.
    fn run_port(&self, p: usize) {
        let mut hba = self.hba();
        while !hba.stop {
            if !hba.ports[p].runnable() {
                hba = self.issued.wait(hba).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            if let Some(cmd) = hba.start(p) {
                let epoch = hba.ports[p].epoch;
                let mem = hba.mem.clone();
                drop(hba);
                let done = {
                    let mut dev = self.devices[p].lock().unwrap_or_else(|e| e.into_inner());
                    execute(&mem, dev.as_mut(), &cmd)
                };
                hba = self.hba();
                hba.ports[p].busy = false;
                if hba.ports[p].epoch == epoch {
                    hba.complete(p, &cmd, done);
                }
                if hba.ports.iter().all(|p| !p.busy) {
                    hba.resetting = false;
                }
            }
            hba.update_irq();
            self.ended.notify_all();
        }
    }
}

pub struct Ahci {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

/// The CD drive of a controller, for whoever changes the disc.
pub struct AhciDrive(std::sync::Weak<Shared>);

impl AhciDrive {
    /// Changes the disc of the CD drive, if there is one.
    pub fn change_disc(&self, disc: Cdrom) -> bool {
        let Some(shared) = self.0.upgrade() else {
            return false;
        };
        for dev in &shared.devices {
            if let Some(SataDevice::Cdrom(cd)) = &mut *dev.lock().unwrap() {
                cd.change(disc);
                return true;
            }
        }
        false
    }
}

impl Drop for Ahci {
    fn drop(&mut self) {
        self.shared.hba().stop = true;
        self.shared.issued.notify_all();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

impl Ahci {
    /// `devices[p]` is attached to port `p`.
    pub fn new(mem: Arc<GuestMemory>, irq: PciIrq, devices: [Option<SataDevice>; PORTS]) -> Self {
        let mut hba = Hba {
            mem,
            irq,
            ghc: GHC_AE,
            is: 0,
            ports: Default::default(),
            resetting: false,
            stop: false,
        };
        for (p, d) in hba.ports.iter_mut().zip(&devices) {
            p.kind = match d {
                None => Kind::None,
                Some(SataDevice::Disk(_)) => Kind::Disk,
                Some(SataDevice::Cdrom(_)) => Kind::Cdrom,
            };
        }
        hba.reset();
        let shared = Arc::new(Shared {
            hba: Mutex::new(hba),
            devices: devices.map(Mutex::new),
            issued: Condvar::new(),
            ended: Condvar::new(),
        });
        // Empty ports too: they must fail the commands they are given.
        let threads = (0..PORTS)
            .map(|p| {
                let shared = shared.clone();
                std::thread::Builder::new()
                    .name(format!("cardbox-sata{p}"))
                    .spawn(move || shared.run_port(p))
                    .expect("cannot start a disk thread")
            })
            .collect();
        Ahci { shared, threads }
    }
}

impl Hba {
    fn reset(&mut self) {
        self.ghc = GHC_AE;
        self.is = 0;
        for p in 0..PORTS {
            let old = &self.ports[p];
            self.ports[p] = Port {
                kind: old.kind,
                busy: old.busy,
                epoch: old.epoch + 1,
                cmd: CMD_SUD | CMD_POD,
                ..Default::default()
            };
            self.link_up(p);
        }
        self.resetting = self.ports.iter().any(|p| p.busy);
        self.update_irq();
    }

    /// The end of a COMRESET: the device reports its signature.
    fn link_up(&mut self, p: usize) {
        let port = &mut self.ports[p];
        match port.kind {
            Kind::None => {
                port.ssts = 0;
                port.tfd = 0x7F;
                port.sig = 0xFFFF_FFFF;
            }
            kind => {
                port.ssts = 0x123; // device present, 3 Gb/s, active
                port.sig = if kind == Kind::Cdrom {
                    SIG_ATAPI
                } else {
                    SIG_DISK
                };
                port.tfd = (ST_DRDY | ST_DSC) as u32;
                port.serr |= 1 << 26 | 1 << 16; // exchanged, PhyRdy change
                let sig = port.sig;
                self.post_d2h(p, ST_DRDY | ST_DSC, 0, sig, false);
            }
        }
    }

    fn update_irq(&mut self) {
        for (i, p) in self.ports.iter().enumerate() {
            if p.is & p.ie != 0 {
                self.is |= 1 << i;
            }
        }
        let level = self.ghc & GHC_IE != 0 && self.is != 0;
        self.irq.set(level);
    }

    /// Writes a D2H register FIS into the port's received-FIS area.
    fn post_d2h(&mut self, p: usize, status: u8, error: u8, sig: u32, irq: bool) {
        let port = &mut self.ports[p];
        port.tfd = status as u32 | (error as u32) << 8;
        if port.cmd & CMD_FRE == 0 {
            return;
        }
        let mut f = [0u8; 20];
        f[0] = 0x34;
        f[1] = if irq { 0x40 } else { 0 };
        f[2] = status;
        f[3] = error;
        // Signature registers: count, LBA low/mid/high.
        f[12] = sig as u8;
        f[4] = (sig >> 8) as u8;
        f[5] = (sig >> 16) as u8;
        f[6] = (sig >> 24) as u8;
        self.mem.write(port.fb + 0x40, &f);
    }

    fn post_sdb(&mut self, p: usize, status: u8, error: u8, done: u32) {
        let port = &mut self.ports[p];
        port.tfd = status as u32 | (error as u32) << 8;
        if port.cmd & CMD_FRE == 0 {
            return;
        }
        let mut f = [0u8; 8];
        f[0] = 0xA1;
        f[1] = 0x40;
        f[2] = status & 0x77;
        f[3] = error;
        f[4..8].copy_from_slice(&done.to_le_bytes());
        self.mem.write(port.fb + 0x58, &f);
    }

    /// Takes the next command of port `p`; None if it was a control FIS,
    /// done here.
    fn start(&mut self, p: usize) -> Option<Command> {
        let slot = self.ports[p].queue.pop_front()?;
        let header_at = self.ports[p].clb + slot as u64 * 32;
        let mut h = [0u8; 16];
        self.mem.read(header_at, &mut h);
        let dw0 = u32::from_le_bytes(h[0..4].try_into().unwrap());
        let table = u64::from_le_bytes(h[8..16].try_into().unwrap()) & !0x7F;
        let mut fis = [0u8; 20];
        self.mem.read(table, &mut fis);
        if fis[0] != 0x27 || fis[1] & 0x80 == 0 {
            self.ports[p].ci &= !(1 << slot);
            // Device control (C = 0): the end of a soft reset.
            if fis[0] == 0x27 && fis[15] & 0x04 == 0 {
                let sig = self.ports[p].sig;
                self.post_d2h(p, ST_DRDY | ST_DSC, 0, sig, true);
                self.ports[p].is |= IS_DHRS;
            }
            return None;
        }
        let cmd = Command {
            slot,
            header_at,
            table,
            prdtl: (dw0 >> 16) as usize,
            atapi: dw0 & (1 << 5) != 0,
            fis,
        };
        let port = &mut self.ports[p];
        port.busy = true;
        if !cmd.ncq() {
            port.tfd |= ST_BSY as u32;
        }
        Some(cmd)
    }

    /// Reports the end of a command. After an error it stays issued and the
    /// port stops until software restarts it, as on real hardware.
    fn complete(&mut self, p: usize, cmd: &Command, done: Done) {
        self.mem.write(cmd.header_at + 4, &done.bytes.to_le_bytes());
        let failed = done.status & ST_ERR != 0;
        if !failed {
            self.ports[p].ci &= !(1 << cmd.slot);
        }
        let is = if cmd.ncq() {
            let tag = if failed { 0 } else { 1 << (cmd.fis[12] >> 3) };
            self.ports[p].sact &= !tag;
            self.post_sdb(p, done.status, done.error, tag);
            IS_SDBS
        } else {
            self.post_d2h(p, done.status, done.error, 0, true);
            IS_DHRS
        };
        self.ports[p].is |= is | if failed { IS_TFES } else { 0 };
    }

    fn port_read(&self, p: usize, reg: u64) -> u32 {
        let port = &self.ports[p];
        match reg {
            P_CLB => port.clb as u32,
            P_CLBU => (port.clb >> 32) as u32,
            P_FB => port.fb as u32,
            P_FBU => (port.fb >> 32) as u32,
            P_IS => port.is,
            P_IE => port.ie,
            P_CMD => {
                let mut v = port.cmd & !(CMD_CR | CMD_FR | 0x1F00);
                if port.cmd & CMD_ST != 0 || port.busy {
                    v |= CMD_CR; // also while a stopped command ends
                    if port.ci != 0 {
                        v |= (port.ci.trailing_zeros() & 0x1F) << 8;
                    }
                }
                if port.cmd & CMD_FRE != 0 {
                    v |= CMD_FR;
                }
                v
            }
            P_TFD => port.tfd,
            P_SIG => port.sig,
            P_SSTS => port.ssts,
            P_SCTL => port.sctl,
            P_SERR => port.serr,
            P_SACT => port.sact,
            P_CI => port.ci,
            _ => 0,
        }
    }

    fn port_write(&mut self, p: usize, reg: u64, v: u32) {
        let port = &mut self.ports[p];
        match reg {
            P_CLB => port.clb = (port.clb & !0xFFFF_FFFF) | (v & !0x3FF) as u64,
            P_CLBU => port.clb = (port.clb & 0xFFFF_FFFF) | (v as u64) << 32,
            P_FB => port.fb = (port.fb & !0xFFFF_FFFF) | (v & !0xFF) as u64,
            P_FBU => port.fb = (port.fb & 0xFFFF_FFFF) | (v as u64) << 32,
            P_IS => port.is &= !v,
            P_IE => port.ie = v & 0xFDC0_00FF,
            P_CMD => {
                let was = port.cmd;
                port.cmd = (v & !(CMD_CLO | CMD_CR | CMD_FR)) | CMD_SUD | CMD_POD;
                if v & CMD_CLO != 0 {
                    port.tfd &= !(ST_BSY as u32 | 0x08);
                }
                if was & CMD_ST != 0 && v & CMD_ST == 0 {
                    // Stopping the engine forgets the issued commands.
                    port.forget_commands();
                }
                if was & CMD_ST == 0 && v & CMD_ST != 0 {
                    // A restart after an error clears the error status.
                    if port.tfd & ST_ERR as u32 != 0 {
                        port.tfd = (ST_DRDY | ST_DSC) as u32;
                    }
                }
            }
            P_SCTL => {
                let det = v & 0xF;
                let was = port.sctl & 0xF;
                port.sctl = v;
                if det == 1 {
                    port.ssts = 0;
                    port.forget_commands();
                } else if was == 1 && det == 0 {
                    self.link_up(p);
                }
            }
            P_SERR => port.serr &= !v,
            P_SACT => {
                if port.cmd & CMD_ST != 0 {
                    port.sact |= v;
                }
            }
            P_CI => {
                if port.cmd & CMD_ST != 0 {
                    port.queue
                        .extend((0..32).filter(|i| v & !port.ci & 1 << i != 0));
                    port.ci |= v;
                }
            }
            _ => {}
        }
        self.update_irq();
    }
}

/// Runs a command on the device of its port.
fn execute(mem: &GuestMemory, dev: Option<&mut SataDevice>, c: &Command) -> Done {
    let sg = &mut Sg::new(mem, c.table, c.prdtl);
    let fis = &c.fis;
    let cmd = fis[2];
    let Some(dev) = dev else {
        return Done::err(ERR_ABRT);
    };
    match dev {
        SataDevice::Disk(d) => {
            let ext = matches!(cmd, 0x24 | 0x25 | 0x29 | 0x34 | 0x35 | 0x39 | 0x42);
            let (lba, count) = if ext {
                let n = u16::from_le_bytes([fis[12], fis[13]]);
                (lba48(fis), if n == 0 { 65536 } else { n as u32 })
            } else {
                let lba = fis[4] as u64
                    | (fis[5] as u64) << 8
                    | (fis[6] as u64) << 16
                    | ((fis[7] & 0x0F) as u64) << 24;
                (lba, if fis[12] == 0 { 256 } else { fis[12] as u32 })
            };
            match cmd {
                0x60 | 0x61 => {
                    let count = match u16::from_le_bytes([fis[3], fis[11]]) {
                        0 => 65536,
                        n => n as u32,
                    };
                    disk_io(d.as_mut(), cmd == 0x61, lba48(fis), count, sg)
                }
                0x20 | 0x21 | 0x24 | 0x25 | 0x29 | 0xC4 | 0xC8 | 0xC9 => {
                    disk_io(d.as_mut(), false, lba, count, sg)
                }
                0x30 | 0x31 | 0x34 | 0x35 | 0x39 | 0xC5 | 0xCA | 0xCB => {
                    disk_io(d.as_mut(), true, lba, count, sg)
                }
                0xEC => {
                    let id = identify_disk(d.sector_count());
                    Done::ok(send(sg, &id))
                }
                0xE7 | 0xEA => match d.flush() {
                    Ok(()) => Done::ok(0),
                    Err(_) => Done::err(ERR_ABRT),
                },
                0x40 | 0x42 => {
                    if lba + count as u64 > d.sector_count() {
                        Done::err(ERR_IDNF)
                    } else {
                        Done::ok(0)
                    }
                }
                0x90 | 0x91 | 0xEF | 0xC6 | 0xE0..=0xE3 | 0xE5 | 0x10..=0x1F | 0x70 => Done::ok(0),
                _ => {
                    log::debug!("AHCI: unsupported disk command {cmd:#04x}");
                    Done::err(ERR_ABRT)
                }
            }
        }
        SataDevice::Cdrom(cd) => match cmd {
            0xA0 if c.atapi => {
                let mut cdb = [0u8; 12];
                mem.read(c.table + 0x40, &mut cdb);
                match cd.scsi(&cdb) {
                    Scsi::Data(d) => Done::ok(send(sg, &d)),
                    Scsi::Read { lba, count } => {
                        let mut lba = lba;
                        let mut left = count as usize;
                        let mut buf = Vec::new();
                        while left > 0 {
                            let n = left.min(64);
                            buf.clear();
                            if cd.read(lba, n, &mut buf).is_err() {
                                cd.sense = (0x03, 0x11); // medium error
                                return Done::err(0x30 | ERR_ABRT);
                            }
                            if !sg.write(&buf) {
                                break;
                            }
                            lba += n as u64;
                            left -= n;
                        }
                        Done::ok(sg.moved)
                    }
                    Scsi::Check(key, _) => Done::err(key << 4 | ERR_ABRT),
                }
            }
            0xA1 => Done::ok(send(sg, &identify_cdrom())),
            0x08 | 0x90 => Done::ok(0),
            0xEF | 0xE5 | 0xE0..=0xE3 => Done::ok(0),
            _ => Done::err(ERR_ABRT),
        },
    }
}

fn lba48(fis: &[u8; 20]) -> u64 {
    fis[4] as u64
        | (fis[5] as u64) << 8
        | (fis[6] as u64) << 16
        | (fis[8] as u64) << 24
        | (fis[9] as u64) << 32
        | (fis[10] as u64) << 40
}

/// Sends `data` (truncated to the list's capacity); returns the bytes sent.
fn send(sg: &mut Sg, data: &[u8]) -> usize {
    let n = data.len().min(sg.capacity());
    sg.write(&data[..n]);
    n
}

/// Moves `count` sectors at `lba` between the disk and guest memory.
fn disk_io(d: &mut dyn BlockDevice, write: bool, lba: u64, count: u32, sg: &mut Sg) -> Done {
    if lba + count as u64 > d.sector_count() {
        return Done::err(ERR_IDNF);
    }
    const CHUNK: usize = 256;
    let mut buf = vec![0u8; CHUNK * SECTOR_SIZE];
    let mut lba = lba;
    let mut left = count as usize;
    while left > 0 {
        let n = left.min(CHUNK);
        let b = &mut buf[..n * SECTOR_SIZE];
        let r = if write {
            if !sg.read(b) {
                return Done::err(ERR_ABRT);
            }
            d.write_sectors(lba, b)
        } else {
            d.read_sectors(lba, b).map(|()| {
                sg.write(b);
            })
        };
        if let Err(e) = r {
            log::warn!(
                "SATA disk {} at {lba}: {e}",
                if write { "write" } else { "read" }
            );
            return Done::err(ERR_UNC | ERR_ABRT);
        }
        lba += n as u64;
        left -= n;
    }
    Done::ok(sg.moved)
}

fn words_to_bytes(w: &[u16; 256]) -> Vec<u8> {
    w.iter().flat_map(|x| x.to_le_bytes()).collect()
}

fn identify_disk(total: u64) -> Vec<u8> {
    let mut w = [0u16; 256];
    let lba28 = total.min(0x0FFF_FFFF) as u32;
    let cyls = (total / (16 * 63)).clamp(1, 16383) as u16;
    w[0] = 0x0040;
    w[1] = cyls;
    w[3] = 16;
    w[6] = 63;
    put_string(&mut w[10..20], "CB0000000001");
    put_string(&mut w[23..27], "0.3");
    put_string(&mut w[27..47], "CardBox SATA HARDDISK");
    w[47] = 0x8010; // READ/WRITE MULTIPLE: 16 sectors
    w[49] = 0x0300; // LBA, DMA
    w[53] = 0x0007;
    w[54] = cyls;
    w[55] = 16;
    w[56] = 63;
    let chs = cyls as u32 * 16 * 63;
    w[57] = chs as u16;
    w[58] = (chs >> 16) as u16;
    w[59] = 0x0110;
    w[60] = lba28 as u16;
    w[61] = (lba28 >> 16) as u16;
    w[63] = 0x0407;
    w[64] = 0x0003;
    w[65..69].fill(120);
    w[75] = 31; // queue depth 32
    w[76] = 0x0106; // NCQ, SATA 1.5 and 3 Gb/s
    w[80] = 0x01F0; // ATA8-ACS .. ATA/ATAPI-4
    w[81] = 0x0028;
    w[82] = 0x4060; // write cache, look-ahead... (supported)
    w[83] = 0x7400; // LBA48, FLUSH CACHE EXT, FLUSH CACHE
    w[84] = 0x4000;
    w[85] = 0x4060;
    w[86] = 0x3400;
    w[87] = 0x4000;
    w[88] = 0x407F; // UDMA 0-6 supported, mode 6 selected
    // Word 93 stays 0: a native SATA device (no PATA bridge limits).
    for (i, word) in w[100..104].iter_mut().enumerate() {
        *word = (total >> (16 * i)) as u16;
    }
    w[106] = 0x4000; // 512-byte sectors
    words_to_bytes(&w)
}

fn identify_cdrom() -> Vec<u8> {
    let mut w = [0u16; 256];
    w[0] = 0x85C0; // ATAPI, CD-ROM, removable, 12-byte packets
    put_string(&mut w[10..20], "CB0000000002");
    put_string(&mut w[23..27], "0.3");
    put_string(&mut w[27..47], "CardBox SATA CD-ROM");
    w[49] = 0x0300;
    w[53] = 0x0007;
    w[63] = 0x0407;
    w[64] = 0x0003;
    w[76] = 0x0006;
    w[80] = 0x01F0;
    w[88] = 0x407F;
    words_to_bytes(&w)
}

impl Ahci {
    pub fn drive(&self) -> AhciDrive {
        AhciDrive(Arc::downgrade(&self.shared))
    }
}

impl MmioDevice for Ahci {
    fn save(&mut self, w: &mut crate::state::StateWriter) {
        let hba = self.shared.drain();
        crate::save_fields!(w, hba; ghc, is);
        for (p, dev) in hba.ports.iter().zip(&self.shared.devices) {
            crate::save_fields!(w, p; clb, fb, is, ie, cmd, tfd, sig, ssts, sctl, serr, sact, ci);
            w.put(&match &*dev.lock().unwrap() {
                Some(SataDevice::Cdrom(cd)) => cd.sense,
                _ => (0, 0),
            });
        }
        hba.irq.save(w);
    }

    fn load(&mut self, r: &mut crate::state::StateReader) -> crate::Result<()> {
        let mut hba = self.shared.drain();
        let hba = &mut *hba;
        crate::load_fields!(r, hba; ghc, is);
        for (p, dev) in hba.ports.iter_mut().zip(&self.shared.devices) {
            crate::load_fields!(r, p; clb, fb, is, ie, cmd, tfd, sig, ssts, sctl, serr, sact, ci);
            let sense: (u8, u8) = r.get()?;
            if let Some(SataDevice::Cdrom(cd)) = &mut *dev.lock().unwrap() {
                cd.sense = sense;
            }
        }
        hba.irq.load(r)
    }

    /// Ends the issued commands, then writes the disks out.
    fn flush(&mut self) {
        drop(self.shared.drain());
        for dev in &self.shared.devices {
            if let Some(SataDevice::Disk(d)) = &mut *dev.lock().unwrap() {
                if let Err(e) = d.flush() {
                    log::warn!("SATA disk flush: {e}");
                }
            }
        }
    }

    fn mmio_read(&mut self, offset: u64, data: &mut [u8]) {
        self.shared.hba().read(offset, data)
    }

    fn mmio_write(&mut self, offset: u64, data: &[u8]) {
        let mut hba = self.shared.hba();
        hba.write(offset, data);
        if hba.ports.iter().any(Port::runnable) {
            self.shared.issued.notify_all();
        }
    }
}

impl Hba {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let reg = offset & !3;
        let v = match reg {
            CAP => {
                // 64-bit addressing, NCQ, AHCI only, 3 Gb/s, 32 slots,
                // staggered spin-up off, command list override.
                (1 << 31)
                    | (1 << 30)
                    | (1 << 24)
                    | (1 << 18)
                    | (2 << 20)
                    | (31 << 8)
                    | (PORTS as u32 - 1)
            }
            GHC => self.ghc | if self.resetting { GHC_HR } else { 0 },
            IS => self.is,
            PI => (1 << PORTS) - 1,
            VS => 0x0001_0300,
            0x100.. => {
                let p = ((reg - 0x100) / 0x80) as usize;
                if p < PORTS {
                    self.port_read(p, (reg - 0x100) % 0x80)
                } else {
                    0
                }
            }
            _ => 0,
        };
        let bytes = v.to_le_bytes();
        let shift = (offset & 3) as usize;
        for (i, b) in data.iter_mut().enumerate() {
            *b = bytes.get(shift + i).copied().unwrap_or(0);
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        let reg = offset & !3;
        let mut b = [0u8; 4];
        let shift = (offset & 3) as usize;
        for (i, v) in data.iter().enumerate().take(4 - shift) {
            b[shift + i] = *v;
        }
        let v = u32::from_le_bytes(b);
        match reg {
            GHC => {
                if v & GHC_HR != 0 {
                    self.reset();
                } else {
                    self.ghc = GHC_AE | (v & GHC_IE);
                    self.update_irq();
                }
            }
            IS => {
                self.is &= !v;
                self.update_irq();
            }
            0x100.. => {
                let p = ((reg - 0x100) / 0x80) as usize;
                if p < PORTS {
                    self.port_write(p, (reg - 0x100) % 0x80, v);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::chipset::ChipsetHandle;
    use crate::devices::pci::PirqRouting;
    use cardbox_core::disk::{DiskFormat, create_disk};

    const CLB: u64 = 0x10000;
    const FB: u64 = 0x11000;
    const TABLE: u64 = 0x12000;
    const DATA: u64 = 0x20000;

    fn setup() -> (tempfile::TempDir, Arc<GuestMemory>, Ahci) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d.img");
        let disk = create_disk(&path, 1 << 20, DiskFormat::Raw).unwrap();
        let mem = Arc::new(GuestMemory::new(4).unwrap());
        let irq = PciIrq::new(PirqRouting::default(), ChipsetHandle::new(), 7, 0);
        let a = Ahci::new(
            mem.clone(),
            irq,
            [
                Some(SataDevice::Disk(disk)),
                None,
                Some(SataDevice::Cdrom(Cdrom::empty())),
                None,
            ],
        );
        (dir, mem, a)
    }

    fn w32(a: &mut Ahci, off: u64, v: u32) {
        a.mmio_write(off, &v.to_le_bytes());
    }

    fn r32(a: &mut Ahci, off: u64) -> u32 {
        let mut b = [0u8; 4];
        a.mmio_read(off, &mut b);
        u32::from_le_bytes(b)
    }

    fn start_port(a: &mut Ahci, p: u64) {
        let base = 0x100 + p * 0x80;
        w32(a, base + P_CLB, CLB as u32);
        w32(a, base + P_FB, FB as u32);
        w32(a, base + P_CMD, CMD_FRE | CMD_ST);
    }

    /// Issues one command in slot 0 with a single data buffer.
    fn issue(a: &mut Ahci, mem: &GuestMemory, p: u64, fis: [u8; 20], write: bool, len: u32) {
        let mut h = [0u8; 32];
        let dw0 = 5 | if write { 1 << 6 } else { 0 } | 1 << 16;
        h[0..4].copy_from_slice(&(dw0 as u32).to_le_bytes());
        h[8..16].copy_from_slice(&TABLE.to_le_bytes());
        mem.write(CLB, &h);
        mem.write(TABLE, &fis);
        let mut prd = [0u8; 16];
        prd[0..8].copy_from_slice(&DATA.to_le_bytes());
        prd[12..16].copy_from_slice(&(len - 1).to_le_bytes());
        mem.write(TABLE + 0x80, &prd);
        w32(a, 0x100 + p * 0x80 + P_CI, 1);
        drop(a.shared.drain());
    }

    fn ata(cmd: u8, lba: u64, count: u16) -> [u8; 20] {
        let mut f = [0u8; 20];
        f[0] = 0x27;
        f[1] = 0x80;
        f[2] = cmd;
        f[4] = lba as u8;
        f[5] = (lba >> 8) as u8;
        f[6] = (lba >> 16) as u8;
        f[7] = 0x40;
        f[8] = (lba >> 24) as u8;
        f[12] = count as u8;
        f[13] = (count >> 8) as u8;
        f
    }

    #[test]
    fn signatures_and_identify() {
        let (_d, mem, mut a) = setup();
        assert_eq!(r32(&mut a, PI), 0xF);
        assert_eq!(r32(&mut a, 0x100 + P_SIG), SIG_DISK);
        assert_eq!(r32(&mut a, 0x100 + P_SSTS) & 0xF, 3);
        assert_eq!(r32(&mut a, 0x180 + P_SSTS) & 0xF, 0);
        assert_eq!(r32(&mut a, 0x200 + P_SIG), SIG_ATAPI);
        start_port(&mut a, 0);
        w32(&mut a, 0x100 + P_IE, IS_DHRS);
        w32(&mut a, GHC, GHC_IE);
        issue(&mut a, &mem, 0, ata(0xEC, 0, 0), false, 512);
        assert_eq!(r32(&mut a, 0x100 + P_CI), 0);
        assert_ne!(r32(&mut a, 0x100 + P_IS) & IS_DHRS, 0);
        assert_eq!(r32(&mut a, IS), 1);
        let mut id = [0u8; 512];
        mem.read(DATA, &mut id);
        let sectors = u64::from_le_bytes(id[200..208].try_into().unwrap());
        assert_eq!(sectors, (1 << 20) / 512);
        let mut rfis = [0u8; 4];
        mem.read(FB + 0x40, &mut rfis);
        assert_eq!(rfis[0], 0x34);
        assert_eq!(rfis[2] & ST_ERR, 0);
    }

    #[test]
    fn dma_write_then_ncq_read() {
        let (_d, mem, mut a) = setup();
        start_port(&mut a, 0);
        let pattern: Vec<u8> = (0..1024).map(|i| (i * 7) as u8).collect();
        mem.write(DATA, &pattern);
        issue(&mut a, &mem, 0, ata(0x35, 100, 2), true, 1024);
        assert_eq!(r32(&mut a, 0x100 + P_CI), 0);
        mem.write(DATA, &[0u8; 1024]);
        // READ FPDMA QUEUED, tag 5: the count is in the features field.
        let mut f = ata(0x60, 100, 0);
        f[3] = 2;
        f[12] = 5 << 3;
        w32(&mut a, 0x100 + P_SACT, 1 << 5);
        issue(&mut a, &mem, 0, f, false, 1024);
        assert_eq!(r32(&mut a, 0x100 + P_SACT), 0);
        assert_ne!(r32(&mut a, 0x100 + P_IS) & IS_SDBS, 0);
        let mut back = vec![0u8; 1024];
        mem.read(DATA, &mut back);
        assert_eq!(back, pattern);
    }

    #[test]
    fn out_of_range_fails_and_restart_recovers() {
        let (_d, mem, mut a) = setup();
        start_port(&mut a, 0);
        issue(&mut a, &mem, 0, ata(0x25, 1 << 30, 1), false, 512);
        assert_ne!(r32(&mut a, 0x100 + P_IS) & IS_TFES, 0);
        assert_ne!(r32(&mut a, 0x100 + P_TFD) & ST_ERR as u32, 0);
        assert_eq!(r32(&mut a, 0x100 + P_CI), 1);
        w32(&mut a, 0x100 + P_CMD, CMD_FRE);
        assert_eq!(r32(&mut a, 0x100 + P_CI), 0);
        w32(&mut a, 0x100 + P_CMD, CMD_FRE | CMD_ST);
        issue(&mut a, &mem, 0, ata(0x25, 0, 1), false, 512);
        assert_eq!(r32(&mut a, 0x100 + P_CI), 0);
        assert_eq!(r32(&mut a, 0x100 + P_TFD) & ST_ERR as u32, 0);
    }

    /// A disk whose flush lasts until the test says so.
    struct SlowDisk(Box<dyn BlockDevice>, std::sync::mpsc::Receiver<()>);

    impl BlockDevice for SlowDisk {
        fn sector_count(&self) -> u64 {
            self.0.sector_count()
        }
        fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> cardbox_core::Result<()> {
            self.0.read_sectors(lba, buf)
        }
        fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> cardbox_core::Result<()> {
            self.0.write_sectors(lba, buf)
        }
        fn flush(&mut self) -> cardbox_core::Result<()> {
            let _ = self.1.recv();
            Ok(())
        }
        fn format(&self) -> DiskFormat {
            self.0.format()
        }
        fn allocated_bytes(&self) -> u64 {
            self.0.allocated_bytes()
        }
    }

    #[test]
    fn slow_flush_does_not_hold_the_controller() {
        let (dir, _, _) = setup();
        let disk = create_disk(&dir.path().join("s.img"), 1 << 20, DiskFormat::Raw).unwrap();
        let (release, wait) = std::sync::mpsc::channel();
        let mem = Arc::new(GuestMemory::new(4).unwrap());
        let irq = PciIrq::new(PirqRouting::default(), ChipsetHandle::new(), 7, 0);
        let slow = SataDevice::Disk(Box::new(SlowDisk(disk, wait)));
        let mut a = Ahci::new(mem.clone(), irq, [Some(slow), None, None, None]);
        start_port(&mut a, 0);
        mem.write(CLB, &5u32.to_le_bytes());
        mem.write(CLB + 8, &TABLE.to_le_bytes());
        mem.write(TABLE, &ata(0xEA, 0, 0));
        w32(&mut a, 0x100 + P_CI, 1);
        while r32(&mut a, 0x100 + P_TFD) & ST_BSY as u32 == 0 {
            std::thread::yield_now();
        }
        assert_eq!(r32(&mut a, 0x100 + P_CI), 1);
        // A reset waits for the command, whose result is then dropped.
        w32(&mut a, GHC, GHC_HR);
        assert_ne!(r32(&mut a, GHC) & GHC_HR, 0);
        assert_eq!(r32(&mut a, 0x100 + P_CI), 0);
        release.send(()).unwrap();
        drop(a.shared.drain());
        assert_eq!(r32(&mut a, GHC) & GHC_HR, 0);
        assert_eq!(r32(&mut a, 0x100 + P_IS), 0);
    }

    #[test]
    fn atapi_without_disc_reports_not_ready() {
        let (_d, mem, mut a) = setup();
        start_port(&mut a, 2);
        let mut h = [0u8; 32];
        h[0..4].copy_from_slice(&(5u32 | 1 << 5 | 1 << 16).to_le_bytes());
        h[8..16].copy_from_slice(&TABLE.to_le_bytes());
        mem.write(CLB, &h);
        let mut f = [0u8; 20];
        f[0] = 0x27;
        f[1] = 0x80;
        f[2] = 0xA0;
        mem.write(TABLE, &f);
        mem.write(TABLE + 0x40, &[0u8; 12]); // TEST UNIT READY
        let mut prd = [0u8; 16];
        prd[0..8].copy_from_slice(&DATA.to_le_bytes());
        prd[12..16].copy_from_slice(&511u32.to_le_bytes());
        mem.write(TABLE + 0x80, &prd);
        w32(&mut a, 0x200 + P_CI, 1);
        drop(a.shared.drain());
        let tfd = r32(&mut a, 0x200 + P_TFD);
        assert_ne!(tfd & ST_ERR as u32, 0);
        assert_eq!(tfd >> 12 & 0xF, 0x02); // NOT READY
    }
}
