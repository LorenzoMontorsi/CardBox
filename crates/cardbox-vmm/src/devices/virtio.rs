//! Paravirtual devices: virtio-net and virtio-blk on the legacy (0.9.5)
//! virtio PCI transport, which every virtio driver supports (Linux,
//! SeaBIOS, the virtio-win drivers for Windows, the BSDs).
//!
//! Each device is a PCI function (vendor 1AF4) with one I/O BAR:
//!
//! | offset | register                                    |
//! |--------|---------------------------------------------|
//! | 0x00   | device features (32 bits)                   |
//! | 0x04   | driver features                             |
//! | 0x08   | page frame number of the selected queue     |
//! | 0x0C   | size of the selected queue (16 bits)        |
//! | 0x0E   | queue select                                |
//! | 0x10   | queue notify                                |
//! | 0x12   | device status (8 bits; 0 resets)            |
//! | 0x13   | ISR status (8 bits; reading clears it)      |
//! | 0x14   | device configuration                        |
//!
//! A queue occupies guest pages from PFN × 4096: the descriptor table,
//! the available ring, then (at the next page) the used ring.

use super::PortDevice;
use super::pci::{PciFunction, PciIrq};
use crate::memory::GuestMemory;
use cardbox_core::disk::{BlockDevice, SECTOR_SIZE};
use std::collections::VecDeque;
use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;

pub const IO_SIZE: u32 = 0x40;
/// Entries per queue (SeaBIOS accepts at most 128).
const QUEUE_SIZE: u16 = 128;

const F_INDIRECT_DESC: u32 = 1 << 28;

const DESC_NEXT: u16 = 1;
const DESC_WRITE: u16 = 2;
const DESC_INDIRECT: u16 = 4;

const STATUS_DRIVER_OK: u8 = 4;

/// Frames queued for the guest while it has no receive buffers.
const RX_QUEUE_MAX: usize = 512;

fn pci_function(device: u16, class: u32, kind: u16, io_base: Arc<AtomicU32>) -> PciFunction {
    let mut f = PciFunction::new(0x1AF4, device, 0, class, 0);
    f.set16(0x2C, 0x1AF4);
    f.set16(0x2E, kind);
    f.set8(0x3D, 1); // INTA#
    f.add_io_bar(0, IO_SIZE, io_base);
    f
}

/// PCI function of a virtio network card.
pub fn net_pci_function(io_base: Arc<AtomicU32>) -> PciFunction {
    pci_function(0x1000, 0x02_00_00, 1, io_base)
}

/// PCI function of a virtio disk.
pub fn blk_pci_function(io_base: Arc<AtomicU32>) -> PciFunction {
    pci_function(0x1001, 0x01_00_00, 2, io_base)
}

// ---- virtqueues -----------------------------------------------------------

/// A descriptor chain taken from the available ring.
struct Chain {
    head: u16,
    /// (guest address, length, device-writable)
    parts: Vec<(u64, u32, bool)>,
}

impl Chain {
    /// Everything the device may read, concatenated.
    fn readable(&self, mem: &GuestMemory) -> Vec<u8> {
        let mut out = Vec::new();
        for &(addr, len, w) in &self.parts {
            if !w {
                let start = out.len();
                out.resize(start + len as usize, 0);
                mem.read(addr, &mut out[start..]);
            }
        }
        out
    }

    fn writable_len(&self) -> usize {
        self.parts
            .iter()
            .filter(|p| p.2)
            .map(|p| p.1 as usize)
            .sum()
    }

    /// Writes `data` across the writable parts; returns the bytes written.
    fn write(&self, mem: &GuestMemory, mut data: &[u8]) -> usize {
        let mut written = 0;
        for &(addr, len, w) in &self.parts {
            if !w || data.is_empty() {
                continue;
            }
            let n = (len as usize).min(data.len());
            mem.write(addr, &data[..n]);
            data = &data[n..];
            written += n;
        }
        written
    }
}

#[derive(Default)]
struct Queue {
    pfn: u32,
    last_avail: u16,
}

impl Queue {
    fn desc(&self) -> u64 {
        (self.pfn as u64) << 12
    }

    fn avail(&self) -> u64 {
        self.desc() + 16 * QUEUE_SIZE as u64
    }

    fn used(&self) -> u64 {
        (self.avail() + 6 + 2 * QUEUE_SIZE as u64 + 4095) & !4095
    }

    /// Takes the next available chain.
    fn pop(&mut self, mem: &GuestMemory) -> Option<Chain> {
        if self.pfn == 0 {
            return None;
        }
        let mut b = [0u8; 2];
        mem.read(self.avail() + 2, &mut b);
        if u16::from_le_bytes(b) == self.last_avail {
            return None;
        }
        let slot = self.last_avail % QUEUE_SIZE;
        mem.read(self.avail() + 4 + 2 * slot as u64, &mut b);
        self.last_avail = self.last_avail.wrapping_add(1);
        let head = u16::from_le_bytes(b) % QUEUE_SIZE;
        let mut parts = Vec::new();
        walk(mem, self.desc(), QUEUE_SIZE as u32, head, &mut parts, true);
        Some(Chain { head, parts })
    }

    /// Returns a chain to the driver with `len` bytes written.
    fn push(&mut self, mem: &GuestMemory, head: u16, len: u32) {
        let used = self.used();
        let mut b = [0u8; 2];
        mem.read(used + 2, &mut b);
        let idx = u16::from_le_bytes(b);
        let at = used + 4 + 8 * (idx % QUEUE_SIZE) as u64;
        let mut e = [0u8; 8];
        e[0..4].copy_from_slice(&(head as u32).to_le_bytes());
        e[4..8].copy_from_slice(&len.to_le_bytes());
        mem.write(at, &e);
        mem.write(used + 2, &idx.wrapping_add(1).to_le_bytes());
    }

    /// Whether the driver asked for no interrupts (VRING_AVAIL_F_NO_INTERRUPT).
    fn interrupts_suppressed(&self, mem: &GuestMemory) -> bool {
        let mut b = [0u8; 2];
        mem.read(self.avail(), &mut b);
        u16::from_le_bytes(b) & 1 != 0
    }
}

/// Follows a descriptor chain in the table at `table` (`size` entries).
fn walk(
    mem: &GuestMemory,
    table: u64,
    size: u32,
    first: u16,
    parts: &mut Vec<(u64, u32, bool)>,
    allow_indirect: bool,
) {
    let mut i = first as u32;
    for _ in 0..size {
        if i >= size {
            break;
        }
        let mut d = [0u8; 16];
        mem.read(table + 16 * i as u64, &mut d);
        let addr = u64::from_le_bytes(d[0..8].try_into().unwrap());
        let len = u32::from_le_bytes(d[8..12].try_into().unwrap());
        let flags = u16::from_le_bytes([d[12], d[13]]);
        let next = u16::from_le_bytes([d[14], d[15]]);
        if flags & DESC_INDIRECT != 0 && allow_indirect {
            walk(mem, addr, (len / 16).min(1024), 0, parts, false);
        } else {
            parts.push((addr, len, flags & DESC_WRITE != 0));
        }
        if flags & DESC_NEXT == 0 {
            break;
        }
        i = next as u32;
    }
}

// ---- transport --------------------------------------------------------------

/// What a virtio device does on top of the common transport.
trait Device: Send {
    fn features(&self) -> u32;
    fn queues(&self) -> usize;
    fn config(&self) -> Vec<u8>;
    /// The driver notified queue `q`. Returns true if the device used
    /// buffers (an interrupt may be due).
    fn notify(&mut self, q: usize, queues: &mut [Queue], mem: &GuestMemory) -> bool;
    fn reset(&mut self) {}
}

struct Transport<D: Device> {
    mem: Arc<GuestMemory>,
    irq: PciIrq,
    driver_features: u32,
    status: u8,
    isr: u8,
    queue_sel: u16,
    queues: Vec<Queue>,
    dev: D,
}

impl<D: Device> Transport<D> {
    fn save(&self, w: &mut crate::state::StateWriter) {
        crate::save_fields!(w, self; driver_features, status, isr, queue_sel);
        for q in &self.queues {
            w.put(&(q.pfn, q.last_avail));
        }
        self.irq.save(w);
    }

    fn load(&mut self, r: &mut crate::state::StateReader) -> crate::Result<()> {
        crate::load_fields!(r, self; driver_features, status, isr, queue_sel);
        for q in &mut self.queues {
            (q.pfn, q.last_avail) = r.get()?;
        }
        self.irq.load(r)
    }

    fn new(mem: Arc<GuestMemory>, irq: PciIrq, dev: D) -> Self {
        let queues = (0..dev.queues()).map(|_| Queue::default()).collect();
        Transport {
            mem,
            irq,
            driver_features: 0,
            status: 0,
            isr: 0,
            queue_sel: 0,
            queues,
            dev,
        }
    }

    fn reset(&mut self) {
        self.driver_features = 0;
        self.status = 0;
        self.isr = 0;
        self.queue_sel = 0;
        for q in &mut self.queues {
            *q = Queue::default();
        }
        self.dev.reset();
        self.irq.set(false);
    }

    /// Raises the queue interrupt unless the driver suppressed it on `q`.
    fn interrupt(&mut self, q: usize) {
        if self.queues[q].interrupts_suppressed(&self.mem) {
            return;
        }
        self.isr |= 1;
        self.irq.set(true);
    }

    fn read(&mut self, offset: u16, size: u8) -> u32 {
        let sel = self.queue_sel as usize;
        let reg = |v: u32, base: u16| v >> ((offset - base) * 8);
        let v = match offset {
            0x00..=0x03 => reg(self.dev.features() | F_INDIRECT_DESC, 0),
            0x04..=0x07 => reg(self.driver_features, 4),
            0x08..=0x0B => reg(self.queues.get(sel).map_or(0, |q| q.pfn), 8),
            0x0C..=0x0D => reg(
                if sel < self.queues.len() {
                    QUEUE_SIZE as u32
                } else {
                    0
                },
                0x0C,
            ),
            0x0E..=0x0F => reg(self.queue_sel as u32, 0x0E),
            0x12 => self.status as u32,
            0x13 => {
                let v = self.isr;
                self.isr = 0;
                self.irq.set(false);
                v as u32
            }
            0x14.. => {
                let cfg = self.dev.config();
                let at = (offset - 0x14) as usize;
                let mut b = [0u8; 4];
                for (i, x) in b.iter_mut().enumerate().take(size as usize) {
                    *x = cfg.get(at + i).copied().unwrap_or(0);
                }
                u32::from_le_bytes(b)
            }
            _ => 0,
        };
        if size >= 4 {
            v
        } else {
            v & ((1 << (size * 8)) - 1)
        }
    }

    fn write(&mut self, offset: u16, value: u32) {
        match offset {
            0x04 => self.driver_features = value,
            0x08 => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    *q = Queue {
                        pfn: value,
                        last_avail: 0,
                    };
                }
            }
            0x0E => self.queue_sel = value as u16,
            0x10 => {
                let q = value as usize;
                if q < self.queues.len() && self.dev.notify(q, &mut self.queues, &self.mem) {
                    self.interrupt(q);
                }
            }
            0x12 => {
                if value as u8 == 0 {
                    self.reset();
                } else {
                    self.status = value as u8;
                }
            }
            _ => {}
        }
    }
}

// ---- virtio-net -----------------------------------------------------------

const NET_F_CSUM: u32 = 1 << 0;
const NET_F_MAC: u32 = 1 << 5;
const NET_F_STATUS: u32 = 1 << 16;
/// Legacy virtio_net_hdr without mergeable buffers.
const NET_HDR: usize = 10;

pub type FrameSink = Box<dyn FnMut(&[u8]) + Send>;

struct Net {
    mac: [u8; 6],
    link: bool,
    sink: FrameSink,
    rx_queue: VecDeque<Vec<u8>>,
    driver_ok: bool,
}

impl Net {
    /// Puts `frame` in the next receive buffer; false if there is none.
    fn receive(&mut self, frame: &[u8], queues: &mut [Queue], mem: &GuestMemory) -> bool {
        let Some(chain) = queues[0].pop(mem) else {
            return false;
        };
        let mut data = vec![0u8; NET_HDR];
        data.extend_from_slice(frame);
        let n = chain.write(mem, &data);
        queues[0].push(mem, chain.head, n as u32);
        true
    }

    fn flush_rx(&mut self, queues: &mut [Queue], mem: &GuestMemory) -> bool {
        let mut any = false;
        while let Some(f) = self.rx_queue.pop_front() {
            if !self.receive(&f, queues, mem) {
                self.rx_queue.push_front(f);
                break;
            }
            any = true;
        }
        any
    }
}

impl Device for Net {
    fn features(&self) -> u32 {
        NET_F_CSUM | NET_F_MAC | NET_F_STATUS
    }

    fn queues(&self) -> usize {
        2
    }

    fn config(&self) -> Vec<u8> {
        let mut c = self.mac.to_vec();
        c.extend_from_slice(&(self.link as u16).to_le_bytes()); // LINK_UP
        c
    }

    fn notify(&mut self, q: usize, queues: &mut [Queue], mem: &GuestMemory) -> bool {
        match q {
            0 => self.flush_rx(queues, mem),
            _ => {
                let mut any = false;
                while let Some(chain) = queues[1].pop(mem) {
                    let mut pkt = chain.readable(mem);
                    queues[1].push(mem, chain.head, 0);
                    any = true;
                    if pkt.len() <= NET_HDR || !self.link {
                        continue;
                    }
                    let hdr: Vec<u8> = pkt.drain(..NET_HDR).collect();
                    // NEEDS_CSUM: fill in the checksum the guest left out.
                    if hdr[0] & 1 != 0 {
                        let start = u16::from_le_bytes([hdr[6], hdr[7]]) as usize;
                        let at = start + u16::from_le_bytes([hdr[8], hdr[9]]) as usize;
                        if at + 2 <= pkt.len() {
                            let sum = crate::net::finish(crate::net::sum16(&pkt[start..]));
                            // The guest seeded the field with the pseudo-header sum.
                            pkt[at..at + 2].copy_from_slice(&sum.to_be_bytes());
                        }
                    }
                    (self.sink)(&pkt);
                }
                any
            }
        }
    }

    fn reset(&mut self) {
        self.rx_queue.clear();
        self.driver_ok = false;
    }
}

/// A virtio network card; its I/O BAR is a [`PortDevice`].
#[derive(Clone)]
pub struct VirtioNet(Arc<Mutex<Transport<Net>>>);

/// Hands received frames to a [`VirtioNet`] from another thread.
pub struct VirtioNetHandle(Weak<Mutex<Transport<Net>>>);

impl VirtioNet {
    pub fn new(
        mem: Arc<GuestMemory>,
        irq: PciIrq,
        mac: [u8; 6],
        link: bool,
        sink: FrameSink,
    ) -> Self {
        let net = Net {
            mac,
            link,
            sink,
            rx_queue: VecDeque::new(),
            driver_ok: false,
        };
        VirtioNet(Arc::new(Mutex::new(Transport::new(mem, irq, net))))
    }

    pub fn handle(&self) -> VirtioNetHandle {
        VirtioNetHandle(Arc::downgrade(&self.0))
    }
}

impl VirtioNetHandle {
    /// Delivers an Ethernet frame to the guest; false once the card is gone.
    pub fn deliver(&self, frame: &[u8]) -> bool {
        let Some(t) = self.0.upgrade() else {
            return false;
        };
        let mut t = t.lock().unwrap();
        if !t.dev.link || t.status & STATUS_DRIVER_OK == 0 {
            return true;
        }
        let t = &mut *t;
        let delivered = t.dev.rx_queue.is_empty() && t.dev.receive(frame, &mut t.queues, &t.mem);
        if delivered {
            t.interrupt(0);
        } else if t.dev.rx_queue.len() < RX_QUEUE_MAX {
            t.dev.rx_queue.push_back(frame.to_vec());
        }
        true
    }
}

impl PortDevice for VirtioNet {
    fn save(&mut self, w: &mut crate::state::StateWriter) {
        self.0.lock().unwrap().save(w)
    }

    fn load(&mut self, r: &mut crate::state::StateReader) -> crate::Result<()> {
        let mut t = self.0.lock().unwrap();
        t.dev.rx_queue.clear();
        t.load(r)
    }

    fn read(&mut self, offset: u16, size: u8) -> u32 {
        self.0.lock().unwrap().read(offset, size)
    }

    fn write(&mut self, offset: u16, _size: u8, value: u32) {
        self.0.lock().unwrap().write(offset, value)
    }
}

// ---- virtio-blk -----------------------------------------------------------

const BLK_F_SEG_MAX: u32 = 1 << 2;
const BLK_F_FLUSH: u32 = 1 << 9;
const BLK_T_IN: u32 = 0;
const BLK_T_OUT: u32 = 1;
const BLK_T_FLUSH: u32 = 4;
const BLK_T_GET_ID: u32 = 8;
const BLK_S_OK: u8 = 0;
const BLK_S_IOERR: u8 = 1;
const BLK_S_UNSUPP: u8 = 2;

/// The host side of a virtio disk.
struct BlkDisk {
    disk: Box<dyn BlockDevice>,
    serial: String,
}

/// The queue side: requests run on a thread of the device, so a slow host
/// disk never holds a vCPU.
struct Blk {
    sectors: u64,
    /// The driver notified the queue since it was last found empty.
    pending: bool,
    /// A request is running, without the transport's lock.
    busy: bool,
    stop: bool,
}

impl BlkDisk {
    /// Runs one request; returns the bytes written to the guest.
    fn request(&mut self, chain: &Chain, mem: &GuestMemory) -> usize {
        let readable = chain.readable(mem);
        let room = chain.writable_len();
        if readable.len() < 16 || room == 0 {
            return 0;
        }
        let kind = u32::from_le_bytes(readable[0..4].try_into().unwrap());
        let sector = u64::from_le_bytes(readable[8..16].try_into().unwrap());
        let in_room = room - 1; // the last byte is the status
        let total = self.disk.sector_count();
        let fits = |bytes: usize| sector.saturating_add((bytes / SECTOR_SIZE) as u64) <= total;
        let mut reply = Vec::new();
        let status = match kind {
            BLK_T_IN => {
                let n = in_room / SECTOR_SIZE * SECTOR_SIZE;
                reply.resize(n, 0);
                if !fits(n) || self.disk.read_sectors(sector, &mut reply).is_err() {
                    reply.clear();
                    BLK_S_IOERR
                } else {
                    BLK_S_OK
                }
            }
            BLK_T_OUT => {
                let data = &readable[16..];
                let n = data.len() / SECTOR_SIZE * SECTOR_SIZE;
                if !fits(n) || self.disk.write_sectors(sector, &data[..n]).is_err() {
                    BLK_S_IOERR
                } else {
                    BLK_S_OK
                }
            }
            BLK_T_FLUSH => {
                if self.disk.flush().is_ok() {
                    BLK_S_OK
                } else {
                    BLK_S_IOERR
                }
            }
            BLK_T_GET_ID => {
                let mut id = self.serial.as_bytes().to_vec();
                id.resize(20, 0);
                id.truncate(in_room);
                reply = id;
                BLK_S_OK
            }
            _ => BLK_S_UNSUPP,
        };
        // Data, then the status in the chain's last writable byte.
        let mut out = reply;
        out.resize(in_room, 0);
        out.push(status);
        let written = chain.write(mem, &out);
        if kind == BLK_T_IN || kind == BLK_T_GET_ID {
            written
        } else {
            1
        }
    }
}

impl Device for Blk {
    fn features(&self) -> u32 {
        BLK_F_SEG_MAX | BLK_F_FLUSH
    }

    fn queues(&self) -> usize {
        1
    }

    fn config(&self) -> Vec<u8> {
        let mut c = Vec::with_capacity(24);
        c.extend_from_slice(&self.sectors.to_le_bytes());
        c.extend_from_slice(&0u32.to_le_bytes()); // size_max
        c.extend_from_slice(&(QUEUE_SIZE as u32 - 2).to_le_bytes()); // seg_max
        c
    }

    fn notify(&mut self, _q: usize, _queues: &mut [Queue], _mem: &GuestMemory) -> bool {
        self.pending = true;
        false // the thread raises the interrupts
    }

    fn reset(&mut self) {
        self.pending = false;
    }
}

struct BlkShared {
    transport: Mutex<Transport<Blk>>,
    /// Taken only while running a request (never waiting for `transport`).
    disk: Mutex<BlkDisk>,
    /// The queue was notified, or the thread must stop.
    notified: Condvar,
    /// A request ended.
    ended: Condvar,
}

impl BlkShared {
    fn transport(&self) -> MutexGuard<'_, Transport<Blk>> {
        self.transport.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait(&self, until: impl Fn(&Blk) -> bool) -> MutexGuard<'_, Transport<Blk>> {
        self.ended
            .wait_while(self.transport(), |t| !until(&t.dev))
            .unwrap_or_else(|e| e.into_inner())
    }

    fn drain(&self) -> MutexGuard<'_, Transport<Blk>> {
        self.wait(|d| !d.pending && !d.busy)
    }

    fn run(&self) {
        let mut guard = self.transport();
        while !guard.dev.stop {
            if !guard.dev.pending {
                guard = self.notified.wait(guard).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            let t = &mut *guard;
            let Some(chain) = t.queues[0].pop(&t.mem) else {
                t.dev.pending = false;
                self.ended.notify_all();
                continue;
            };
            t.dev.busy = true;
            let mem = t.mem.clone();
            drop(guard);
            let n = self
                .disk
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .request(&chain, &mem);
            guard = self.transport();
            guard.dev.busy = false;
            guard.queues[0].push(&mem, chain.head, n as u32);
            guard.interrupt(0);
            self.ended.notify_all();
        }
    }
}

/// A virtio disk; its I/O BAR is a [`PortDevice`].
pub struct VirtioBlk {
    shared: Arc<BlkShared>,
    thread: Option<JoinHandle<()>>,
}

impl VirtioBlk {
    pub fn new(
        mem: Arc<GuestMemory>,
        irq: PciIrq,
        disk: Box<dyn BlockDevice>,
        serial: &str,
    ) -> Self {
        let queue = Blk {
            sectors: disk.sector_count(),
            pending: false,
            busy: false,
            stop: false,
        };
        let shared = Arc::new(BlkShared {
            transport: Mutex::new(Transport::new(mem, irq, queue)),
            disk: Mutex::new(BlkDisk {
                disk,
                serial: serial.to_string(),
            }),
            notified: Condvar::new(),
            ended: Condvar::new(),
        });
        let run = shared.clone();
        let thread = std::thread::Builder::new()
            .name("cardbox-virtio-blk".into())
            .spawn(move || run.run())
            .expect("cannot start a disk thread");
        VirtioBlk {
            shared,
            thread: Some(thread),
        }
    }
}

impl Drop for VirtioBlk {
    fn drop(&mut self) {
        self.shared.transport().dev.stop = true;
        self.shared.notified.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl PortDevice for VirtioBlk {
    fn save(&mut self, w: &mut crate::state::StateWriter) {
        self.shared.drain().save(w)
    }

    fn load(&mut self, r: &mut crate::state::StateReader) -> crate::Result<()> {
        self.shared.drain().load(r)
    }

    /// Ends the queued requests, then writes the disk out.
    fn flush(&mut self) {
        drop(self.shared.drain());
        if let Err(e) = self.shared.disk.lock().unwrap().disk.flush() {
            log::warn!("virtio disk flush: {e}");
        }
    }

    fn read(&mut self, offset: u16, size: u8) -> u32 {
        self.shared.transport().read(offset, size)
    }

    fn write(&mut self, offset: u16, _size: u8, value: u32) {
        let mut t = if offset == 0x12 && value as u8 == 0 {
            // A reset is over when the register reads 0: end the request
            // that is using guest memory first.
            self.shared.transport().dev.pending = false;
            self.shared.wait(|d| !d.busy)
        } else {
            self.shared.transport()
        };
        t.write(offset, value);
        if t.dev.pending {
            self.shared.notified.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::chipset::ChipsetHandle;
    use crate::devices::pci::PirqRouting;
    use cardbox_core::disk::{DiskFormat, create_disk};
    use std::sync::mpsc;

    const RING: u64 = 0x10000; // PFN 0x10
    const BUF: u64 = 0x40000;

    fn irq() -> PciIrq {
        PciIrq::new(PirqRouting::default(), ChipsetHandle::new(), 8, 0)
    }

    /// Driver side of one queue at `ring`.
    struct Driver {
        ring: u64,
        avail_idx: u16,
        used_seen: u16,
        next_desc: u16,
    }

    impl Driver {
        fn new(ring: u64) -> Self {
            Driver {
                ring,
                avail_idx: 0,
                used_seen: 0,
                next_desc: 0,
            }
        }

        /// Posts a chain of (addr, len, writable) buffers.
        fn post(&mut self, mem: &GuestMemory, bufs: &[(u64, u32, bool)]) {
            let head = self.next_desc;
            for (i, &(addr, len, w)) in bufs.iter().enumerate() {
                let idx = self.next_desc;
                self.next_desc = (self.next_desc + 1) % QUEUE_SIZE;
                let mut d = [0u8; 16];
                d[0..8].copy_from_slice(&addr.to_le_bytes());
                d[8..12].copy_from_slice(&len.to_le_bytes());
                let mut flags = if w { DESC_WRITE } else { 0 };
                if i + 1 < bufs.len() {
                    flags |= DESC_NEXT;
                }
                d[12..14].copy_from_slice(&flags.to_le_bytes());
                d[14..16].copy_from_slice(&self.next_desc.to_le_bytes());
                mem.write(self.ring + 16 * idx as u64, &d);
            }
            let avail = self.ring + 16 * QUEUE_SIZE as u64;
            mem.write(
                avail + 4 + 2 * (self.avail_idx % QUEUE_SIZE) as u64,
                &head.to_le_bytes(),
            );
            self.avail_idx = self.avail_idx.wrapping_add(1);
            mem.write(avail + 2, &self.avail_idx.to_le_bytes());
        }

        /// The next used entry: (head, len).
        fn used(&mut self, mem: &GuestMemory) -> Option<(u32, u32)> {
            let q = Queue {
                pfn: (self.ring >> 12) as u32,
                last_avail: 0,
            };
            let mut b = [0u8; 2];
            mem.read(q.used() + 2, &mut b);
            if u16::from_le_bytes(b) == self.used_seen {
                return None;
            }
            let mut e = [0u8; 8];
            mem.read(
                q.used() + 4 + 8 * (self.used_seen % QUEUE_SIZE) as u64,
                &mut e,
            );
            self.used_seen += 1;
            Some((
                u32::from_le_bytes(e[0..4].try_into().unwrap()),
                u32::from_le_bytes(e[4..8].try_into().unwrap()),
            ))
        }
    }

    fn setup_queue<P: PortDevice>(dev: &mut P, q: u16, ring: u64) {
        dev.write(0x0E, 2, q as u32);
        assert_eq!(dev.read(0x0C, 2), QUEUE_SIZE as u32);
        dev.write(0x08, 4, (ring >> 12) as u32);
    }

    #[test]
    fn blk_write_read_flush_and_id() {
        let dir = tempfile::tempdir().unwrap();
        let disk = create_disk(&dir.path().join("d.img"), 1 << 20, DiskFormat::Raw).unwrap();
        let mem = Arc::new(GuestMemory::new(4).unwrap());
        let mut dev = VirtioBlk::new(mem.clone(), irq(), disk, "CBTEST");
        assert_eq!(dev.read(0x14, 4), 2048); // capacity, low half
        assert_ne!(dev.read(0x00, 4) & BLK_F_FLUSH, 0);
        setup_queue(&mut dev, 0, RING);
        dev.write(0x12, 1, 7);
        let mut drv = Driver::new(RING);
        let header = |kind: u32, sector: u64| {
            let mut h = [0u8; 16];
            h[0..4].copy_from_slice(&kind.to_le_bytes());
            h[8..16].copy_from_slice(&sector.to_le_bytes());
            h
        };
        let (hdr, data, status) = (BUF, BUF + 0x100, BUF + 0x2000);
        let pattern: Vec<u8> = (0..1024).map(|i| (i % 251) as u8).collect();
        mem.write(hdr, &header(BLK_T_OUT, 10));
        mem.write(data, &pattern);
        drv.post(
            &mem,
            &[(hdr, 16, false), (data, 1024, false), (status, 1, true)],
        );
        dev.write(0x10, 2, 0);
        dev.flush();
        assert_eq!(drv.used(&mem), Some((0, 1)));
        let mut s = [9u8];
        mem.read(status, &mut s);
        assert_eq!(s[0], BLK_S_OK);
        assert_eq!(dev.read(0x13, 1), 1); // ISR: queue interrupt, then cleared
        assert_eq!(dev.read(0x13, 1), 0);

        mem.write(data, &[0u8; 1024]);
        mem.write(hdr, &header(BLK_T_IN, 10));
        drv.post(
            &mem,
            &[(hdr, 16, false), (data, 1024, true), (status, 1, true)],
        );
        dev.write(0x10, 2, 0);
        dev.flush();
        assert_eq!(drv.used(&mem).unwrap().1, 1025);
        let mut back = vec![0u8; 1024];
        mem.read(data, &mut back);
        assert_eq!(back, pattern);

        mem.write(hdr, &header(BLK_T_IN, 2047));
        drv.post(
            &mem,
            &[(hdr, 16, false), (data, 1024, true), (status, 1, true)],
        );
        dev.write(0x10, 2, 0);
        dev.flush();
        drv.used(&mem).unwrap();
        mem.read(status, &mut s);
        assert_eq!(s[0], BLK_S_IOERR);

        mem.write(hdr, &header(BLK_T_GET_ID, 0));
        drv.post(
            &mem,
            &[(hdr, 16, false), (data, 20, true), (status, 1, true)],
        );
        dev.write(0x10, 2, 0);
        dev.flush();
        drv.used(&mem).unwrap();
        let mut id = [0u8; 6];
        mem.read(data, &mut id);
        assert_eq!(&id, b"CBTEST");

        dev.write(0x12, 1, 0); // reset
        assert_eq!(dev.read(0x08, 4), 0);
    }

    #[test]
    fn net_transmit_with_checksum_and_receive() {
        let mem = Arc::new(GuestMemory::new(4).unwrap());
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let mac = [0x52, 0x54, 0, 1, 2, 3];
        let mut dev = VirtioNet::new(
            mem.clone(),
            irq(),
            mac,
            true,
            Box::new(move |f: &[u8]| {
                let _ = tx.send(f.to_vec());
            }),
        );
        assert_eq!(dev.read(0x14, 4), u32::from_le_bytes([0x52, 0x54, 0, 1]));
        assert_eq!(dev.read(0x1A, 2), 1); // link up
        let (rx_ring, tx_ring) = (RING, RING + 0x10000);
        setup_queue(&mut dev, 0, rx_ring);
        setup_queue(&mut dev, 1, tx_ring);
        dev.write(0x12, 1, 7);

        // A UDP packet whose checksum the device must fill in.
        let src = std::net::Ipv4Addr::new(10, 0, 2, 15);
        let dst = std::net::Ipv4Addr::new(10, 0, 2, 2);
        let full = crate::net::udp(src, 1234, dst, 53, 1, b"hello");
        let mut ip = full.clone();
        let udp_sum = 20 + 6;
        // Seed with the pseudo-header sum, as a guest does for NEEDS_CSUM.
        let mut pseudo = Vec::new();
        pseudo.extend_from_slice(&src.octets());
        pseudo.extend_from_slice(&dst.octets());
        pseudo.extend_from_slice(&[0, 17]);
        pseudo.extend_from_slice(&((ip.len() - 20) as u16).to_be_bytes());
        let seed = !crate::net::finish(crate::net::sum16(&pseudo));
        ip[udp_sum..udp_sum + 2].copy_from_slice(&seed.to_be_bytes());
        let frame = crate::net::ethernet([0xFF; 6], mac, crate::net::ETH_IPV4, &ip);
        let mut hdr = [0u8; NET_HDR];
        hdr[0] = 1;
        hdr[6..8].copy_from_slice(&(14u16 + 20).to_le_bytes());
        hdr[8..10].copy_from_slice(&6u16.to_le_bytes());
        mem.write(BUF, &hdr);
        mem.write(BUF + 0x100, &frame);
        let mut txd = Driver::new(tx_ring);
        txd.post(
            &mem,
            &[
                (BUF, NET_HDR as u32, false),
                (BUF + 0x100, frame.len() as u32, false),
            ],
        );
        dev.write(0x10, 2, 1);
        let sent = rx.try_recv().unwrap();
        assert_eq!(&sent[14..], &full[..]);
        assert!(txd.used(&mem).is_some());

        // Receive: queued until the driver posts a buffer.
        let h = dev.handle();
        assert!(h.deliver(b"0123456789abcdefFRAME"));
        let mut rxd = Driver::new(rx_ring);
        rxd.post(&mem, &[(BUF + 0x1000, 2048, true)]);
        dev.write(0x10, 2, 0);
        let (_, len) = rxd.used(&mem).unwrap();
        assert_eq!(len as usize, NET_HDR + 21);
        let mut got = vec![0u8; 21];
        mem.read(BUF + 0x1000 + NET_HDR as u64, &mut got);
        assert_eq!(&got, b"0123456789abcdefFRAME");
    }
}
