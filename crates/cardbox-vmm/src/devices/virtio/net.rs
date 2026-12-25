//! virtio-net: a network card.

use super::queue::Queue;
use super::{Device, F_VERSION_1, Interrupts, MmioDevice, STATUS_DRIVER_OK, Transport};
use crate::devices::PortDevice;
use crate::devices::ioapic::ApicSink;
use crate::devices::pci::{PciFunction, PciIrq};
use crate::memory::GuestMemory;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak};

/// Frames queued for the guest while it has no receive buffers.
const RX_QUEUE_MAX: usize = 512;

/// PCI function of a virtio network card.
pub fn pci_function(
    bars: super::Bars,
    pin: PciIrq,
    sink: Option<ApicSink>,
) -> (PciFunction, Interrupts) {
    super::pci_function(0x1000, 0x02_00_00, 1, 2, bars, pin, sink)
}

const NET_F_CSUM: u64 = 1 << 0;
const NET_F_MAC: u64 = 1 << 5;
const NET_F_STATUS: u64 = 1 << 16;
/// Legacy virtio_net_hdr without mergeable buffers; the modern one always
/// has the number of buffers at the end.
pub(super) const NET_HDR: usize = 10;
pub(super) const NET_HDR_MODERN: usize = 12;

pub type FrameSink = Box<dyn FnMut(&[u8]) + Send>;

struct Net {
    mac: [u8; 6],
    link: bool,
    sink: FrameSink,
    rx_queue: VecDeque<Vec<u8>>,
    header: usize,
}

impl Net {
    /// Puts `frame` in the next receive buffer; false if there is none.
    fn receive(&mut self, frame: &[u8], queues: &mut [Queue], mem: &GuestMemory) -> bool {
        let Some(chain) = queues[0].pop(mem) else {
            return false;
        };
        let mut data = vec![0u8; self.header];
        if self.header == NET_HDR_MODERN {
            data[NET_HDR] = 1; // buffers used
        }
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
    fn features(&self) -> u64 {
        NET_F_CSUM | NET_F_MAC | NET_F_STATUS
    }

    fn queues(&self) -> usize {
        2
    }

    fn set_features(&mut self, features: u64) {
        self.header = if features & F_VERSION_1 != 0 {
            NET_HDR_MODERN
        } else {
            NET_HDR
        };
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
                    if pkt.len() <= self.header || !self.link {
                        continue;
                    }
                    let hdr: Vec<u8> = pkt.drain(..self.header).collect();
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
    }
}

/// A virtio network card; its I/O BAR is a [`PortDevice`], which also saves
/// its state, the other one a [`MmioDevice`].
#[derive(Clone)]
pub struct VirtioNet(Arc<Mutex<Transport<Net>>>);

/// Hands received frames to a [`VirtioNet`] from another thread.
pub struct VirtioNetHandle(Weak<Mutex<Transport<Net>>>);

impl VirtioNet {
    pub fn new(
        mem: Arc<GuestMemory>,
        irq: Interrupts,
        mac: [u8; 6],
        link: bool,
        sink: FrameSink,
    ) -> Self {
        let net = Net {
            mac,
            link,
            sink,
            rx_queue: VecDeque::new(),
            header: NET_HDR,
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

impl MmioDevice for VirtioNet {
    fn mmio_read(&mut self, offset: u64, data: &mut [u8]) {
        self.0.lock().unwrap().mmio_read(offset, data)
    }

    fn mmio_write(&mut self, offset: u64, data: &[u8]) {
        self.0.lock().unwrap().mmio_write(offset, data)
    }
}
