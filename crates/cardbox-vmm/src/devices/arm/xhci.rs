//! USB 3 host controller (xHCI 1.0), the one that UEFI, Linux and Windows
//! drive on ARM. It has one interrupter, which sends an MSI-X message.
//!
//! Devices are those of `devices/usb`: they see single transactions. All
//! the work is done when the guest rings a doorbell, or when a device has
//! new input ([`XhciHandle::poll`]).

use crate::devices::MmioDevice;
use crate::devices::ioapic::{ApicMessage, ApicSink};
use crate::devices::pci::{BarSink, PciFunction};
use crate::devices::usb::{PID_IN, PID_OUT, PID_SETUP, UsbDevice, UsbResult};
use crate::memory::GuestMemory;
use std::sync::atomic::{AtomicU32, Ordering, fence};
use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

pub const MMIO_SIZE: u32 = 0x4000;
const OPERATIONAL: u64 = 0x40;
const PORTS: u64 = 0x440;
const EXTENDED: u64 = 0x500;
const RUNTIME: u64 = 0x1000;
const DOORBELLS: u64 = 0x2000;
const MSIX_TABLE: u64 = 0x3000;
const MSIX_PENDING: u64 = 0x3800;

const MAX_SLOTS: usize = 16;
/// Ports 1 to 4 are USB 2, where the devices are; 5 to 8 are USB 3, empty.
const USB2_PORTS: usize = 4;
const ALL_PORTS: usize = 8;

/// How a device is connected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speed {
    Full = 1,
    High = 3,
}

// USBCMD
const RUN: u32 = 1;
const RESET: u32 = 1 << 1;
const INTERRUPTS: u32 = 1 << 2;
// USBSTS
const HALTED: u32 = 1;
const EVENT: u32 = 1 << 3;
const PORT_CHANGE: u32 = 1 << 4;
// PORTSC
const CONNECTED: u32 = 1;
const ENABLED: u32 = 1 << 1;
const PORT_RESET: u32 = 1 << 4;
const LINK: u32 = 0xF << 5;
const LINK_SUSPENDED: u32 = 3 << 5;
const LINK_DETECT: u32 = 5 << 5;
const LINK_POLLING: u32 = 7 << 5;
const LINK_RESUME: u32 = 15 << 5;
const POWER: u32 = 1 << 9;
const LINK_WRITE: u32 = 1 << 16;
const CONNECT_CHANGE: u32 = 1 << 17;
const RESET_CHANGE: u32 = 1 << 21;
const LINK_CHANGE: u32 = 1 << 22;
const CHANGES: u32 = 0x7F << 17;
const WAKE_BITS: u32 = 7 << 25;

// Completion codes.
const SUCCESS: u32 = 1;
const TRB_ERROR: u32 = 5;
const STALL: u32 = 6;
const NO_SLOTS: u32 = 9;
const SLOT_DISABLED: u32 = 11;
const ENDPOINT_DISABLED: u32 = 12;
const SHORT_PACKET: u32 = 13;
const CONTEXT_STATE: u32 = 19;
const STOPPED: u32 = 26;

// TRB types.
const NORMAL: u32 = 1;
const SETUP: u32 = 2;
const DATA: u32 = 3;
const STATUS: u32 = 4;
const LINK_TRB: u32 = 6;
const EVENT_DATA: u32 = 7;
const NO_OP: u32 = 8;
const TRANSFER_EVENT: u32 = 32;
const COMMAND_EVENT: u32 = 33;
const PORT_EVENT: u32 = 34;

// TRB flags.
const CYCLE: u32 = 1;
const TOGGLE: u32 = 1 << 1;
const ON_SHORT: u32 = 1 << 2;
const CHAIN: u32 = 1 << 4;
const ON_COMPLETION: u32 = 1 << 5;
const IMMEDIATE: u32 = 1 << 6;

// Endpoint states.
const RUNNING: u32 = 1;
const EP_HALTED: u32 = 2;
const EP_STOPPED: u32 = 3;

/// TRBs handled for one doorbell: a ring that links to itself must not hold
/// the processor for ever.
const MAX_TRBS: usize = 4096;
/// The longest transfer a TRB can ask for.
const MAX_LENGTH: usize = 1 << 17;

#[derive(Clone, Copy, Debug)]
struct Trb {
    at: u64,
    parameter: u64,
    status: u32,
    control: u32,
}

impl Trb {
    fn kind(&self) -> u32 {
        self.control >> 10 & 0x3F
    }

    fn has(&self, flag: u32) -> bool {
        self.control & flag != 0
    }

    fn length(&self) -> usize {
        (self.status as usize & 0x1_FFFF).min(MAX_LENGTH)
    }
}

/// Where the controller reads the next TRB.
#[derive(Clone, Copy, Default)]
struct Ring {
    at: u64,
    cycle: bool,
}

impl Ring {
    fn new(pointer: u64) -> Self {
        Ring {
            at: pointer & !0xF,
            cycle: pointer & 1 != 0,
        }
    }

    fn pointer(&self) -> u64 {
        self.at | self.cycle as u64
    }

    /// The next TRB, through links, without consuming it.
    fn peek(&mut self, mem: &GuestMemory) -> Option<Trb> {
        for _ in 0..16 {
            let control = read32(mem, self.at + 12);
            if (control & CYCLE != 0) != self.cycle {
                return None;
            }
            // The guest writes the cycle bit last.
            fence(Ordering::Acquire);
            let trb = Trb {
                at: self.at,
                parameter: read64(mem, self.at),
                status: read32(mem, self.at + 8),
                control,
            };
            if trb.kind() != LINK_TRB {
                return Some(trb);
            }
            self.at = trb.parameter & !0xF;
            self.cycle ^= trb.has(TOGGLE);
        }
        None
    }
}

#[derive(Clone, Copy, Default)]
struct Endpoint {
    state: u32,
    max_packet: usize,
    ring: Ring,
    /// Bytes of the current TRB already moved.
    moved: usize,
    /// Bytes moved since the last Event Data TRB.
    total: u32,
    /// The device ended the transfer early: skip to its last TRB.
    short: bool,
}

#[derive(Default)]
struct Slot {
    enabled: bool,
    /// Index of its port.
    port: Option<usize>,
    /// By device context index; 0 is not used.
    endpoints: [Endpoint; 32],
}

struct Port {
    status: u32,
    device: Option<Box<dyn UsbDevice>>,
    speed: Speed,
}

#[derive(Default)]
struct EventRing {
    /// Of the segment table.
    size: u32,
    table: u64,
    start: u64,
    entries: u32,
    next: u32,
    cycle: bool,
    /// The guest's pointer, with the "handler busy" flag.
    dequeue: u64,
}

const HANDLER_BUSY: u64 = 1 << 3;

struct Xhci {
    mem: Arc<GuestMemory>,
    sink: ApicSink,
    msix_control: Arc<AtomicU32>,
    /// Address (two words), data, mask.
    msix: [u32; 4],
    msix_pending: bool,
    command: u32,
    status: u32,
    notifications: u32,
    contexts: u64,
    configured: u32,
    commands: Ring,
    /// The low half of the command ring pointer, until the high one comes.
    commands_low: u32,
    iman: u32,
    imod: u32,
    events: EventRing,
    ports: Vec<Port>,
    slots: Vec<Slot>,
    start: Instant,
}

fn read32(mem: &GuestMemory, at: u64) -> u32 {
    let mut b = [0; 4];
    mem.read(at, &mut b);
    u32::from_le_bytes(b)
}

fn read64(mem: &GuestMemory, at: u64) -> u64 {
    let mut b = [0; 8];
    mem.read(at, &mut b);
    u64::from_le_bytes(b)
}

fn write32(mem: &GuestMemory, at: u64, v: u32) {
    mem.write(at, &v.to_le_bytes());
}

fn set_low(v: &mut u64, low: u32) {
    *v = *v & !0xFFFF_FFFF | low as u64;
}

fn set_high(v: &mut u64, high: u32) {
    *v = *v & 0xFFFF_FFFF | (high as u64) << 32;
}

impl Xhci {
    fn reset(&mut self) {
        self.command = 0;
        self.status = HALTED;
        self.notifications = 0;
        self.contexts = 0;
        self.configured = 0;
        self.commands = Ring::default();
        self.iman = 0;
        self.imod = 4000;
        self.events = EventRing {
            cycle: true,
            ..Default::default()
        };
        self.slots = (0..=MAX_SLOTS).map(|_| Slot::default()).collect();
        for port in &mut self.ports {
            // An empty port waits for a device; Windows resets the controller
            // forever if its link looks active.
            port.status = POWER | LINK_DETECT;
            if let Some(device) = &mut port.device {
                device.reset();
                port.status = POWER | CONNECTED | CONNECT_CHANGE | LINK_POLLING;
                port.status |= (port.speed as u32) << 10;
            }
        }
    }

    // ---- events ----

    fn interrupt(&mut self) {
        self.status |= EVENT;
        if self.iman & 2 == 0 || self.command & INTERRUPTS == 0 {
            self.iman |= 1;
            return;
        }
        let control = self.msix_control.load(Ordering::Relaxed);
        if control & 0x8000 == 0 {
            self.iman |= 1;
        } else if control & 0x4000 != 0 || self.msix[3] & 1 != 0 {
            self.msix_pending = true;
        } else {
            self.msix_pending = false;
            let data = self.msix[2];
            self.sink.deliver(ApicMessage {
                vector: data as u8,
                delivery_mode: (data >> 8) as u8 & 7,
                destination: 0,
                logical: false,
                level_triggered: false,
            });
        }
    }

    fn event(&mut self, parameter: u64, status: u32, control: u32) {
        let e = &mut self.events;
        if self.command & RUN == 0 || e.entries == 0 {
            return;
        }
        let at = e.start + 16 * e.next as u64;
        let after = (e.next + 1) % e.entries;
        if e.dequeue & !0xF == e.start + 16 * after as u64 {
            log::warn!("xhci: the event ring is full");
            return;
        }
        self.mem.write(at, &parameter.to_le_bytes());
        write32(&self.mem, at + 8, status);
        fence(Ordering::Release);
        write32(&self.mem, at + 12, control | e.cycle as u32);
        e.cycle ^= after == 0;
        e.next = after;
        // While the guest is still handling events it will find this too.
        if e.dequeue & HANDLER_BUSY == 0 {
            e.dequeue |= HANDLER_BUSY;
            self.interrupt();
        }
    }

    fn port_event(&mut self, port: usize) {
        self.status |= PORT_CHANGE;
        self.event((port as u64 + 1) << 24, SUCCESS << 24, PORT_EVENT << 10);
    }

    fn transfer_event(
        &mut self,
        slot: usize,
        ep: usize,
        pointer: u64,
        code: u32,
        flags: u32,
        length: u32,
    ) {
        let control = (slot as u32) << 24 | (ep as u32) << 16 | TRANSFER_EVENT << 10 | flags;
        self.event(pointer, code << 24 | length & 0xFF_FFFF, control);
    }

    // ---- contexts ----

    fn context(&self, slot: usize) -> u64 {
        read64(&self.mem, self.contexts + 8 * slot as u64) & !0x3F
    }

    fn set_slot_state(&self, slot: usize, state: u32) {
        let at = self.context(slot) + 12;
        let old = read32(&self.mem, at);
        write32(&self.mem, at, old & 0x07FF_FFFF | state << 27);
    }

    /// Writes the state and the ring of an endpoint where the guest sees them.
    fn show_endpoint(&self, slot: usize, ep: usize) {
        let at = self.context(slot) + 32 * ep as u64;
        let e = &self.slots[slot].endpoints[ep];
        write32(&self.mem, at, read32(&self.mem, at) & !7 | e.state);
        self.mem.write(at + 8, &e.ring.pointer().to_le_bytes());
    }

    /// Takes an endpoint from an input context.
    fn load_endpoint(&mut self, slot: usize, ep: usize, input: u64) {
        let from = input + 32 * (ep as u64 + 1);
        let mut context = [0; 32];
        self.mem.read(from, &mut context);
        self.mem
            .write(self.context(slot) + 32 * ep as u64, &context);
        self.slots[slot].endpoints[ep] = Endpoint {
            state: RUNNING,
            max_packet: (read32(&self.mem, from + 4) >> 16) as usize,
            ring: Ring::new(read64(&self.mem, from + 8)),
            ..Default::default()
        };
        self.show_endpoint(slot, ep);
    }

    // ---- commands ----

    fn run_commands(&mut self) {
        for _ in 0..MAX_TRBS {
            if self.command & RUN == 0 {
                return;
            }
            let Some(trb) = self.commands.peek(&self.mem) else {
                return;
            };
            self.commands.at += 16;
            let mut slot = (trb.control >> 24) as usize;
            let code = self.run_command(&trb, &mut slot);
            log::trace!("xhci: command {} slot {slot}: {code}", trb.kind());
            let control = (slot as u32) << 24 | COMMAND_EVENT << 10;
            self.event(trb.at, code << 24, control);
        }
    }

    fn run_command(&mut self, trb: &Trb, slot: &mut usize) -> u32 {
        const ENABLE_SLOT: u32 = 9;
        const NO_OP_COMMAND: u32 = 23;
        match trb.kind() {
            NO_OP_COMMAND => return SUCCESS,
            ENABLE_SLOT => {
                let free = (1..=MAX_SLOTS).find(|&n| !self.slots[n].enabled);
                let Some(free) = free else {
                    return NO_SLOTS;
                };
                self.slots[free] = Slot {
                    enabled: true,
                    ..Default::default()
                };
                *slot = free;
                return SUCCESS;
            }
            10..=17 => {}
            _ => return TRB_ERROR,
        }
        let n = *slot;
        if !self.slots.get(n).is_some_and(|s| s.enabled) {
            return SLOT_DISABLED;
        }
        let input = trb.parameter & !0xF;
        let ep = (trb.control >> 16 & 0x1F) as usize;
        match trb.kind() {
            10 => {
                self.set_slot_state(n, 0);
                self.slots[n] = Slot::default();
                SUCCESS
            }
            11 => self.address_device(n, input, trb.control & 1 << 9 != 0),
            12 => self.configure(n, input, trb.control & 1 << 9 != 0),
            13 => {
                // Evaluate context: only the packet size of endpoint 0.
                if read32(&self.mem, input + 4) & 2 != 0 {
                    let word = read32(&self.mem, input + 64 + 4);
                    write32(&self.mem, self.context(n) + 32 + 4, word);
                    self.slots[n].endpoints[1].max_packet = (word >> 16) as usize;
                }
                SUCCESS
            }
            17 => {
                // Reset device: only endpoint 0 stays.
                for ep in 2..32 {
                    self.disable_endpoint(n, ep);
                }
                self.set_slot_state(n, 1);
                SUCCESS
            }
            _ if ep == 0 || self.slots[n].endpoints[ep].state == 0 => ENDPOINT_DISABLED,
            kind => self.endpoint_command(kind, n, ep, trb.parameter),
        }
    }

    fn endpoint_command(&mut self, kind: u32, slot: usize, ep: usize, parameter: u64) -> u32 {
        let mut e = self.slots[slot].endpoints[ep];
        match (kind, e.state) {
            // Reset.
            (14, EP_HALTED) => {
                e.state = EP_STOPPED;
                (e.moved, e.total, e.short) = (0, 0, false);
            }
            // Stop: the transfer that waits for the device ends here.
            (15, RUNNING) => {
                e.state = EP_STOPPED;
                if let Some(trb) = e.ring.peek(&self.mem) {
                    let left = trb.length().saturating_sub(e.moved) as u32;
                    self.transfer_event(slot, ep, trb.at, STOPPED, 0, left);
                }
            }
            // Set the dequeue pointer.
            (16, EP_STOPPED | 4) => {
                e.state = EP_STOPPED;
                e.ring = Ring::new(parameter);
                (e.moved, e.total, e.short) = (0, 0, false);
            }
            _ => return CONTEXT_STATE,
        }
        self.slots[slot].endpoints[ep] = e;
        self.show_endpoint(slot, ep);
        SUCCESS
    }

    fn address_device(&mut self, slot: usize, input: u64, only_default: bool) -> u32 {
        let port = (read32(&self.mem, input + 32 + 4) >> 16 & 0xFF) as usize;
        let connected = port
            .checked_sub(1)
            .filter(|&p| self.ports.get(p).is_some_and(|p| p.device.is_some()));
        if connected.is_none() {
            return TRB_ERROR;
        }
        let mut context = [0; 32];
        self.mem.read(input + 32, &mut context);
        self.mem.write(self.context(slot), &context);
        self.slots[slot].port = connected;
        self.load_endpoint(slot, 1, input);
        let at = self.context(slot) + 12;
        let (state, address) = if only_default {
            (1, 0)
        } else {
            (2, slot as u32)
        };
        write32(&self.mem, at, state << 27 | address);
        SUCCESS
    }

    fn disable_endpoint(&mut self, slot: usize, ep: usize) {
        if self.slots[slot].endpoints[ep].state != 0 {
            self.slots[slot].endpoints[ep] = Endpoint::default();
            let at = self.context(slot) + 32 * ep as u64;
            write32(&self.mem, at, read32(&self.mem, at) & !7);
        }
    }

    fn configure(&mut self, slot: usize, input: u64, deconfigure: bool) -> u32 {
        if deconfigure {
            (2..32).for_each(|ep| self.disable_endpoint(slot, ep));
            self.set_slot_state(slot, 2);
            return SUCCESS;
        }
        let (drop, add) = (read32(&self.mem, input), read32(&self.mem, input + 4));
        for ep in 2..32 {
            if drop & 1 << ep != 0 {
                self.disable_endpoint(slot, ep);
            }
            if add & 1 << ep != 0 {
                self.load_endpoint(slot, ep, input);
            }
        }
        // The number of contexts in use.
        let at = self.context(slot);
        let (old, new) = (read32(&self.mem, at), read32(&self.mem, input + 32));
        write32(&self.mem, at, old & 0x07FF_FFFF | new & 0xF800_0000);
        self.set_slot_state(slot, 3);
        SUCCESS
    }

    // ---- transfers ----

    /// Runs what the ring of an endpoint holds, until the device has nothing
    /// to say.
    fn run_endpoint(&mut self, slot: usize, ep: usize) {
        for _ in 0..MAX_TRBS {
            if self.command & RUN == 0 || self.slots[slot].endpoints[ep].state != RUNNING {
                break;
            }
            let mut e = self.slots[slot].endpoints[ep];
            let Some(trb) = e.ring.peek(&self.mem) else {
                break;
            };
            let code = self.run_trb(slot, ep, &mut e, &trb);
            let Some(code) = code else {
                // The device has nothing yet.
                self.slots[slot].endpoints[ep] = e;
                break;
            };
            let left = trb.length().saturating_sub(e.moved) as u32;
            // The setup packet does not count as data.
            if trb.kind() != SETUP {
                e.total = e.total.wrapping_add(e.moved as u32);
            }
            if code == STALL {
                e.state = EP_HALTED;
            } else {
                e.ring.at += 16;
            }
            e.moved = 0;
            let skipped = e.short && code == SUCCESS;
            e.short |= code == SHORT_PACKET;
            let total = e.total;
            let is_event = trb.kind() == EVENT_DATA;
            if is_event {
                e.total = 0;
            }
            let result = if e.short { SHORT_PACKET } else { SUCCESS };
            if !trb.has(CHAIN) {
                e.short = false;
                e.total = 0;
            }
            self.slots[slot].endpoints[ep] = e;
            if is_event {
                if trb.has(ON_COMPLETION) {
                    // Bit 2: the parameter is the guest's own.
                    self.transfer_event(slot, ep, trb.parameter, result, 4, total);
                }
            } else if code == STALL
                || code == SHORT_PACKET && trb.control & (ON_SHORT | ON_COMPLETION) != 0
                || code == SUCCESS && trb.has(ON_COMPLETION) && !skipped
            {
                self.transfer_event(slot, ep, trb.at, code, 0, left);
            }
            if code == STALL {
                break;
            }
        }
        if self.slots[slot].endpoints[ep].state != 0 {
            self.show_endpoint(slot, ep);
        }
    }

    /// None: the device is not ready. Otherwise a completion code.
    fn run_trb(&mut self, slot: usize, ep: usize, e: &mut Endpoint, trb: &Trb) -> Option<u32> {
        let device = self.slots[slot]
            .port
            .and_then(|p| self.ports[p].device.as_mut());
        let Some(device) = device else {
            return Some(STALL);
        };
        let number = (ep / 2) as u8;
        let code = |r: UsbResult| match r {
            UsbResult::Ok(_) => Some(SUCCESS),
            UsbResult::Nak => None,
            UsbResult::Stall => Some(STALL),
        };
        let input = match trb.kind() {
            EVENT_DATA | NO_OP => return Some(SUCCESS),
            SETUP => {
                e.moved = 8;
                let mut packet = trb.parameter.to_le_bytes();
                return code(device.transfer(PID_SETUP, 0, &mut packet));
            }
            STATUS => {
                let pid = if trb.has(1 << 16) { PID_IN } else { PID_OUT };
                return code(device.transfer(pid, 0, &mut []));
            }
            DATA => trb.has(1 << 16),
            NORMAL if ep > 1 => ep & 1 == 1,
            // The data stage of a control transfer goes on.
            NORMAL => true,
            _ => return Some(TRB_ERROR),
        };
        if e.short {
            return Some(SUCCESS);
        }
        let length = trb.length();
        let mut buffer = [0; 1024];
        let packet = e.max_packet.clamp(1, buffer.len());
        loop {
            let data = &mut buffer[..packet.min(length - e.moved)];
            let at = trb.parameter + e.moved as u64;
            if !input {
                if trb.has(IMMEDIATE) {
                    let bytes = trb.parameter.to_le_bytes();
                    let n = data.len().min(8);
                    data[..n].copy_from_slice(&bytes[..n]);
                } else {
                    self.mem.read(at, data);
                }
            }
            let wanted = data.len();
            match device.transfer(if input { PID_IN } else { PID_OUT }, number, data) {
                UsbResult::Ok(n) => {
                    if input {
                        self.mem.write(at, &data[..n]);
                    }
                    e.moved += n;
                    if n < wanted {
                        return Some(SHORT_PACKET);
                    }
                    if e.moved >= length {
                        return Some(SUCCESS);
                    }
                }
                UsbResult::Nak => return None,
                UsbResult::Stall => return Some(STALL),
            }
        }
    }

    /// Goes on with the transfers that waited for a device.
    fn poll(&mut self) {
        for port in 0..self.ports.len() {
            let p = &mut self.ports[port];
            let wakes = p.device.as_ref().is_some_and(|d| d.wakes());
            if wakes && p.status & LINK == LINK_SUSPENDED {
                p.status = p.status & !LINK | LINK_RESUME | LINK_CHANGE;
                self.port_event(port);
            }
        }
        for slot in 1..self.slots.len() {
            for ep in 2..32 {
                if self.slots[slot].endpoints[ep].state == RUNNING {
                    self.run_endpoint(slot, ep);
                }
            }
        }
    }

    // ---- registers ----

    fn write_port(&mut self, n: usize, v: u32) {
        let port = &mut self.ports[n];
        port.status &= !(v & CHANGES);
        port.status = port.status & !WAKE_BITS | v & WAKE_BITS;
        if v & ENABLED != 0 {
            port.status &= !ENABLED;
        }
        let mut changed = false;
        if v & LINK_WRITE != 0 && port.status & ENABLED != 0 {
            let (old, new) = (port.status & LINK, v & LINK);
            port.status = port.status & !LINK | new;
            if new == 0 && old != 0 {
                port.status |= LINK_CHANGE;
                changed = true;
            }
        }
        if let (true, Some(device)) = (v & PORT_RESET != 0, &mut port.device) {
            device.reset();
            port.status = port.status & !LINK | ENABLED | RESET_CHANGE;
            changed = true;
        }
        if changed {
            self.port_event(n);
        }
    }

    fn write_command(&mut self, v: u32) {
        if v & RESET != 0 {
            return self.reset();
        }
        let started = v & !self.command & RUN != 0;
        self.command = v;
        if v & RUN != 0 {
            self.status &= !HALTED;
        } else {
            self.status |= HALTED;
        }
        if started {
            for port in 0..self.ports.len() {
                if self.ports[port].status & CHANGES != 0 {
                    self.port_event(port);
                }
            }
        }
        if self.status & EVENT != 0 && self.iman & 1 != 0 && v & INTERRUPTS != 0 {
            self.iman &= !1;
            self.interrupt();
        }
    }

    fn ring_doorbell(&mut self, slot: usize, target: usize) {
        if slot == 0 {
            return self.run_commands();
        }
        if target == 0 || target > 31 || slot > MAX_SLOTS {
            return;
        }
        let e = &mut self.slots[slot].endpoints[target];
        if e.state == EP_STOPPED {
            e.state = RUNNING;
        }
        if e.state == RUNNING {
            self.run_endpoint(slot, target);
        }
        // What a device was told may be what its other endpoints waited for.
        for ep in (2..32).filter(|&ep| ep != target) {
            if self.slots[slot].endpoints[ep].state == RUNNING {
                self.run_endpoint(slot, ep);
            }
        }
    }

    fn read_register(&self, offset: u64) -> u32 {
        const CAPABILITIES: [u32; 8] = [
            0x0100 << 16 | OPERATIONAL as u32,
            (ALL_PORTS as u32) << 24 | 1 << 8 | MAX_SLOTS as u32,
            0x0F, // event ring: one segment
            0,
            (EXTENDED as u32 / 4) << 16 | 1, // 64-bit addresses
            DOORBELLS as u32,
            RUNTIME as u32,
            0,
        ];
        // "Supported protocol": USB 2.0 and 3.0, their ports.
        const PROTOCOLS: [u32; 8] = [
            0x0200 << 16 | 4 << 8 | 2,
            u32::from_le_bytes(*b"USB "),
            (USB2_PORTS as u32) << 8 | 1,
            0,
            0x0300 << 16 | 2,
            u32::from_le_bytes(*b"USB "),
            ((ALL_PORTS - USB2_PORTS) as u32) << 8 | (USB2_PORTS as u32 + 1),
            0,
        ];
        let word = |table: &[u32], base: u64| {
            let at = (offset - base) as usize / 4;
            table.get(at).copied().unwrap_or(0)
        };
        let e = &self.events;
        match offset {
            0x00..0x20 => word(&CAPABILITIES, 0),
            0x40 => self.command,
            0x44 => self.status,
            0x48 => 1, // pages of 4 KiB
            0x54 => self.notifications,
            0x58 => 0, // the command ring pointer reads as 0
            0x70 => self.contexts as u32,
            0x74 => (self.contexts >> 32) as u32,
            0x78 => self.configured,
            PORTS..EXTENDED => {
                let (n, register) = ((offset - PORTS) / 16, (offset - PORTS) % 16);
                match self.ports.get(n as usize) {
                    Some(port) if register == 0 => port.status,
                    _ => 0,
                }
            }
            EXTENDED..RUNTIME => word(&PROTOCOLS, EXTENDED),
            RUNTIME => (self.start.elapsed().as_micros() / 125) as u32 & 0x3FFF,
            0x1020 => self.iman,
            0x1024 => self.imod,
            0x1028 => e.size,
            0x1030 => e.table as u32,
            0x1034 => (e.table >> 32) as u32,
            0x1038 => e.dequeue as u32,
            0x103C => (e.dequeue >> 32) as u32,
            0x3000..0x3010 => word(&self.msix, MSIX_TABLE),
            MSIX_PENDING => self.msix_pending as u32,
            _ => 0,
        }
    }

    fn write_register(&mut self, offset: u64, v: u32) {
        match offset {
            0x40 => self.write_command(v),
            0x44 => self.status &= !(v & (EVENT | PORT_CHANGE)),
            0x54 => self.notifications = v,
            0x58 => {
                self.commands_low = v;
                // Stop and abort: nothing is ever running here.
                if v & 6 == 0 {
                    self.commands = Ring::new(self.commands.at & !0xFFFF_FFFF | v as u64);
                }
            }
            0x5C if self.commands_low & 6 == 0 => {
                self.commands = Ring::new((v as u64) << 32 | self.commands_low as u64);
            }
            0x70 => set_low(&mut self.contexts, v & !0x3F),
            0x74 => set_high(&mut self.contexts, v),
            0x78 => self.configured = v,
            PORTS..EXTENDED if offset % 16 == 0 => {
                let n = ((offset - PORTS) / 16) as usize;
                if n < self.ports.len() {
                    self.write_port(n, v);
                }
            }
            0x1020 => self.iman = self.iman & !(v & 1) & !2 | v & 2,
            0x1024 => self.imod = v,
            0x1028 => self.events.size = v & 0xFFFF,
            0x1030 => {
                set_low(&mut self.events.table, v & !0x3F);
                self.start_events();
            }
            0x1034 => {
                set_high(&mut self.events.table, v);
                self.start_events();
            }
            0x1038 => {
                let busy = self.events.dequeue & HANDLER_BUSY & !(v as u64);
                set_low(&mut self.events.dequeue, v & !0xF);
                self.events.dequeue |= busy;
                self.handled_events();
            }
            0x103C => set_high(&mut self.events.dequeue, v),
            DOORBELLS..MSIX_TABLE => {
                let slot = ((offset - DOORBELLS) / 4) as usize;
                self.ring_doorbell(slot, (v & 0xFF) as usize);
            }
            0x3000..0x3010 => {
                self.msix[((offset - MSIX_TABLE) / 4) as usize] = v;
                if self.msix_pending {
                    self.interrupt();
                }
            }
            _ => {}
        }
    }

    fn start_events(&mut self) {
        let e = &mut self.events;
        if e.size == 0 || e.table == 0 {
            return;
        }
        e.start = read64(&self.mem, e.table) & !0x3F;
        e.entries = read32(&self.mem, e.table + 8) & 0xFFFF;
        (e.next, e.cycle) = (0, true);
    }

    /// Events that came after the guest last looked need a new interrupt.
    fn handled_events(&mut self) {
        let e = &mut self.events;
        let last = e.start + 16 * e.next as u64;
        let idle = e.dequeue & HANDLER_BUSY == 0;
        if idle && e.entries != 0 && e.dequeue & !0xF != last {
            e.dequeue |= HANDLER_BUSY;
            self.interrupt();
        }
    }
}

/// The registers, in BAR0.
pub struct XhciMmio(Arc<Mutex<Xhci>>);

/// Tells the controller that a device has new input.
#[derive(Clone)]
pub struct XhciHandle(Weak<Mutex<Xhci>>);

impl XhciHandle {
    pub fn poll(&self) {
        if let Some(xhci) = self.0.upgrade() {
            xhci.lock().unwrap().poll();
        }
    }
}

/// The controller with `devices` in its first ports.
pub fn xhci(
    mem: Arc<GuestMemory>,
    bar: BarSink,
    sink: ApicSink,
    devices: Vec<(Speed, Box<dyn UsbDevice>)>,
) -> (PciFunction, XhciMmio, XhciHandle) {
    assert!(devices.len() <= USB2_PORTS);
    // The identifiers of QEMU's controller, and the class of all xHCI ones.
    let mut f = PciFunction::new(0x1B36, 0x000D, 1, 0x0C_03_30, 0);
    f.set8(0x60, 0x30); // USB 3.0
    f.add_mem_bar(0, MMIO_SIZE, false, bar);
    let control = Arc::new(AtomicU32::new(0));
    let mut capability = vec![0, 0]; // one vector
    capability.extend_from_slice(&(MSIX_TABLE as u32).to_le_bytes());
    capability.extend_from_slice(&(MSIX_PENDING as u32).to_le_bytes());
    let at = f.add_capability(0x11, &capability);
    f.allow_writes(at + 3, 0xC0); // enable, mask all
    f.mirror16(at + 2, control.clone());

    let mut devices = devices.into_iter();
    let mut xhci = Xhci {
        mem,
        sink,
        msix_control: control,
        msix: [0, 0, 0, 1],
        msix_pending: false,
        command: 0,
        status: HALTED,
        notifications: 0,
        contexts: 0,
        configured: 0,
        commands: Ring::default(),
        commands_low: 0,
        iman: 0,
        imod: 0,
        events: EventRing::default(),
        ports: (0..ALL_PORTS)
            .map(|_| {
                let (speed, device) = devices.next().unzip();
                Port {
                    status: 0,
                    device,
                    speed: speed.unwrap_or(Speed::Full),
                }
            })
            .collect(),
        slots: Vec::new(),
        start: Instant::now(),
    };
    xhci.reset();
    let shared = Arc::new(Mutex::new(xhci));
    let handle = XhciHandle(Arc::downgrade(&shared));
    (f, XhciMmio(shared), handle)
}

impl MmioDevice for XhciMmio {
    fn mmio_read(&mut self, offset: u64, data: &mut [u8]) {
        let xhci = self.0.lock().unwrap();
        for (i, b) in data.iter_mut().enumerate() {
            let at = offset + i as u64;
            *b = xhci.read_register(at & !3).to_le_bytes()[at as usize & 3];
        }
    }

    /// The guest writes words, or two at once.
    fn mmio_write(&mut self, offset: u64, data: &[u8]) {
        let mut xhci = self.0.lock().unwrap();
        for (i, word) in data.chunks_exact(4).enumerate() {
            let v = u32::from_le_bytes(word.try_into().unwrap());
            xhci.write_register(offset + 4 * i as u64, v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::PortDevice;
    use crate::devices::arm::keyboard::{Keyboard, KeyboardHandle};
    use crate::devices::ioapic::LocalApic;
    use crate::devices::pci::PciBus;
    use std::sync::atomic::AtomicUsize;

    const EVENTS: u64 = 0x1_0000;
    const COMMANDS: u64 = 0x1_1000;
    const CONTEXTS: u64 = 0x1_2000;
    const DEVICE: u64 = 0x1_3000;
    const INPUT: u64 = 0x1_4000;
    const CONTROL: u64 = 0x1_5000;
    const REPORTS: u64 = 0x1_6000;
    const BUFFER: u64 = 0x1_7000;

    struct Count(AtomicUsize);
    impl LocalApic for Count {
        fn deliver(&self, _: ApicMessage) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    struct Guest {
        mem: Arc<GuestMemory>,
        mmio: XhciMmio,
        interrupts: Arc<Count>,
        next_event: u64,
        next_command: u64,
    }

    impl Guest {
        fn write(&mut self, at: u64, v: u32) {
            self.mmio.mmio_write(at, &v.to_le_bytes());
        }

        fn read(&mut self, at: u64) -> u32 {
            let mut b = [0; 4];
            self.mmio.mmio_read(at, &mut b);
            u32::from_le_bytes(b)
        }

        fn trb(&self, at: u64, parameter: u64, status: u32, control: u32) {
            self.mem.write(at, &parameter.to_le_bytes());
            write32(&self.mem, at + 8, status);
            write32(&self.mem, at + 12, control | CYCLE);
        }

        /// The next event: type, code, rest of its status word, slot.
        fn event(&mut self) -> Option<(u32, u32, u32, u32)> {
            let at = EVENTS + 16 * self.next_event;
            let control = read32(&self.mem, at + 12);
            (control & 1 != 0).then(|| {
                self.next_event += 1;
                let status = read32(&self.mem, at + 8);
                let next = (at + 16) as u32 | HANDLER_BUSY as u32;
                self.write(0x1038, next);
                (
                    control >> 10 & 0x3F,
                    status >> 24,
                    status & 0xFF_FFFF,
                    control >> 24,
                )
            })
        }

        fn command(&mut self, parameter: u64, control: u32) -> (u32, u32) {
            self.trb(COMMANDS + 16 * self.next_command, parameter, 0, control);
            self.next_command += 1;
            self.write(DOORBELLS, 0);
            let (kind, code, _, slot) = self.event().unwrap();
            assert_eq!(kind, COMMAND_EVENT);
            (code, slot)
        }
    }

    #[test]
    fn a_keyboard_is_configured_and_types() {
        let mem = Arc::new(GuestMemory::new(1).unwrap());
        let keys = KeyboardHandle::default();
        let interrupts = Arc::new(Count(AtomicUsize::new(0)));
        let (f, mmio, handle) = xhci(
            mem.clone(),
            Arc::new(|_| {}),
            interrupts.clone(),
            vec![(Speed::Full, Box::new(Keyboard::new(keys.clone())))],
        );
        // Enable MSI-X through the configuration space.
        let mut bus = PciBus::new(vec![(0, 0, f)], Arc::default());
        bus.write(0, 4, 0x8000_0040);
        assert_eq!(bus.read(4, 1), 0x11);
        bus.write(4 + 2, 2, 0x8000);

        let mut g = Guest {
            mem,
            mmio,
            interrupts,
            next_event: 0,
            next_command: 0,
        };
        assert_eq!(g.read(0) & 0xFF, OPERATIONAL as u32);
        g.write(0x300C, 0); // the vector is not masked
        g.mem.write(0x1_8000, &EVENTS.to_le_bytes());
        write32(&g.mem, 0x1_8008, 64);
        g.write(0x1028, 1);
        g.write(0x1038, EVENTS as u32);
        g.write(0x1030, 0x1_8000);
        g.write(0x1034, 0);
        g.write(0x1020, 2);
        g.write(0x70, CONTEXTS as u32);
        g.write(0x58, COMMANDS as u32 | 1);
        g.write(0x5C, 0);
        g.write(0x40, RUN | INTERRUPTS);

        // The port reports the keyboard; reset it.
        assert_eq!(g.event().unwrap().0, PORT_EVENT);
        assert_eq!(g.interrupts.0.load(Ordering::Relaxed), 1);
        g.write(PORTS, POWER | CONNECT_CHANGE | PORT_RESET);
        assert_eq!(g.event().unwrap().0, PORT_EVENT);
        let status = g.read(PORTS);
        assert_eq!(status & (ENABLED | CONNECT_CHANGE), ENABLED);
        assert_eq!(g.read(PORTS + 16) & (CONNECTED | LINK), LINK_DETECT);

        // Slot, address, configuration of endpoint 1 IN (index 3).
        assert_eq!(g.command(0, 9 << 10), (SUCCESS, 1));
        g.mem.write(CONTEXTS + 8, &DEVICE.to_le_bytes());
        write32(&g.mem, INPUT + 4, 3);
        write32(&g.mem, INPUT + 36, 1 << 16);
        write32(&g.mem, INPUT + 68, 8 << 16 | 4 << 3);
        g.mem.write(INPUT + 72, &(CONTROL | 1).to_le_bytes());
        assert_eq!(g.command(INPUT, 1 << 24 | 11 << 10), (SUCCESS, 1));
        assert_eq!(read32(&g.mem, DEVICE + 12), 2 << 27 | 1);
        write32(&g.mem, INPUT + 4, 1 | 1 << 3);
        write32(&g.mem, INPUT + 132, 8 << 16 | 7 << 3);
        g.mem.write(INPUT + 136, &(REPORTS | 1).to_le_bytes());
        assert_eq!(g.command(INPUT, 1 << 24 | 12 << 10), (SUCCESS, 1));

        // GET_DESCRIPTOR(device) for 64 bytes: a short packet of 18.
        let setup = u64::from_le_bytes([0x80, 6, 0, 1, 0, 0, 64, 0]);
        g.trb(CONTROL, setup, 8, SETUP << 10 | IMMEDIATE | 3 << 16);
        g.trb(CONTROL + 16, BUFFER, 64, DATA << 10 | 1 << 16 | ON_SHORT);
        g.trb(CONTROL + 32, 0, 0, STATUS << 10 | ON_COMPLETION);
        g.write(DOORBELLS + 4, 1);
        assert_eq!(g.event(), Some((TRANSFER_EVENT, SHORT_PACKET, 46, 1)));
        assert_eq!(g.event(), Some((TRANSFER_EVENT, SUCCESS, 0, 1)));
        assert_eq!(read32(&g.mem, BUFFER), 0x0110_0112);
        // The same as Windows asks: the length comes in an event of its own,
        // without the setup packet.
        g.trb(CONTROL + 48, setup, 8, SETUP << 10 | IMMEDIATE | 3 << 16);
        g.trb(CONTROL + 64, BUFFER, 64, DATA << 10 | 1 << 16 | CHAIN);
        g.trb(CONTROL + 80, 0x1234, 0, EVENT_DATA << 10 | ON_COMPLETION);
        g.trb(CONTROL + 96, 0, 0, STATUS << 10);
        g.write(DOORBELLS + 4, 1);
        assert_eq!(g.event(), Some((TRANSFER_EVENT, SHORT_PACKET, 18, 1)));
        assert_eq!(g.event(), None);
        // SET_CONFIGURATION, then a request nobody knows.
        let setup = u64::from_le_bytes([0, 9, 1, 0, 0, 0, 0, 0]);
        g.trb(CONTROL + 112, setup, 8, SETUP << 10 | IMMEDIATE);
        g.trb(CONTROL + 128, 0, 0, STATUS << 10 | ON_COMPLETION | 1 << 16);
        g.write(DOORBELLS + 4, 1);
        assert_eq!(g.event(), Some((TRANSFER_EVENT, SUCCESS, 0, 1)));

        // Two reports, one of which the keys must wait for.
        g.trb(REPORTS, BUFFER, 8, NORMAL << 10 | ON_COMPLETION);
        g.write(DOORBELLS + 4, 3);
        assert_eq!(g.event(), None);
        keys.push_scancodes(&[0x1E, 0x9E]);
        handle.poll();
        assert_eq!(g.event(), Some((TRANSFER_EVENT, SUCCESS, 0, 1)));
        assert_eq!(read32(&g.mem, BUFFER), 4 << 16);
        assert_eq!(g.event(), None);
        g.trb(REPORTS + 16, BUFFER, 8, NORMAL << 10 | ON_COMPLETION);
        g.write(DOORBELLS + 4, 3);
        assert_eq!(g.event(), Some((TRANSFER_EVENT, SUCCESS, 0, 1)));
        assert_eq!(read32(&g.mem, BUFFER), 0);

        // A stall halts the endpoint until it is reset.
        let setup = u64::from_le_bytes([0xC0, 0x77, 0, 0, 0, 0, 0, 0]);
        g.trb(CONTROL + 144, setup, 8, SETUP << 10 | IMMEDIATE);
        g.trb(CONTROL + 160, 0, 0, STATUS << 10 | ON_COMPLETION | 1 << 16);
        g.write(DOORBELLS + 4, 1);
        assert_eq!(g.event(), Some((TRANSFER_EVENT, STALL, 0, 1)));
        assert_eq!(read32(&g.mem, DEVICE + 32) & 7, EP_HALTED);
        let reset = 1 << 24 | 1 << 16 | 14 << 10;
        assert_eq!(g.command(0, reset), (SUCCESS, 1));
        assert_eq!(g.command(0, reset), (CONTEXT_STATE, 1));
    }
}
