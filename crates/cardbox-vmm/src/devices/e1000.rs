//! Intel 82540EM Gigabit Ethernet ("PRO/1000 MT Desktop", 8086:100E), the
//! network card VirtualBox and QEMU emulate by default: every common OS
//! has a driver for it (Linux e1000, Windows, the BSDs, iPXE...).
//!
//! BAR0 maps the 128 KiB register file, BAR1 the IOADDR/IODATA window on
//! it. Transmit and receive use descriptor rings in guest memory; the
//! transmit path handles legacy and extended descriptors, checksum
//! offload and TCP segmentation (TSO), which the Linux driver turns on.
//! Frames leave through a [`FrameSink`] and arrive with [`NicHandle::deliver`]
//! from whatever thread runs the network backend.

use super::pci::{BarSink, PciFunction, PciIrq};
use super::{MmioDevice, PortDevice};
use crate::memory::GuestMemory;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

/// Size of the register BAR.
pub const MMIO_SIZE: u64 = 0x20000;
/// Size of the I/O BAR.
pub const IO_SIZE: u32 = 0x40;

/// Where transmitted frames go.
pub type FrameSink = Box<dyn FnMut(&[u8]) + Send>;

// Register offsets.
const CTRL: usize = 0x0000;
const STATUS: usize = 0x0008;
const EECD: usize = 0x0010;
const EERD: usize = 0x0014;
const MDIC: usize = 0x0020;
const ICR: usize = 0x00C0;
const ICS: usize = 0x00C8;
const IMS: usize = 0x00D0;
const IMC: usize = 0x00D8;
const RCTL: usize = 0x0100;
const TCTL: usize = 0x0400;
const LEDCTL: usize = 0x0E00;
const PBA: usize = 0x1000;
const RDBAL: usize = 0x2800;
const RDBAH: usize = 0x2804;
const RDLEN: usize = 0x2808;
const RDH: usize = 0x2810;
const RDT: usize = 0x2818;
const TDBAL: usize = 0x3800;
const TDBAH: usize = 0x3804;
const TDLEN: usize = 0x3808;
const TDH: usize = 0x3810;
const TDT: usize = 0x3818;
const STATS: std::ops::Range<usize> = 0x4000..0x4100;
const GPRC: usize = 0x4074;
const GPTC: usize = 0x4080;
const TPR: usize = 0x40D0;
const TPT: usize = 0x40D4;
const RAL0: usize = 0x5400;
const RAH0: usize = 0x5404;

const CTRL_SLU: u32 = 1 << 6;
const CTRL_SPD_1000: u32 = 1 << 9;
const CTRL_RST: u32 = 1 << 26;
const CTRL_PHY_RST: u32 = 1 << 31;

const STATUS_FD: u32 = 1 << 0;
const STATUS_LU: u32 = 1 << 1;
const STATUS_SPEED_1000: u32 = 1 << 7;
const STATUS_ASDV_1000: u32 = 2 << 8;
const STATUS_GIO_MASTER: u32 = 1 << 19;

const EECD_SK: u32 = 1 << 0;
const EECD_CS: u32 = 1 << 1;
const EECD_DI: u32 = 1 << 2;
const EECD_DO: u32 = 1 << 3;
const EECD_FWE: u32 = 3 << 4;
const EECD_REQ: u32 = 1 << 6;
const EECD_GNT: u32 = 1 << 7;
const EECD_PRES: u32 = 1 << 8;

const EERD_START: u32 = 1 << 0;
const EERD_DONE: u32 = 1 << 4;

const MDIC_OP_WRITE: u32 = 1;
const MDIC_OP_READ: u32 = 2;
const MDIC_READY: u32 = 1 << 28;
const MDIC_INT_EN: u32 = 1 << 29;
const MDIC_ERROR: u32 = 1 << 30;

/// Interrupt causes.
pub const ICR_TXDW: u32 = 1 << 0;
pub const ICR_TXQE: u32 = 1 << 1;
pub const ICR_LSC: u32 = 1 << 2;
pub const ICR_RXDMT0: u32 = 1 << 4;
pub const ICR_RXO: u32 = 1 << 6;
pub const ICR_RXT0: u32 = 1 << 7;
pub const ICR_MDAC: u32 = 1 << 9;

const RCTL_EN: u32 = 1 << 1;
const RCTL_BSEX: u32 = 1 << 25;
const RCTL_SECRC: u32 = 1 << 26;
const TCTL_EN: u32 = 1 << 1;

// Transmit descriptor command bits (byte 11 of the descriptor, here as
// bits 24-31 of its third dword).
const TXD_CMD_EOP: u32 = 1 << 24;
const TXD_CMD_TCP: u32 = 1 << 24; // context descriptor: TUCMD.TCP
const TXD_CMD_IP: u32 = 1 << 25; // context descriptor: TUCMD.IP
const TXD_CMD_TSE: u32 = 1 << 26;
const TXD_CMD_RS: u32 = 1 << 27;
const TXD_CMD_RPS: u32 = 1 << 28;
const TXD_CMD_DEXT: u32 = 1 << 29;
const TXD_DTYP_D: u32 = 1 << 20;
const TXD_DTYP_MASK: u32 = 0xF << 20;
const TXD_STAT_DD: u8 = 1 << 0;
const POPTS_IXSM: u8 = 1 << 0;
const POPTS_TXSM: u8 = 1 << 1;

const RXD_STAT_DD: u8 = 1 << 0;
const RXD_STAT_EOP: u8 = 1 << 1;
const RXD_STAT_IXSM: u8 = 1 << 2;

/// Frames waiting for receive descriptors before new ones are dropped.
const RX_QUEUE_MAX: usize = 512;

/// The 82540EM EEPROM image (64 words, Microwire), as QEMU ships it; the
/// MAC address goes in words 0-2 and word 63 makes the sum 0xBABA.
const EEPROM_TEMPLATE: [u16; 64] = [
    0x0000, 0x0000, 0x0000, 0x0000, 0xffff, 0x0000, 0x0000, 0x0000, //
    0x3000, 0x1000, 0x6403, 0x100e, 0x8086, 0x100e, 0x8086, 0x3040, //
    0x0008, 0x2000, 0x7e14, 0x0048, 0x1000, 0x00d8, 0x0000, 0x2700, //
    0x6cc9, 0x3150, 0x0722, 0x040b, 0x0984, 0x0000, 0xc000, 0x0706, //
    0x1008, 0x0000, 0x0f04, 0x7fff, 0x4d01, 0xffff, 0xffff, 0xffff, //
    0xffff, 0xffff, 0xffff, 0xffff, 0xffff, 0xffff, 0xffff, 0xffff, //
    0x0100, 0x4000, 0x121c, 0xffff, 0xffff, 0xffff, 0xffff, 0xffff, //
    0xffff, 0xffff, 0xffff, 0xffff, 0xffff, 0xffff, 0xffff, 0x0000, //
];

/// The PCI function: BAR0 registers, BAR1 I/O window, INTA#.
pub fn pci_function(registers: BarSink, io_base: Arc<AtomicU32>) -> PciFunction {
    let mut f = PciFunction::new(0x8086, 0x100E, 0x03, 0x02_00_00, 0x00);
    f.set16(0x2C, 0x8086); // subsystem: PRO/1000 MT Desktop
    f.set16(0x2E, 0x001E);
    f.set8(0x3D, 1); // INTA#
    f.add_mem_bar(0, MMIO_SIZE as u32, false, registers);
    f.add_io_bar(1, IO_SIZE, io_base);
    f
}

/// A BAR sink that records the register BAR's address for MMIO dispatch.
pub fn bar_address() -> (Arc<AtomicU64>, BarSink) {
    let addr = Arc::new(AtomicU64::new(u64::MAX));
    let a = addr.clone();
    (
        addr,
        Arc::new(move |gpa: Option<u64>| a.store(gpa.unwrap_or(u64::MAX), Ordering::Release)),
    )
}

/// EEPROM Microwire bit-banging state.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Eecd {
    old: u32,
    val_in: u32,
    bits_in: u32,
    bit_out: u32,
    reading: bool,
}

/// Transmit state carried across descriptors of one packet.
#[derive(serde::Serialize, serde::Deserialize)]
struct Tx {
    data: Vec<u8>,
    header: Vec<u8>,
    // From the last context descriptor.
    ipcss: usize,
    ipcso: usize,
    ipcse: usize,
    tucss: usize,
    tucso: usize,
    tucse: usize,
    paylen: usize,
    hdr_len: usize,
    mss: usize,
    ip: bool,
    tcp: bool,
    // Of the packet being built.
    tse: bool,
    sum_needed: u8,
    frames: u32,
}

impl Tx {
    fn new() -> Self {
        Tx {
            data: Vec::with_capacity(0x10000),
            header: Vec::new(),
            ipcss: 0,
            ipcso: 0,
            ipcse: 0,
            tucss: 0,
            tucso: 0,
            tucse: 0,
            paylen: 0,
            hdr_len: 0,
            mss: 0,
            ip: false,
            tcp: false,
            tse: false,
            sum_needed: 0,
            frames: 0,
        }
    }
}

struct State {
    mem: Arc<GuestMemory>,
    irq: PciIrq,
    regs: Vec<u32>,
    eeprom: [u16; 64],
    phy: [u16; 32],
    eecd: Eecd,
    tx: Tx,
    io_addr: u32,
    mac: [u8; 6],
    link: bool,
    sink: FrameSink,
    rx_queue: VecDeque<Vec<u8>>,
}

/// The network card; clones share it.
#[derive(Clone)]
pub struct E1000(Arc<Mutex<State>>);

/// Delivers received frames to the card from the backend's thread. It
/// does not keep the card alive.
#[derive(Clone)]
pub struct NicHandle(Weak<Mutex<State>>);

impl NicHandle {
    /// Hands a received Ethernet frame (without FCS) to the guest. Returns
    /// false once the card is gone.
    pub fn deliver(&self, frame: &[u8]) -> bool {
        let Some(s) = self.0.upgrade() else {
            return false;
        };
        s.lock().unwrap().deliver(frame);
        true
    }
}

impl E1000 {
    /// A card with MAC address `mac`; `link` false means the cable is
    /// unplugged. Transmitted frames go to `sink`.
    pub fn new(
        mem: Arc<GuestMemory>,
        irq: PciIrq,
        mac: [u8; 6],
        link: bool,
        sink: FrameSink,
    ) -> Self {
        let mut eeprom = EEPROM_TEMPLATE;
        for i in 0..3 {
            eeprom[i] = u16::from_le_bytes([mac[2 * i], mac[2 * i + 1]]);
        }
        let sum = eeprom[..63].iter().fold(0u16, |a, &w| a.wrapping_add(w));
        eeprom[63] = 0xBABAu16.wrapping_sub(sum);
        let mut s = State {
            mem,
            irq,
            regs: vec![0; MMIO_SIZE as usize / 4],
            eeprom,
            phy: [0; 32],
            eecd: Eecd::default(),
            tx: Tx::new(),
            io_addr: 0,
            mac,
            link,
            sink,
            rx_queue: VecDeque::new(),
        };
        s.reset();
        E1000(Arc::new(Mutex::new(s)))
    }

    pub fn handle(&self) -> NicHandle {
        NicHandle(Arc::downgrade(&self.0))
    }
}

impl State {
    fn reset(&mut self) {
        self.regs.fill(0);
        self.regs[CTRL / 4] = CTRL_SPD_1000 | CTRL_SLU;
        self.regs[STATUS / 4] = STATUS_FD
            | STATUS_SPEED_1000
            | STATUS_ASDV_1000
            | STATUS_GIO_MASTER
            | if self.link { STATUS_LU } else { 0 };
        self.regs[LEDCTL / 4] = 0x0706_8302;
        self.regs[PBA / 4] = 0x0010_0030;
        let m = self.mac;
        self.regs[RAL0 / 4] = u32::from_le_bytes([m[0], m[1], m[2], m[3]]);
        self.regs[RAH0 / 4] = u32::from_le_bytes([m[4], m[5], 0, 0]) | 1 << 31; // address valid
        self.phy = [0; 32];
        self.phy[0x00] = 0x1140; // BMCR: 1000 Mb/s full duplex, autonegotiation
        self.phy[0x01] = if self.link { 0x796D } else { 0x7949 }; // BMSR (link, AN complete)
        self.phy[0x02] = 0x0141; // Marvell 88E1011 PHY ID
        self.phy[0x03] = 0x0C20;
        self.phy[0x04] = 0x0DE1; // autonegotiation advertisement
        self.phy[0x05] = if self.link { 0x41E1 } else { 0 }; // link partner ability
        self.phy[0x06] = 0x0001; // AN expansion
        self.phy[0x09] = 0x0E00; // 1000BASE-T control
        self.phy[0x0A] = if self.link { 0x3C00 } else { 0 }; // 1000BASE-T status
        self.phy[0x0F] = 0x3000; // extended status
        self.phy[0x10] = 0x0360; // PHY specific control
        self.phy[0x11] = if self.link { 0xAC00 } else { 0 }; // 1000/full, resolved, link
        self.phy[0x14] = 0x0D60;
        self.eecd = Eecd::default();
        self.tx = Tx::new();
        self.rx_queue.clear();
        self.irq.set(false);
    }

    fn reg(&self, r: usize) -> u32 {
        self.regs[r / 4]
    }

    fn update_irq(&mut self) {
        let level = self.reg(ICR) & self.reg(IMS) != 0;
        self.irq.set(level);
    }

    fn raise(&mut self, cause: u32) {
        if cause != 0 {
            self.regs[ICR / 4] |= cause;
            self.update_irq();
        }
    }

    fn read(&mut self, off: usize) -> u32 {
        let r = off & !3;
        match r {
            ICR => {
                let v = self.reg(ICR);
                log::trace!("e1000: ICR {v:#x}, IMS {:#x}", self.reg(IMS));
                self.regs[ICR / 4] = 0;
                self.update_irq();
                v
            }
            EECD => {
                let e = &self.eecd;
                let mut v = EECD_PRES | EECD_GNT | e.old;
                let bit = if e.reading {
                    let word = self.eeprom[((e.bit_out >> 4) & 0x3F) as usize];
                    (word >> ((e.bit_out & 0xF) ^ 0xF)) & 1 != 0
                } else {
                    true
                };
                if bit {
                    v |= EECD_DO;
                }
                v
            }
            IMC | ICS => 0,
            _ if STATS.contains(&r) => {
                // Statistics clear on read.
                let v = self.reg(r);
                self.regs[r / 4] = 0;
                v
            }
            _ => self.reg(r),
        }
    }

    fn write(&mut self, off: usize, v: u32) {
        let r = off & !3;
        match r {
            CTRL => {
                if v & CTRL_RST != 0 {
                    self.reset();
                    return;
                }
                self.regs[CTRL / 4] = v & !(CTRL_RST | CTRL_PHY_RST);
            }
            STATUS => {}
            EECD => self.write_eecd(v),
            EERD => {
                let addr = (v >> 8) & 0xFF;
                self.regs[EERD / 4] = if v & EERD_START != 0 {
                    let data = self.eeprom.get(addr as usize).copied().unwrap_or(0xFFFF);
                    (data as u32) << 16 | addr << 8 | EERD_DONE
                } else {
                    v & !EERD_DONE
                };
            }
            MDIC => self.write_mdic(v),
            ICR => {
                self.regs[ICR / 4] &= !v;
                self.update_irq();
            }
            ICS => self.raise(v),
            IMS => {
                self.regs[IMS / 4] |= v;
                self.update_irq();
            }
            IMC => {
                self.regs[IMS / 4] &= !v;
                self.update_irq();
            }
            RCTL => {
                self.regs[RCTL / 4] = v;
                self.flush_rx();
            }
            RDLEN | TDLEN => self.regs[r / 4] = v & 0xF_FF80,
            RDH | TDH => self.regs[r / 4] = v & 0xFFFF,
            RDT => {
                self.regs[RDT / 4] = v & 0xFFFF;
                self.flush_rx();
            }
            TDT => {
                self.regs[TDT / 4] = v & 0xFFFF;
                self.transmit();
            }
            TCTL => {
                self.regs[TCTL / 4] = v;
                self.transmit();
            }
            _ if STATS.contains(&r) => {}
            _ => self.regs[r / 4] = v,
        }
    }

    fn write_eecd(&mut self, v: u32) {
        let old = self.eecd.old;
        self.eecd.old = v & (EECD_SK | EECD_CS | EECD_DI | EECD_FWE | EECD_REQ);
        let e = &mut self.eecd;
        if v & EECD_CS == 0 {
            return;
        }
        if (v ^ old) & EECD_CS != 0 {
            // Chip select rising: a new command starts.
            e.val_in = 0;
            e.bits_in = 0;
            e.bit_out = 0;
            e.reading = false;
        }
        if (v ^ old) & EECD_SK == 0 {
            return;
        }
        if v & EECD_SK == 0 {
            // Falling clock edge: the next output bit.
            e.bit_out = e.bit_out.wrapping_add(1);
            return;
        }
        e.val_in = e.val_in << 1 | (v & EECD_DI != 0) as u32;
        e.bits_in += 1;
        // Start bit, 2-bit opcode, 6-bit address.
        if e.bits_in == 9 && !e.reading {
            e.bit_out = ((e.val_in & 0x3F) << 4).wrapping_sub(1);
            e.reading = (e.val_in >> 6) & 7 == 0b110; // READ
        }
    }

    fn write_mdic(&mut self, v: u32) {
        let data = v & 0xFFFF;
        let reg = ((v >> 16) & 0x1F) as usize;
        let phy_addr = (v >> 21) & 0x1F;
        let op = (v >> 26) & 3;
        let mut out = v & !(MDIC_READY | MDIC_ERROR);
        if phy_addr != 1 {
            out |= MDIC_ERROR;
        } else if op == MDIC_OP_READ {
            out = (out & !0xFFFF) | self.phy[reg] as u32;
        } else if op == MDIC_OP_WRITE {
            match reg {
                0x00 => {
                    // BMCR: reset and restart-autonegotiation self-clear.
                    self.phy[0] = (data as u16) & !(0x8000 | 0x0200);
                }
                0x01 | 0x02 | 0x03 | 0x05 | 0x06 | 0x0A | 0x0F | 0x11 => {} // read-only
                _ => self.phy[reg] = data as u16,
            }
        }
        out |= MDIC_READY;
        self.regs[MDIC / 4] = out;
        if v & MDIC_INT_EN != 0 {
            self.raise(ICR_MDAC);
        }
    }

    // ---- transmit --------------------------------------------------------

    fn ring(&self, bal: usize, bah: usize, len: usize) -> (u64, u32) {
        let base = (self.reg(bah) as u64) << 32 | (self.reg(bal) & !0xF) as u64;
        (base, self.reg(len) / 16)
    }

    fn transmit(&mut self) {
        if self.reg(TCTL) & TCTL_EN == 0 {
            return;
        }
        let (base, count) = self.ring(TDBAL, TDBAH, TDLEN);
        if count == 0 {
            return;
        }
        let start = self.reg(TDH);
        let mut cause = 0;
        let mut processed = 0;
        while self.reg(TDH) != self.reg(TDT) {
            let head = self.reg(TDH);
            if head >= count {
                log::debug!("e1000: TDH {head} beyond the ring of {count}");
                break;
            }
            let addr = base + head as u64 * 16;
            let mut desc = [0u8; 16];
            self.mem.read(addr, &mut desc);
            self.process_tx_desc(&desc);
            let cmd = u32::from_le_bytes(desc[8..12].try_into().unwrap());
            if cmd & (TXD_CMD_RS | TXD_CMD_RPS) != 0 {
                // Write back: descriptor done.
                self.mem.write(addr + 12, &[desc[12] | TXD_STAT_DD]);
                cause |= ICR_TXDW;
            }
            self.regs[TDH / 4] = (head + 1) % count;
            processed += 1;
            if self.reg(TDH) == start || processed > count {
                log::debug!("e1000: TDT points outside the transmit ring");
                break;
            }
        }
        if processed > 0 {
            self.raise(cause | ICR_TXQE);
        }
    }

    fn process_tx_desc(&mut self, desc: &[u8; 16]) {
        let addr = u64::from_le_bytes(desc[0..8].try_into().unwrap());
        let lower = u32::from_le_bytes(desc[8..12].try_into().unwrap());
        let dext = lower & TXD_CMD_DEXT != 0;
        let dtyp = lower & TXD_DTYP_MASK;
        let len;
        if dext && dtyp == 0 {
            // Context descriptor: offload parameters for the next packets.
            let t = &mut self.tx;
            t.ipcss = desc[0] as usize;
            t.ipcso = desc[1] as usize;
            t.ipcse = u16::from_le_bytes([desc[2], desc[3]]) as usize;
            t.tucss = desc[4] as usize;
            t.tucso = desc[5] as usize;
            t.tucse = u16::from_le_bytes([desc[6], desc[7]]) as usize;
            t.paylen = (lower & 0xF_FFFF) as usize;
            t.tcp = lower & TXD_CMD_TCP != 0;
            t.ip = lower & TXD_CMD_IP != 0;
            t.hdr_len = desc[13] as usize;
            t.mss = u16::from_le_bytes([desc[14], desc[15]]) as usize;
            t.frames = 0;
            if t.tucso == 0 {
                t.tucso = t.tucss + if t.tcp { 16 } else { 6 };
            }
            return;
        } else if dext && dtyp == TXD_DTYP_D {
            // Data descriptor.
            len = (lower & 0xF_FFFF) as usize;
            if self.tx.data.is_empty() {
                self.tx.sum_needed = desc[13];
            }
            self.tx.tse = lower & TXD_CMD_TSE != 0;
        } else {
            // Legacy descriptor.
            len = (lower & 0xFFFF) as usize;
            self.tx.tse = false;
        }

        if self.tx.tse && self.tx.hdr_len > 0 && self.tx.mss > 0 {
            // TCP segmentation: cut the payload into MSS-sized frames, each
            // with a copy of the headers.
            let hdr_len = self.tx.hdr_len;
            let msh = hdr_len + self.tx.mss;
            let mut addr = addr;
            let mut left = len;
            while left > 0 {
                let at = self.tx.data.len();
                let n = left.min(msh.saturating_sub(at));
                if n == 0 {
                    break;
                }
                self.tx.data.resize(at + n, 0);
                self.mem.read(addr, &mut self.tx.data[at..]);
                if at < hdr_len && at + n >= hdr_len {
                    self.tx.header = self.tx.data[..hdr_len].to_vec();
                }
                addr += n as u64;
                left -= n;
                if self.tx.data.len() == msh {
                    self.send_segment();
                    let t = &mut self.tx;
                    t.data.clear();
                    t.data.extend_from_slice(&t.header);
                }
            }
        } else {
            let t = &mut self.tx;
            let at = t.data.len();
            let n = len.min(0x10000usize.saturating_sub(at));
            t.data.resize(at + n, 0);
            self.mem.read(addr, &mut t.data[at..]);
        }

        if lower & TXD_CMD_EOP != 0 {
            let t = &self.tx;
            if !(t.tse && t.data.len() <= t.hdr_len) {
                self.send_segment();
            }
            let t = &mut self.tx;
            t.data.clear();
            t.tse = false;
            t.sum_needed = 0;
            t.frames = 0;
        }
    }

    /// Finishes one frame (segment fix-ups, checksums) and sends it.
    fn send_segment(&mut self) {
        let t = &mut self.tx;
        let size = t.data.len();
        if t.tse {
            let css = t.ipcss;
            let frames = t.frames;
            if t.ip {
                if css + 6 <= size {
                    put16(&mut t.data, css + 2, (size - css) as u16); // total length
                    let id = get16(&t.data, css + 4).wrapping_add(frames as u16);
                    put16(&mut t.data, css + 4, id);
                }
            } else if css + 6 <= size {
                put16(&mut t.data, css + 4, (size - css).saturating_sub(40) as u16); // IPv6 payload
            }
            let css = t.tucss;
            let len = size.saturating_sub(css);
            if t.tcp {
                if css + 14 <= size {
                    let sofar = frames as usize * t.mss;
                    let seq = get32(&t.data, css + 4).wrapping_add(sofar as u32);
                    put32(&mut t.data, css + 4, seq);
                    if t.paylen.saturating_sub(sofar) > t.mss {
                        t.data[css + 13] &= !0x09; // PSH and FIN only on the last segment
                    }
                }
            } else if css + 6 <= size {
                put16(&mut t.data, css + 4, len as u16); // UDP length
            }
            if t.sum_needed & POPTS_TXSM != 0 && t.tucso + 2 <= size {
                // The guest put the pseudo-header sum without the length.
                let ph = get16(&t.data, t.tucso) as u32 + len as u32;
                let ph = (ph >> 16) + (ph & 0xFFFF);
                put16(&mut t.data, t.tucso, ph as u16);
            }
            t.frames += 1;
        }
        if t.sum_needed & POPTS_TXSM != 0 {
            put_checksum(&mut t.data, t.tucso, t.tucss, t.tucse);
        }
        if t.sum_needed & POPTS_IXSM != 0 {
            put_checksum(&mut t.data, t.ipcso, t.ipcss, t.ipcse);
        }
        if size >= 14 {
            (self.sink)(&self.tx.data);
            self.regs[GPTC / 4] = self.regs[GPTC / 4].wrapping_add(1);
            self.regs[TPT / 4] = self.regs[TPT / 4].wrapping_add(1);
        }
    }

    // ---- receive ---------------------------------------------------------

    fn deliver(&mut self, frame: &[u8]) {
        if !self.rx_queue.is_empty() || !self.receive(frame) {
            if self.rx_queue.len() >= RX_QUEUE_MAX {
                self.raise(ICR_RXO);
                return;
            }
            self.rx_queue.push_back(frame.to_vec());
            self.flush_rx();
        }
    }

    fn flush_rx(&mut self) {
        while let Some(f) = self.rx_queue.pop_front() {
            if !self.receive(&f) {
                self.rx_queue.push_front(f);
                break;
            }
        }
    }

    fn rx_buffer_size(&self) -> usize {
        let rctl = self.reg(RCTL);
        let bsize = (rctl >> 16) & 3;
        if rctl & RCTL_BSEX != 0 {
            [16384, 16384, 8192, 4096][bsize as usize]
        } else {
            [2048, 1024, 512, 256][bsize as usize]
        }
    }

    /// Writes a frame into the receive ring. False: not enough free
    /// descriptors yet (or receiving is off, in which case the frame is
    /// dropped and true returned).
    fn receive(&mut self, frame: &[u8]) -> bool {
        let rctl = self.reg(RCTL);
        if rctl & RCTL_EN == 0 || !self.link {
            return true;
        }
        let mut buf = frame.to_vec();
        if buf.len() < 60 {
            buf.resize(60, 0);
        }
        if rctl & RCTL_SECRC == 0 {
            let fcs = crc32(&buf);
            buf.extend_from_slice(&fcs.to_le_bytes());
        }
        let (base, count) = self.ring(RDBAL, RDBAH, RDLEN);
        if count == 0 {
            return false;
        }
        let bufsize = self.rx_buffer_size();
        let needed = buf.len().div_ceil(bufsize) as u32;
        let head = self.reg(RDH) % count;
        let tail = self.reg(RDT) % count;
        let free = if tail >= head {
            tail - head
        } else {
            count - head + tail
        };
        if free < needed {
            return false;
        }
        let mut head = head;
        let chunks: Vec<&[u8]> = buf.chunks(bufsize).collect();
        let last = chunks.len() - 1;
        for (i, chunk) in chunks.into_iter().enumerate() {
            let addr = base + head as u64 * 16;
            let mut desc = [0u8; 16];
            self.mem.read(addr, &mut desc);
            let data_addr = u64::from_le_bytes(desc[0..8].try_into().unwrap());
            self.mem.write(data_addr, chunk);
            let mut wb = [0u8; 8];
            wb[0..2].copy_from_slice(&(chunk.len() as u16).to_le_bytes());
            wb[4] = RXD_STAT_DD | RXD_STAT_IXSM | if i == last { RXD_STAT_EOP } else { 0 };
            self.mem.write(addr + 8, &wb);
            head = (head + 1) % count;
        }
        self.regs[RDH / 4] = head;
        self.regs[GPRC / 4] = self.regs[GPRC / 4].wrapping_add(1);
        self.regs[TPR / 4] = self.regs[TPR / 4].wrapping_add(1);
        let mut cause = ICR_RXT0;
        let left = free - needed;
        let threshold = count >> (((rctl >> 8) & 3) + 1);
        if left <= threshold {
            cause |= ICR_RXDMT0;
        }
        self.raise(cause);
        true
    }
}

fn get16(d: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([d[at], d[at + 1]])
}

fn put16(d: &mut [u8], at: usize, v: u16) {
    d[at..at + 2].copy_from_slice(&v.to_be_bytes());
}

fn get32(d: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(d[at..at + 4].try_into().unwrap())
}

fn put32(d: &mut [u8], at: usize, v: u32) {
    d[at..at + 4].copy_from_slice(&v.to_be_bytes());
}

/// Stores at `sloc` the Internet checksum of bytes `css..=cse` (to the end
/// when `cse` is 0).
fn put_checksum(d: &mut [u8], sloc: usize, css: usize, cse: usize) {
    let mut n = d.len();
    if cse != 0 && cse < n {
        n = cse + 1;
    }
    if css >= n || sloc + 2 > d.len() || sloc + 1 >= n {
        return;
    }
    let sum = !fold(sum16(&d[css..n]));
    put16(d, sloc, if sum == 0 { 0xFFFF } else { sum });
}

/// One's complement sum of big-endian 16-bit words (not folded).
pub fn sum16(d: &[u8]) -> u32 {
    let mut s = 0u32;
    let mut c = d.chunks_exact(2);
    for w in &mut c {
        s = s.wrapping_add(u16::from_be_bytes([w[0], w[1]]) as u32);
    }
    if let [b] = c.remainder() {
        s = s.wrapping_add((*b as u32) << 8);
    }
    s
}

pub fn fold(mut s: u32) -> u16 {
    while s >> 16 != 0 {
        s = (s & 0xFFFF) + (s >> 16);
    }
    s as u16
}

/// Ethernet CRC-32 (the FCS the card appends to received frames).
fn crc32(d: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &b in d {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xEDB8_8320
            } else {
                c >> 1
            };
        }
    }
    !c
}

impl MmioDevice for E1000 {
    fn save(&mut self, w: &mut crate::state::StateWriter) {
        let s = self.0.lock().unwrap();
        crate::save_fields!(w, s; regs, phy, eecd, tx, io_addr);
        w.put(&s.eeprom[..]);
        s.irq.save(w);
    }

    fn load(&mut self, r: &mut crate::state::StateReader) -> crate::Result<()> {
        let mut s = self.0.lock().unwrap();
        crate::load_fields!(r, s; regs, phy, eecd, tx, io_addr);
        let eeprom: Vec<u16> = r.get()?;
        if eeprom.len() == s.eeprom.len() {
            s.eeprom.copy_from_slice(&eeprom);
        }
        s.irq.load(r)?;
        s.rx_queue.clear();
        Ok(())
    }

    fn mmio_read(&mut self, offset: u64, data: &mut [u8]) {
        let mut s = self.0.lock().unwrap();
        let mut at = 0;
        while at < data.len() {
            let off = offset as usize + at;
            let v = s.read(off & (MMIO_SIZE as usize - 1)).to_le_bytes();
            let shift = off & 3;
            let n = (4 - shift).min(data.len() - at);
            data[at..at + n].copy_from_slice(&v[shift..shift + n]);
            at += n;
        }
    }

    fn mmio_write(&mut self, offset: u64, data: &[u8]) {
        let mut s = self.0.lock().unwrap();
        let mut at = 0;
        while at < data.len() {
            let off = (offset as usize + at) & (MMIO_SIZE as usize - 1);
            let shift = off & 3;
            let n = (4 - shift).min(data.len() - at);
            let v = if shift == 0 && n == 4 {
                u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
            } else {
                // Partial write: merge with the register's stored value.
                let mut b = s.reg(off & !3).to_le_bytes();
                b[shift..shift + n].copy_from_slice(&data[at..at + n]);
                u32::from_le_bytes(b)
            };
            s.write(off, v);
            at += n;
        }
    }
}

/// BAR1: IOADDR (offset 0) selects a register, IODATA (offset 4) accesses it.
impl PortDevice for E1000 {
    fn read(&mut self, offset: u16, size: u8) -> u32 {
        let mut s = self.0.lock().unwrap();
        let v = match offset & !3 {
            0 => s.io_addr,
            4 => {
                let a = s.io_addr as usize & (MMIO_SIZE as usize - 1);
                s.read(a)
            }
            _ => 0xFFFF_FFFF,
        };
        let shift = (offset & 3) * 8;
        let mask = if size >= 4 {
            u32::MAX
        } else {
            (1 << (size * 8)) - 1
        };
        (v >> shift) & mask
    }

    fn write(&mut self, offset: u16, _size: u8, value: u32) {
        let mut s = self.0.lock().unwrap();
        match offset & !3 {
            0 => s.io_addr = value & 0x1FFFC,
            4 => {
                let a = s.io_addr as usize & (MMIO_SIZE as usize - 1);
                s.write(a, value);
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
    use std::sync::mpsc;

    fn card() -> (E1000, Arc<GuestMemory>, mpsc::Receiver<Vec<u8>>) {
        let mem = Arc::new(GuestMemory::new(4).unwrap());
        let irq = PciIrq::new(PirqRouting::default(), ChipsetHandle::new(), 3, 0);
        let (tx, rx) = mpsc::channel();
        let nic = E1000::new(
            mem.clone(),
            irq,
            [0x52, 0x54, 0x00, 0x12, 0x34, 0x56],
            true,
            Box::new(move |f: &[u8]| {
                let _ = tx.send(f.to_vec());
            }),
        );
        (nic, mem, rx)
    }

    fn w(n: &mut E1000, r: usize, v: u32) {
        n.mmio_write(r as u64, &v.to_le_bytes());
    }

    fn r(n: &mut E1000, r: usize) -> u32 {
        let mut b = [0u8; 4];
        n.mmio_read(r as u64, &mut b);
        u32::from_le_bytes(b)
    }

    /// Reads EEPROM word `addr` by Microwire bit-banging, as Linux does.
    fn microwire_read(n: &mut E1000, addr: u32) -> u16 {
        let clock = |n: &mut E1000, di: bool| {
            let base = EECD_CS | if di { EECD_DI } else { 0 };
            w(n, EECD, base);
            w(n, EECD, base | EECD_SK);
            w(n, EECD, base);
        };
        w(n, EECD, EECD_CS);
        let cmd = 0b110 << 6 | addr; // start bit + READ + address
        for i in (0..9).rev() {
            clock(n, cmd >> i & 1 != 0);
        }
        let mut v = 0u16;
        for _ in 0..16 {
            w(n, EECD, EECD_CS | EECD_SK);
            v = v << 1 | (r(n, EECD) & EECD_DO != 0) as u16;
            w(n, EECD, EECD_CS);
        }
        w(n, EECD, 0);
        v
    }

    #[test]
    fn eeprom_and_phy() {
        let (mut n, _, _) = card();
        assert_eq!(microwire_read(&mut n, 0), 0x5452);
        assert_eq!(microwire_read(&mut n, 2), 0x5634);
        let sum = (0..64).fold(0u16, |a, i| a.wrapping_add(microwire_read(&mut n, i)));
        assert_eq!(sum, 0xBABA);
        w(&mut n, EERD, 1 << 8 | EERD_START);
        assert_eq!(r(&mut n, EERD) >> 16, 0x1200);
        // PHY ID through MDIC.
        w(&mut n, MDIC, MDIC_OP_READ << 26 | 1 << 21 | 2 << 16);
        let v = r(&mut n, MDIC);
        assert!(v & MDIC_READY != 0);
        assert_eq!(v & 0xFFFF, 0x0141);
        assert!(r(&mut n, STATUS) & STATUS_LU != 0);
        assert_eq!(r(&mut n, RAL0), 0x1200_5452);
    }

    #[test]
    fn transmit_with_checksum_offload_and_receive() {
        let (mut n, mem, out) = card();
        // Transmit ring of 8 descriptors at 0x10000, receive ring at 0x11000.
        w(&mut n, TDBAL, 0x10000);
        w(&mut n, TDLEN, 8 * 16);
        w(&mut n, TCTL, TCTL_EN);
        w(&mut n, IMS, ICR_TXDW | ICR_RXT0);
        // A UDP/IPv4 frame with the checksums left for the card.
        let mut frame = vec![0u8; 14 + 20 + 8 + 4];
        frame[12..14].copy_from_slice(&[0x08, 0x00]);
        let ip = &mut frame[14..34];
        ip[0] = 0x45;
        ip[2..4].copy_from_slice(&32u16.to_be_bytes());
        ip[8] = 64;
        ip[9] = 17;
        ip[12..16].copy_from_slice(&[10, 0, 2, 15]);
        ip[16..20].copy_from_slice(&[10, 0, 2, 2]);
        frame[34..36].copy_from_slice(&1000u16.to_be_bytes());
        frame[36..38].copy_from_slice(&2000u16.to_be_bytes());
        frame[38..40].copy_from_slice(&12u16.to_be_bytes());
        frame[42..46].copy_from_slice(b"ping");
        // Pseudo-header sum in the UDP checksum field, as Linux leaves it.
        let ph = sum16(&[10, 0, 2, 15, 10, 0, 2, 2]) + 17 + 12;
        put16(&mut frame, 40, fold(ph));
        mem.write(0x20000, &frame);
        // Context descriptor: IP header at 14 (checksum at 24), UDP at 34.
        let mut ctx = [0u8; 16];
        ctx[0] = 14;
        ctx[1] = 24;
        ctx[2..4].copy_from_slice(&33u16.to_le_bytes());
        ctx[4] = 34;
        ctx[5] = 40;
        ctx[8..12].copy_from_slice(&(TXD_CMD_DEXT | TXD_CMD_IP).to_le_bytes());
        mem.write(0x10000, &ctx);
        // Data descriptor with IXSM and TXSM.
        let mut d = [0u8; 16];
        d[0..8].copy_from_slice(&0x20000u64.to_le_bytes());
        let cmd = TXD_CMD_DEXT | TXD_DTYP_D | TXD_CMD_EOP | TXD_CMD_RS | frame.len() as u32;
        d[8..12].copy_from_slice(&cmd.to_le_bytes());
        d[13] = POPTS_IXSM | POPTS_TXSM;
        mem.write(0x10010, &d);
        w(&mut n, TDT, 2);
        let sent = out.try_recv().expect("frame sent");
        assert_eq!(fold(sum16(&sent[14..34])), 0xFFFF, "IP checksum");
        let udp_sum = sum16(&sent[34..46]) + sum16(&sent[26..34]) + 17 + 12;
        assert_eq!(fold(udp_sum), 0xFFFF, "UDP checksum");
        assert_eq!(r(&mut n, TDH), 2);
        assert_eq!(mem.read_u8(0x1001C) & TXD_STAT_DD, TXD_STAT_DD);
        assert!(r(&mut n, ICR) & ICR_TXDW != 0);

        // Receive: 8 descriptors (the minimum ring) with 2 KiB buffers.
        for i in 0..8u64 {
            mem.write(0x11000 + i * 16, &(0x30000 + i * 0x800).to_le_bytes());
        }
        w(&mut n, RDBAL, 0x11000);
        w(&mut n, RDLEN, 8 * 16);
        w(&mut n, RDT, 3);
        w(&mut n, RCTL, RCTL_EN);
        let h = n.handle();
        assert!(h.deliver(&sent));
        assert_eq!(r(&mut n, RDH), 1);
        let mut buf = vec![0u8; sent.len()];
        mem.read(0x30000, &mut buf);
        assert_eq!(buf, sent);
        let mut wb = [0u8; 8];
        mem.read(0x11008, &mut wb);
        assert_eq!(u16::from_le_bytes([wb[0], wb[1]]) as usize, 60 + 4); // padded + FCS
        assert_eq!(
            wb[4] & (RXD_STAT_DD | RXD_STAT_EOP),
            RXD_STAT_DD | RXD_STAT_EOP
        );
        assert!(r(&mut n, ICR) & ICR_RXT0 != 0);
        // Ring full (RDT = 3, head 1 → 2 free): the third frame waits
        // until the guest gives more descriptors.
        h.deliver(&sent);
        h.deliver(&sent);
        h.deliver(&sent);
        assert_eq!(r(&mut n, RDH), 3);
        w(&mut n, RDT, 0);
        assert_eq!(r(&mut n, RDH), 4);
    }

    #[test]
    fn tcp_segmentation() {
        let (mut n, mem, out) = card();
        w(&mut n, TDBAL, 0x10000);
        w(&mut n, TDLEN, 8 * 16);
        w(&mut n, TCTL, TCTL_EN);
        // Ethernet + IPv4 + TCP headers, then 2500 bytes of payload.
        let hdr = 14 + 20 + 20;
        let payload = 2500;
        let mut pkt = vec![0u8; hdr + payload];
        pkt[12..14].copy_from_slice(&[0x08, 0x00]);
        pkt[14] = 0x45;
        pkt[18..20].copy_from_slice(&0x1000u16.to_be_bytes()); // IP id
        pkt[22] = 64;
        pkt[23] = 6;
        pkt[26..30].copy_from_slice(&[10, 0, 2, 15]);
        pkt[30..34].copy_from_slice(&[1, 2, 3, 4]);
        pkt[38..42].copy_from_slice(&1000u32.to_be_bytes()); // seq
        pkt[46] = 0x50; // data offset
        pkt[47] = 0x18; // PSH ACK
        for (i, b) in pkt[hdr..].iter_mut().enumerate() {
            *b = i as u8;
        }
        let ph = sum16(&pkt[26..34]) + 6;
        put16(&mut pkt, 50, fold(ph));
        mem.write(0x20000, &pkt);
        let mut ctx = [0u8; 16];
        ctx[0] = 14;
        ctx[1] = 24;
        ctx[2..4].copy_from_slice(&33u16.to_le_bytes());
        ctx[4] = 34;
        ctx[5] = 50;
        let tucmd = TXD_CMD_DEXT | TXD_CMD_IP | TXD_CMD_TCP | TXD_CMD_TSE | payload as u32;
        ctx[8..12].copy_from_slice(&tucmd.to_le_bytes());
        ctx[13] = hdr as u8;
        ctx[14..16].copy_from_slice(&1000u16.to_le_bytes()); // MSS
        mem.write(0x10000, &ctx);
        let mut d = [0u8; 16];
        d[0..8].copy_from_slice(&0x20000u64.to_le_bytes());
        let cmd = TXD_CMD_DEXT | TXD_DTYP_D | TXD_CMD_EOP | TXD_CMD_TSE | pkt.len() as u32;
        d[8..12].copy_from_slice(&cmd.to_le_bytes());
        d[13] = POPTS_IXSM | POPTS_TXSM;
        mem.write(0x10010, &d);
        w(&mut n, TDT, 2);
        let segs: Vec<Vec<u8>> = out.try_iter().collect();
        assert_eq!(segs.len(), 3);
        let mut data = Vec::new();
        for (i, s) in segs.iter().enumerate() {
            let tcp_len = s.len() - 34;
            assert_eq!(get16(s, 16) as usize, s.len() - 14, "IP total length");
            assert_eq!(get16(s, 18), 0x1000 + i as u16, "IP id");
            assert_eq!(get32(s, 38), 1000 + 1000 * i as u32, "sequence");
            assert_eq!(fold(sum16(&s[14..34])), 0xFFFF, "IP checksum");
            let sum = sum16(&s[34..]) + sum16(&s[26..34]) + 6 + tcp_len as u32;
            assert_eq!(fold(sum), 0xFFFF, "TCP checksum of segment {i}");
            let psh = s[47] & 0x08 != 0;
            assert_eq!(psh, i == 2, "PSH only on the last segment");
            data.extend_from_slice(&s[hdr..]);
        }
        assert_eq!(data, pkt[hdr..]);
    }
}
