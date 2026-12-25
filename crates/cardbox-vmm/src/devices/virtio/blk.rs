//! virtio-blk: a disk.

use super::queue::{Chain, LEGACY_QUEUE_SIZE, Queue};
use super::{Device, Interrupts, MmioDevice, Transport, resets};
use crate::devices::PortDevice;
use crate::devices::ioapic::ApicSink;
use crate::devices::pci::{PciFunction, PciIrq};
use crate::memory::GuestMemory;
use cardbox_core::disk::{BlockDevice, SECTOR_SIZE};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;

/// PCI function of a virtio disk.
pub fn pci_function(
    bars: super::Bars,
    pin: PciIrq,
    sink: Option<ApicSink>,
) -> (PciFunction, Interrupts) {
    super::pci_function(0x1001, 0x01_00_00, 2, 1, bars, pin, sink)
}

const BLK_F_SEG_MAX: u64 = 1 << 2;
pub(super) const BLK_F_FLUSH: u64 = 1 << 9;
pub(super) const BLK_T_IN: u32 = 0;
pub(super) const BLK_T_OUT: u32 = 1;
const BLK_T_FLUSH: u32 = 4;
pub(super) const BLK_T_GET_ID: u32 = 8;
pub(super) const BLK_S_OK: u8 = 0;
pub(super) const BLK_S_IOERR: u8 = 1;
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
    fn features(&self) -> u64 {
        BLK_F_SEG_MAX | BLK_F_FLUSH
    }

    fn queues(&self) -> usize {
        1
    }

    fn config(&self) -> Vec<u8> {
        let mut c = Vec::with_capacity(24);
        c.extend_from_slice(&self.sectors.to_le_bytes());
        c.extend_from_slice(&0u32.to_le_bytes()); // size_max
        c.extend_from_slice(&(LEGACY_QUEUE_SIZE as u32 - 2).to_le_bytes()); // seg_max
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

    /// A write to the registers. A reset is over when the status reads 0:
    /// it waits for the request that is using guest memory.
    fn write(&self, reset: bool, write: impl FnOnce(&mut Transport<Blk>)) {
        let mut t = self.transport();
        if reset {
            t.dev.pending = false;
            drop(t);
            t = self.wait(|d| !d.busy);
        }
        write(&mut t);
        if t.dev.pending {
            self.notified.notify_all();
        }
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

/// A virtio disk; its I/O BAR is a [`PortDevice`], which also saves its
/// state.
pub struct VirtioBlk {
    shared: Arc<BlkShared>,
    thread: Option<JoinHandle<()>>,
}

/// The memory BAR of a [`VirtioBlk`].
pub struct VirtioBlkMmio(Arc<BlkShared>);

impl VirtioBlk {
    pub fn new(
        mem: Arc<GuestMemory>,
        irq: Interrupts,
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

    pub fn mmio(&self) -> VirtioBlkMmio {
        VirtioBlkMmio(self.shared.clone())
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
        let reset = offset == 0x12 && value as u8 == 0;
        self.shared.write(reset, |t| t.write(offset, value));
    }
}

impl MmioDevice for VirtioBlkMmio {
    fn mmio_read(&mut self, offset: u64, data: &mut [u8]) {
        self.0.transport().mmio_read(offset, data)
    }

    fn mmio_write(&mut self, offset: u64, data: &[u8]) {
        let reset = resets(offset, data);
        self.0.write(reset, |t| t.mmio_write(offset, data));
    }
}
