//! virtio-console with several ports ("virtio-serial"): named byte
//! channels between programs in the guest and the host. One is for the
//! [guest agent](crate::agent), the other tells the time after a pause:
//! systems read the hardware clock only when they start.

use super::queue::Queue;
use super::{Device, Interrupts, MmioDevice, STATUS_DRIVER_OK, Transport};
use crate::agent::{Agent, AgentLink, PORT_NAME};
use crate::devices::PortDevice;
use crate::devices::cmos;
use crate::devices::ioapic::ApicSink;
use crate::devices::pci::{PciFunction, PciIrq};
use crate::memory::GuestMemory;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

/// Ports the device could have; the others are free for later uses.
const PORTS: usize = 4;
/// Port 0 is by tradition a console: the first channel is port 1.
const AGENT: u32 = 1;
const TIME: u32 = 2;
/// The Guest Additions open it, and set the clock by what comes: a line
/// with the milliseconds since 1970 that the hardware clock shows, and
/// whether they are in `utc` or in `local` time.
pub const TIME_PORT_NAME: &str = "org.cardbox.time";
/// Two queues per port, and two for the control messages.
const QUEUES: usize = 2 * PORTS + 2;
/// Queues are named from the side of the guest: it receives and transmits.
const CONTROL_RX: usize = 2;
const CONTROL_TX: usize = 3;
const AGENT_RX: usize = 4;
const AGENT_TX: usize = 5;
const TIME_RX: usize = 6;

const F_MULTIPORT: u64 = 1 << 1;

const DEVICE_READY: u16 = 0;
const PORT_ADD: u16 = 1;
const PORT_READY: u16 = 3;
const PORT_OPEN: u16 = 6;
const PORT_NAMED: u16 = 7;

/// Beyond this, what is written for a guest that does not read is lost.
const TO_GUEST_MAX: usize = 48 << 20;
const CONTROL_MAX: usize = 64;

/// PCI function of the serial ports.
pub fn pci_function(
    bars: super::Bars,
    pin: PciIrq,
    sink: Option<ApicSink>,
) -> (PciFunction, Interrupts) {
    super::pci_function(0x1003, 0x07_80_00, 3, QUEUES as u16, bars, pin, sink)
}

struct Console {
    agent: Agent,
    /// The guest has the port of the agent open.
    open: bool,
    to_guest: VecDeque<u8>,
    /// The hardware clock shows the local time.
    local: bool,
    /// The guest has the port of the time open.
    time_open: bool,
    /// The guest is to be told the time, as soon as it has room for it.
    time_due: bool,
    /// Control messages for the guest.
    control: VecDeque<Vec<u8>>,
    /// Queues used apart from the one notified.
    used: Vec<usize>,
}

impl Console {
    fn tell(&mut self, port: u32, event: u16, value: u16, name: &str) {
        let mut m = port.to_le_bytes().to_vec();
        m.extend_from_slice(&event.to_le_bytes());
        m.extend_from_slice(&value.to_le_bytes());
        m.extend_from_slice(name.as_bytes());
        if self.control.len() < CONTROL_MAX {
            self.control.push_back(m);
        }
    }

    fn control(&mut self, m: &[u8]) {
        let Some(m) = m.first_chunk::<8>() else {
            return;
        };
        let port = u32::from_le_bytes(m[0..4].try_into().unwrap());
        let event = u16::from_le_bytes([m[4], m[5]]);
        let value = u16::from_le_bytes([m[6], m[7]]);
        match event {
            DEVICE_READY if value == 1 => {
                self.tell(AGENT, PORT_ADD, 1, "");
                self.tell(TIME, PORT_ADD, 1, "");
            }
            PORT_READY if value == 1 && (port == AGENT || port == TIME) => {
                let name = if port == AGENT {
                    PORT_NAME
                } else {
                    TIME_PORT_NAME
                };
                self.tell(port, PORT_NAMED, 1, name);
                self.tell(port, PORT_OPEN, 1, "");
            }
            PORT_OPEN if port == TIME => {
                self.time_open = value == 1;
                self.time_due = self.time_open;
            }
            PORT_OPEN if port == AGENT => {
                self.open = value == 1;
                log::debug!("guest agent: port open {}", self.open);
                self.to_guest.clear();
                self.talk(|agent, out| agent.opened(value == 1, out));
            }
            _ => {}
        }
    }

    /// Lets the agent side write to the guest.
    fn talk(&mut self, f: impl FnOnce(&mut Agent, &mut Vec<u8>)) {
        let mut out = Vec::new();
        f(&mut self.agent, &mut out);
        if self.open && self.to_guest.len() + out.len() <= TO_GUEST_MAX {
            self.to_guest.extend(out);
        }
    }

    /// Moves what waits for the guest into its buffers.
    fn flush(&mut self, queues: &mut [Queue], mem: &GuestMemory) {
        let mut any = false;
        while let Some(m) = self.control.front() {
            let Some(chain) = queues[CONTROL_RX].pop(mem) else {
                break;
            };
            let n = chain.write(mem, m);
            queues[CONTROL_RX].push(mem, chain.head, n as u32);
            self.control.pop_front();
            any = true;
        }
        if any {
            self.used.push(CONTROL_RX);
        }
        any = false;
        loop {
            // Empty what is waiting into the guest's receive buffers.
            while !self.to_guest.is_empty() {
                let Some(chain) = queues[AGENT_RX].pop(mem) else {
                    break;
                };
                let n = chain.writable_len().min(self.to_guest.len());
                let data: Vec<u8> = self.to_guest.drain(..n).collect();
                chain.write(mem, &data);
                queues[AGENT_RX].push(mem, chain.head, n as u32);
                any = true;
            }
            // Top up with more of a file on its way to the guest, as there is
            // room; a file too big to buffer at once streams across flushes.
            let room = TO_GUEST_MAX.saturating_sub(self.to_guest.len());
            if !self.open || room == 0 {
                break;
            }
            let mut more = Vec::new();
            self.agent.stream(room.min(4 << 20), &mut more);
            if more.is_empty() {
                break;
            }
            self.to_guest.extend(more);
        }
        if any {
            self.used.push(AGENT_RX);
        }
        // The time of when it is read, not of when it was asked for.
        if self.time_due
            && let Some(chain) = queues[TIME_RX].pop(mem)
        {
            let zone = if self.local { "local" } else { "utc" };
            let line = format!("{} {zone}\n", cmos::shown(self.local));
            let n = chain.write(mem, line.as_bytes());
            queues[TIME_RX].push(mem, chain.head, n as u32);
            self.used.push(TIME_RX);
            self.time_due = false;
        }
    }
}

impl Device for Console {
    fn features(&self) -> u64 {
        F_MULTIPORT
    }

    fn queues(&self) -> usize {
        QUEUES
    }

    fn config(&self) -> Vec<u8> {
        let mut c = vec![0; 4]; // columns and rows: no console
        c.extend_from_slice(&(PORTS as u32).to_le_bytes());
        c
    }

    fn notify(&mut self, q: usize, queues: &mut [Queue], mem: &GuestMemory) -> bool {
        let mut any = false;
        // Buffers to fill come through the flush.
        if q % 2 == 1 {
            while let Some(chain) = queues[q].pop(mem) {
                let data = chain.readable(mem);
                queues[q].push(mem, chain.head, 0);
                any = true;
                match q {
                    CONTROL_TX => self.control(&data),
                    AGENT_TX => self.talk(|agent, out| agent.receive(&data, out)),
                    _ => {}
                }
            }
        }
        self.flush(queues, mem);
        any
    }

    fn also_used(&mut self) -> Option<usize> {
        self.used.pop()
    }

    fn reset(&mut self) {
        self.open = false;
        self.time_open = false;
        self.time_due = false;
        self.to_guest.clear();
        self.control.clear();
        self.used.clear();
        self.agent.opened(false, &mut Vec::new());
    }
}

/// The serial ports of a machine; its I/O BAR is a [`PortDevice`], which
/// also saves its state, the other one a [`MmioDevice`].
#[derive(Clone)]
pub struct VirtioConsole(Arc<Mutex<Transport<Console>>>);

/// Reaches the guest agent from another thread.
#[derive(Clone)]
pub struct AgentHandle {
    port: Weak<Mutex<Transport<Console>>>,
    /// While the machine is paused its devices do not change.
    paused: Arc<AtomicBool>,
}

impl VirtioConsole {
    pub fn new(mem: Arc<GuestMemory>, irq: Interrupts, link: Arc<AgentLink>) -> Self {
        let console = Console {
            agent: Agent::new(link),
            open: false,
            to_guest: VecDeque::new(),
            local: false,
            time_open: false,
            time_due: false,
            control: VecDeque::new(),
            used: Vec::new(),
        };
        VirtioConsole(Arc::new(Mutex::new(Transport::new(mem, irq, console))))
    }

    pub fn agent(&self, paused: Arc<AtomicBool>) -> AgentHandle {
        AgentHandle {
            port: Arc::downgrade(&self.0),
            paused,
        }
    }
}

impl AgentHandle {
    /// Passes on to the guest what changed in the [`AgentLink`].
    pub fn sync(&self) {
        self.with(|dev| dev.talk(|agent, out| agent.sync(out)));
    }

    /// The hardware clock of the machine shows the local time, not UTC.
    pub fn set_local(&self, local: bool) {
        if let Some(t) = self.port.upgrade() {
            t.lock().unwrap().dev.local = local;
        }
    }

    /// Tells the guest the time.
    pub fn tell_time(&self) {
        self.with(|dev| dev.time_due = dev.time_open);
    }

    fn with(&self, f: impl FnOnce(&mut Console)) {
        let Some(t) = self.port.upgrade() else {
            return;
        };
        let mut t = t.lock().unwrap();
        if self.paused.load(Ordering::SeqCst) || t.status & STATUS_DRIVER_OK == 0 {
            return;
        }
        let t = &mut *t;
        f(&mut t.dev);
        t.dev.flush(&mut t.queues, &t.mem);
        t.interrupt_others();
    }
}

impl PortDevice for VirtioConsole {
    fn save(&mut self, w: &mut crate::state::StateWriter) {
        let t = self.0.lock().unwrap();
        t.save(w);
        crate::save_fields!(w, t.dev; open, to_guest, control);
        t.dev.agent.save(w);
        crate::save_fields!(w, t.dev; time_open);
    }

    fn load(&mut self, r: &mut crate::state::StateReader) -> crate::Result<()> {
        let mut t = self.0.lock().unwrap();
        t.load(r)?;
        crate::load_fields!(r, t.dev; open, to_guest, control);
        t.dev.agent.load(r)?;
        // States of CardBox up to 0.1.0 end here.
        if !r.is_empty() {
            crate::load_fields!(r, t.dev; time_open);
        }
        Ok(())
    }

    /// The clock of the guest stood still.
    fn paused_for(&mut self, _time: Duration) {
        let mut t = self.0.lock().unwrap();
        if t.status & STATUS_DRIVER_OK != 0 {
            let t = &mut *t;
            t.dev.time_due = t.dev.time_open;
            t.dev.flush(&mut t.queues, &t.mem);
            t.interrupt_others();
        }
    }

    fn read(&mut self, offset: u16, size: u8) -> u32 {
        self.0.lock().unwrap().read(offset, size)
    }

    fn write(&mut self, offset: u16, _size: u8, value: u32) {
        self.0.lock().unwrap().write(offset, value)
    }
}

impl MmioDevice for VirtioConsole {
    fn mmio_read(&mut self, offset: u64, data: &mut [u8]) {
        self.0.lock().unwrap().mmio_read(offset, data)
    }

    fn mmio_write(&mut self, offset: u64, data: &[u8]) {
        self.0.lock().unwrap().mmio_write(offset, data)
    }
}
