//! virtio-fs: the [shared folders](crate::share) as a file system of the
//! guest. Linux has the driver; Windows gets it from the Guest Additions.

use super::queue::Queue;
use super::{Device, Interrupts, MmioDevice, Transport, resets};
use crate::devices::ioapic::ApicSink;
use crate::devices::pci::{BarSink, PciFunction, PciIrq};
use crate::memory::GuestMemory;
use crate::share::Server;
use cardbox_core::SharedFolder;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;

/// One for urgent requests, one for the others.
const QUEUES: usize = 2;
/// The name the guest mounts.
pub const TAG: &str = "cardbox";

/// PCI function of the file system: the modern interface only.
pub fn pci_function(
    mmio: BarSink,
    pin: PciIrq,
    sink: Option<ApicSink>,
) -> (PciFunction, Interrupts) {
    let mut f = PciFunction::new(0x1AF4, 0x105A, 1, 0x01_80_00, 0);
    f.set16(0x2C, 0x1AF4);
    f.set16(0x2E, 0x1100);
    f.set8(0x3D, 1); // INTA#
    let irq = super::add_interface(&mut f, QUEUES as u16, None, mmio, pin, sink);
    (f, irq)
}

/// The queue side; requests are served on a thread of the device, because
/// a disk of the host may take its time.
#[derive(Default)]
struct Front {
    /// Queues notified since they were last found empty.
    pending: bool,
    busy: bool,
    stop: bool,
}

impl Device for Front {
    fn features(&self) -> u64 {
        0
    }

    fn queues(&self) -> usize {
        QUEUES
    }

    fn config(&self) -> Vec<u8> {
        let mut c = TAG.as_bytes().to_vec();
        c.resize(36, 0);
        c.extend_from_slice(&(QUEUES as u32 - 1).to_le_bytes());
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

struct Shared {
    transport: Mutex<Transport<Front>>,
    /// Taken after `transport`, or alone.
    server: Mutex<Server>,
    notified: Condvar,
    /// A request ended.
    ended: Condvar,
}

impl Shared {
    fn transport(&self) -> MutexGuard<'_, Transport<Front>> {
        self.transport.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn server(&self) -> MutexGuard<'_, Server> {
        self.server.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait(&self, until: impl Fn(&Front) -> bool) -> MutexGuard<'_, Transport<Front>> {
        self.ended
            .wait_while(self.transport(), |t| !until(&t.dev))
            .unwrap_or_else(|e| e.into_inner())
    }

    fn run(&self) {
        let mut guard = self.transport();
        while !guard.dev.stop {
            if !guard.dev.pending {
                guard = self.notified.wait(guard).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            let t = &mut *guard;
            let next = (0..QUEUES).find_map(|q| Some((q, t.queues[q].pop(&t.mem)?)));
            let Some((q, chain)) = next else {
                t.dev.pending = false;
                self.ended.notify_all();
                continue;
            };
            t.dev.busy = true;
            let mem = t.mem.clone();
            drop(guard);
            let request = chain.readable(&mem);
            let answer = self.server().request(&request, chain.writable_len());
            let n = answer.map_or(0, |a| chain.write(&mem, &a));
            guard = self.transport();
            guard.dev.busy = false;
            guard.queues[q].push(&mem, chain.head, n as u32);
            guard.interrupt(q);
            self.ended.notify_all();
        }
    }
}

/// The file system device: its BAR4.
pub struct VirtioFs {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl VirtioFs {
    pub fn new(mem: Arc<GuestMemory>, irq: Interrupts, folders: Vec<SharedFolder>) -> Self {
        let shared = Arc::new(Shared {
            transport: Mutex::new(Transport::new(mem, irq, Front::default())),
            server: Mutex::new(Server::new(folders)),
            notified: Condvar::new(),
            ended: Condvar::new(),
        });
        let run = shared.clone();
        let thread = std::thread::Builder::new()
            .name("cardbox-virtio-fs".into())
            .spawn(move || run.run())
            .expect("cannot start the thread of the shared folders");
        VirtioFs {
            shared,
            thread: Some(thread),
        }
    }

    fn drain(&self) -> MutexGuard<'_, Transport<Front>> {
        self.shared.wait(|d| !d.pending && !d.busy)
    }
}

impl Drop for VirtioFs {
    fn drop(&mut self) {
        self.shared.transport().dev.stop = true;
        self.shared.notified.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl MmioDevice for VirtioFs {
    fn save(&mut self, w: &mut crate::state::StateWriter) {
        let t = self.drain();
        t.save(w);
        self.shared.server().save(w);
    }

    fn load(&mut self, r: &mut crate::state::StateReader) -> crate::Result<()> {
        let mut t = self.drain();
        t.load(r)?;
        self.shared.server().load(r)
    }

    fn mmio_read(&mut self, offset: u64, data: &mut [u8]) {
        self.shared.transport().mmio_read(offset, data)
    }

    fn mmio_write(&mut self, offset: u64, data: &[u8]) {
        let mut t = self.shared.transport();
        if resets(offset, data) {
            // Over when the status reads 0: wait for the request that is
            // using guest memory.
            t.dev.pending = false;
            drop(t);
            t = self.shared.wait(|d| !d.busy);
            self.shared.server().reset();
        }
        t.mmio_write(offset, data);
        if t.dev.pending {
            self.shared.notified.notify_all();
        }
    }
}
