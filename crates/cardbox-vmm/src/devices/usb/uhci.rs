//! UHCI host controller (Intel PIIX3 USB, two root hub ports).
//!
//! The guest builds a schedule in its memory: a 1024-entry frame list
//! whose entries point to queue heads (QH) and transfer descriptors (TD).
//! A worker thread plays one frame per millisecond, like the hardware:
//! it walks the schedule, runs the active TDs against the devices on the
//! enabled ports and writes the results back. Isochronous transfers are
//! not supported (no device here needs them).

use super::{UsbDevice, UsbResult};
use crate::devices::PortDevice;
use crate::devices::pci::{PciIrq, UhciGate};
use crate::memory::GuestMemory;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

const CMD_RS: u16 = 0x01;
const CMD_HCRESET: u16 = 0x02;
const CMD_GRESET: u16 = 0x04;
/// Global suspend, and the resume signal that ends it.
const CMD_EGSM: u16 = 0x08;
const CMD_FGR: u16 = 0x10;

const STS_USBINT: u16 = 0x01;
const STS_ERROR: u16 = 0x02;
const STS_RESUME: u16 = 0x04;
const STS_HSE: u16 = 0x08;
const STS_HCPE: u16 = 0x10;
const STS_HALTED: u16 = 0x20;

const PORT_CCS: u16 = 0x0001;
const PORT_RESET: u16 = 0x0200;
const PORT_EN: u16 = 0x0004;
const PORT_RESUME: u16 = 0x0040;
const PORT_SUSPEND: u16 = 0x1000;
/// Bits a write does not change (status and the always-one bit 7).
const PORT_READ_ONLY: u16 = 0x01BB;
/// Change bits cleared by writing one.
const PORT_WRITE_CLEAR: u16 = 0x000A;

const TD_ACTIVE: u32 = 1 << 23;
const TD_STALLED: u32 = 1 << 22;
const TD_TIMEOUT: u32 = 1 << 18;
const TD_STATUS: u32 = 0x00FE_0000;
const TD_IOC: u32 = 1 << 24;
const TD_ISO: u32 = 1 << 25;
const TD_SPD: u32 = 1 << 29;
const TD_ERRORS: u32 = 3 << 27;

const LINK_TERMINATE: u32 = 1;
const LINK_QH: u32 = 2;
const LINK_DEPTH: u32 = 4;

/// Frames run per wakeup at most (the rest are skipped, as if lost).
const MAX_FRAMES_PER_TICK: u32 = 16;
/// Schedule elements walked per frame at most (guards against loops).
const MAX_ELEMENTS: usize = 512;

struct Port {
    ctrl: u16,
    device: Option<Box<dyn UsbDevice>>,
}

struct State {
    cmd: u16,
    sts: u16,
    intr: u16,
    frnum: u16,
    flbase: u32,
    sofmod: u8,
    /// Pending interrupt causes: bit 0 completion (IOC), bit 1 short packet.
    status2: u8,
    ports: [Port; 2],
    irq: PciIrq,
    gate: UhciGate,
    /// The machine is paused: no frames.
    paused: Arc<AtomicBool>,
    mem: Arc<GuestMemory>,
    last_frame: Instant,
}

enum TdOutcome {
    /// Done (successfully or with an error): the queue may advance.
    Complete,
    /// Not done (NAK) or the queue must stop (short packet, error): go on
    /// with the next queue.
    NextQueue,
}

impl State {
    fn read32(&self, addr: u32) -> u32 {
        let mut b = [0xFF; 4];
        self.mem.read(addr as u64, &mut b);
        u32::from_le_bytes(b)
    }

    fn write32(&self, addr: u32, v: u32) {
        self.mem.write(addr as u64, &v.to_le_bytes());
    }

    fn update_irq(&mut self) {
        let level = self.gate.interrupt()
            && ((self.status2 & 1 != 0 && self.intr & 0x04 != 0)
                || (self.status2 & 2 != 0 && self.intr & 0x08 != 0)
                || (self.sts & STS_ERROR != 0 && self.intr & 0x01 != 0)
                || (self.sts & STS_RESUME != 0 && self.intr & 0x02 != 0)
                || self.sts & (STS_HSE | STS_HCPE) != 0);
        self.irq.set(level);
    }

    fn reset(&mut self) {
        self.cmd = 0;
        self.sts = STS_HALTED;
        self.intr = 0;
        self.frnum = 0;
        self.flbase = 0;
        self.sofmod = 64;
        self.status2 = 0;
        for p in &mut self.ports {
            p.ctrl = 0x0080;
            if let Some(d) = &mut p.device {
                d.reset();
                p.ctrl |= PORT_CCS | 0x0002; // connected, connect status changed
            }
        }
        self.update_irq();
    }

    fn device(&mut self, addr: u8) -> Option<&mut Box<dyn UsbDevice>> {
        self.ports
            .iter_mut()
            .filter(|p| p.ctrl & (PORT_EN | PORT_SUSPEND) == PORT_EN)
            .filter_map(|p| p.device.as_mut())
            .find(|d| d.address() == addr)
    }

    /// Runs one TD; `int` collects interrupt causes.
    fn run_td(&mut self, td: u32, int: &mut u8) -> TdOutcome {
        let ctrl = self.read32(td + 4);
        if ctrl & TD_ACTIVE == 0 {
            return TdOutcome::NextQueue;
        }
        if ctrl & TD_ISO != 0 {
            // Unsupported: complete it without data.
            self.write32(td + 4, ctrl & !(TD_ACTIVE | 0x7FF) | 0x7FF);
            return TdOutcome::Complete;
        }
        let token = self.read32(td + 8);
        let buffer = self.read32(td + 12);
        let pid = token as u8;
        let addr = (token >> 8) as u8 & 0x7F;
        let ep = (token >> 15) as u8 & 0x0F;
        let max_len = ((token >> 21) + 1) as usize & 0x7FF;
        let mut data = vec![0u8; max_len];
        if pid != super::PID_IN {
            self.mem.read(buffer as u64, &mut data);
        }
        let result = match self.device(addr) {
            Some(d) => d.transfer(pid, ep, &mut data),
            None => {
                // Nobody answers: timeout, retries exhausted.
                let c = ctrl & !(TD_ACTIVE | TD_STATUS | TD_ERRORS) | TD_TIMEOUT;
                self.write32(td + 4, c);
                self.sts |= STS_ERROR;
                if ctrl & TD_IOC != 0 {
                    *int |= 1;
                }
                return TdOutcome::NextQueue;
            }
        };
        match result {
            UsbResult::Nak => TdOutcome::NextQueue,
            UsbResult::Stall => {
                let c = ctrl & !(TD_ACTIVE | TD_STATUS | 0x7FF) | TD_STALLED | 0x7FF;
                self.write32(td + 4, c);
                self.sts |= STS_ERROR;
                if ctrl & TD_IOC != 0 {
                    *int |= 1;
                }
                TdOutcome::NextQueue
            }
            UsbResult::Ok(len) => {
                let len = len.min(max_len);
                if pid == super::PID_IN && len > 0 {
                    self.mem.write(buffer as u64, &data[..len]);
                }
                let actual = (len as u32).wrapping_sub(1) & 0x7FF;
                self.write32(td + 4, ctrl & !(TD_ACTIVE | TD_STATUS | 0x7FF) | actual);
                if ctrl & TD_IOC != 0 {
                    *int |= 1;
                }
                if pid == super::PID_IN && len < max_len && ctrl & TD_SPD != 0 {
                    *int |= 2;
                    return TdOutcome::NextQueue; // short packet stops the queue
                }
                TdOutcome::Complete
            }
        }
    }

    fn run_frame(&mut self) {
        let mut int = 0u8;
        let mut link = self.read32(self.flbase + (self.frnum as u32 & 0x3FF) * 4);
        let mut queue: Option<u32> = None;
        let mut seen_queues: Vec<u32> = Vec::new();
        for _ in 0..MAX_ELEMENTS {
            if link & LINK_TERMINATE != 0 {
                // End of a queue's elements: on to the next queue.
                match queue.take() {
                    Some(qh) => {
                        link = self.read32(qh);
                        continue;
                    }
                    None => break,
                }
            }
            let addr = link & !0xF;
            if link & LINK_QH != 0 {
                if seen_queues.contains(&addr) {
                    break; // the schedule loops back (FSBR): frame done
                }
                seen_queues.push(addr);
                queue = Some(addr);
                link = self.read32(addr + 4);
                continue;
            }
            let td_link = self.read32(addr);
            match self.run_td(addr, &mut int) {
                TdOutcome::Complete => match queue {
                    Some(qh) => {
                        self.write32(qh + 4, td_link);
                        if td_link & LINK_DEPTH != 0 && td_link & LINK_TERMINATE == 0 {
                            link = td_link;
                        } else {
                            link = self.read32(qh);
                            queue = None;
                        }
                    }
                    None => link = td_link,
                },
                TdOutcome::NextQueue => match queue.take() {
                    Some(qh) => link = self.read32(qh),
                    None => link = td_link,
                },
            }
        }
        self.frnum = (self.frnum + 1) & 0x7FF;
        if int != 0 {
            self.status2 |= int;
            self.sts |= STS_USBINT;
        }
        if int != 0 || self.sts & STS_ERROR != 0 {
            self.update_irq();
        }
    }

    /// Lets a suspended device wake the bus: resume detected on its port
    /// and, in global suspend, the resume interrupt.
    fn remote_wakeup(&mut self) {
        let global = self.cmd & CMD_EGSM != 0;
        for p in &mut self.ports {
            let suspended = p.ctrl & PORT_SUSPEND != 0;
            if p.ctrl & PORT_EN == 0
                || !(suspended || global)
                || !p.device.as_ref().is_some_and(|d| d.wakes())
            {
                continue;
            }
            if suspended {
                p.ctrl |= PORT_RESUME;
            }
            if global && self.cmd & CMD_FGR == 0 {
                self.cmd |= CMD_FGR;
                self.sts |= STS_RESUME;
            }
        }
    }

    /// Plays the frames due since the last call.
    fn tick(&mut self, now: Instant) {
        if self.paused.load(Ordering::SeqCst) {
            self.last_frame = now;
            return;
        }
        if self.gate.bus_master() {
            self.remote_wakeup();
        }
        // The guest may have opened or closed the interrupt gate.
        self.update_irq();
        if self.cmd & CMD_RS == 0 || !self.gate.bus_master() {
            self.last_frame = now;
            return;
        }
        let due = (now - self.last_frame).as_millis() as u32;
        if due == 0 {
            return;
        }
        self.last_frame += Duration::from_millis(due as u64);
        for _ in 0..due.min(MAX_FRAMES_PER_TICK) {
            self.run_frame();
        }
        if due > MAX_FRAMES_PER_TICK {
            self.frnum = (self.frnum + (due - MAX_FRAMES_PER_TICK) as u16) & 0x7FF;
        }
    }

    fn read16(&self, reg: u16) -> u16 {
        match reg {
            0x00 => self.cmd,
            0x02 => self.sts,
            0x04 => self.intr,
            0x06 => self.frnum,
            0x08 => self.flbase as u16,
            0x0A => (self.flbase >> 16) as u16,
            0x0C => self.sofmod as u16,
            0x10 | 0x12 => self.ports[(reg as usize - 0x10) / 2].ctrl,
            // No more ports: bit 7 clear ends the guest's port scan.
            _ => 0xFF7F,
        }
    }

    fn write16(&mut self, reg: u16, v: u16) {
        log::trace!(
            "UHCI: {reg:#04x} <- {v:#06x} (cmd {:#x}, sts {:#x}, intr {:#x})",
            self.cmd,
            self.sts,
            self.intr
        );
        match reg {
            0x00 => {
                if v & CMD_GRESET != 0 || v & CMD_HCRESET != 0 {
                    self.reset();
                    return;
                }
                let starting = v & CMD_RS != 0 && self.cmd & CMD_RS == 0;
                self.cmd = v;
                if v & CMD_RS != 0 {
                    self.sts &= !STS_HALTED;
                    if starting {
                        self.last_frame = Instant::now();
                    }
                } else {
                    self.sts |= STS_HALTED;
                }
            }
            0x02 => {
                self.sts &= !(v & 0x1F);
                if v & STS_USBINT != 0 {
                    self.status2 = 0;
                }
                self.update_irq();
            }
            0x04 => {
                self.intr = v & 0x0F;
                self.update_irq();
            }
            0x06 => {
                if self.sts & STS_HALTED != 0 {
                    self.frnum = v & 0x7FF;
                }
            }
            0x08 => self.flbase = (self.flbase & 0xFFFF_0000) | (v as u32 & 0xF000),
            0x0A => self.flbase = (self.flbase & 0xFFFF) | (v as u32) << 16,
            0x0C => self.sofmod = v as u8,
            0x10 | 0x12 => {
                let port = &mut self.ports[(reg as usize - 0x10) / 2];
                let mut v = v;
                if v & PORT_RESET != 0 && port.ctrl & PORT_RESET == 0 {
                    if let Some(d) = &mut port.device {
                        d.reset();
                    }
                }
                if port.ctrl & PORT_CCS == 0 {
                    v &= !PORT_EN; // enabling needs a device
                }
                port.ctrl &= PORT_READ_ONLY;
                port.ctrl |= v & !PORT_READ_ONLY;
                port.ctrl &= !(v & PORT_WRITE_CLEAR);
            }
            _ => {}
        }
    }
}

/// The controller: I/O registers on the bus, frames on a worker thread.
#[derive(Clone)]
pub struct Uhci(Arc<Mutex<State>>);

impl Uhci {
    /// `devices` go on root ports 1 and 2.
    pub fn new(
        mem: Arc<GuestMemory>,
        irq: PciIrq,
        gate: UhciGate,
        paused: Arc<AtomicBool>,
        devices: [Option<Box<dyn UsbDevice>>; 2],
    ) -> Self {
        let [a, b] = devices;
        let mut state = State {
            cmd: 0,
            sts: STS_HALTED,
            intr: 0,
            frnum: 0,
            flbase: 0,
            sofmod: 64,
            status2: 0,
            ports: [
                Port {
                    ctrl: 0x0080,
                    device: a,
                },
                Port {
                    ctrl: 0x0080,
                    device: b,
                },
            ],
            irq,
            gate,
            paused,
            mem,
            last_frame: Instant::now(),
        };
        state.reset();
        let uhci = Uhci(Arc::new(Mutex::new(state)));
        let weak = Arc::downgrade(&uhci.0);
        let _ = std::thread::Builder::new()
            .name("cardbox-uhci".into())
            .spawn(move || frame_thread(weak));
        uhci
    }
}

/// Plays frames while the controller exists.
fn frame_thread(state: Weak<Mutex<State>>) {
    loop {
        let running = {
            let Some(s) = state.upgrade() else { return };
            let mut s = s.lock().unwrap();
            s.tick(Instant::now());
            s.cmd & CMD_RS != 0
        };
        std::thread::sleep(Duration::from_millis(if running { 1 } else { 10 }));
    }
}

impl PortDevice for Uhci {
    fn save(&mut self, w: &mut crate::state::StateWriter) {
        let s = self.0.lock().unwrap();
        crate::save_fields!(w, s; cmd, sts, intr, frnum, flbase, sofmod, status2);
        for p in &s.ports {
            w.put(&p.ctrl);
            w.put(&p.device.is_some());
            if let Some(d) = &p.device {
                d.save(w);
            }
        }
        s.irq.save(w);
        w.time(s.last_frame);
    }

    fn load(&mut self, r: &mut crate::state::StateReader) -> crate::Result<()> {
        let mut s = self.0.lock().unwrap();
        crate::load_fields!(r, s; cmd, sts, intr, frnum, flbase, sofmod, status2);
        for p in &mut s.ports {
            p.ctrl = r.get()?;
            let had: bool = r.get()?;
            match (&mut p.device, had) {
                (Some(d), true) => d.load(r)?,
                (None, false) => {}
                _ => {
                    return Err(crate::VmmError::State(
                        "the USB devices differ from the saved state".into(),
                    ));
                }
            }
        }
        s.irq.load(r)?;
        s.last_frame = r.time()?;
        Ok(())
    }

    fn read(&mut self, offset: u16, size: u8) -> u32 {
        let mut s = self.0.lock().unwrap();
        let reg = offset & !1;
        if reg == 0x06 {
            // Drivers check that the frame counter moves just after
            // starting the controller, when the thread may still sleep.
            s.tick(Instant::now());
        }
        let v = match size {
            1 => (s.read16(reg) >> ((offset & 1) * 8)) as u32 & 0xFF,
            2 => s.read16(reg) as u32,
            _ => s.read16(reg) as u32 | (s.read16(reg + 2) as u32) << 16,
        };
        log::trace!("UHCI: {offset:#04x} -> {v:#06x}");
        v
    }

    fn write(&mut self, offset: u16, size: u8, value: u32) {
        let mut s = self.0.lock().unwrap();
        let reg = offset & !1;
        match size {
            1 => {
                if offset == 0x0C {
                    s.sofmod = value as u8;
                } else {
                    let old = s.read16(reg);
                    let shift = (offset & 1) * 8;
                    let v = (old & !(0xFF << shift)) | ((value as u16 & 0xFF) << shift);
                    s.write16(reg, v);
                }
            }
            2 => s.write16(reg, value as u16),
            _ => {
                s.write16(reg, value as u16);
                s.write16(reg + 2, (value >> 16) as u16);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tablet::{Tablet, TabletHandle};
    use super::*;
    use crate::devices::chipset::ChipsetHandle;
    use crate::devices::pci::{PciBus, PirqRouting, piix3_uhci};

    /// Builds a schedule by hand, as a driver would, and enumerates the
    /// tablet through the controller.
    #[test]
    fn control_and_interrupt_transfers() {
        let mem = Arc::new(GuestMemory::new(2).unwrap());
        let input = TabletHandle::default();
        let irq = PciIrq::new(PirqRouting::default(), ChipsetHandle::new(), 1, 3);
        let mut u = Uhci::new(
            mem.clone(),
            irq,
            UhciGate::default(),
            Arc::default(),
            [Some(Box::new(Tablet::new(input.clone()))), None],
        );
        assert_eq!(u.read(0x10, 2) & 0x83, 0x83, "connected, change, bit 7");
        assert_eq!(u.read(0x14, 2) & 0x80, 0, "two ports only");
        // Port reset, then enable (clearing the change bit).
        u.write(0x10, 2, 0x0200);
        u.write(0x10, 2, 0x0000);
        u.write(0x10, 2, 0x0006);
        assert_eq!(u.read(0x10, 2) & 0x07, 0x05);

        let (fl, qh, td0, td1, td2, buf) = (
            0x10000u32, 0x11000u32, 0x11100, 0x11120, 0x11140, 0x12000u32,
        );
        let w = |a: u32, v: u32| mem.write(a as u64, &v.to_le_bytes());
        let r = |a: u32| {
            let mut b = [0u8; 4];
            mem.read(a as u64, &mut b);
            u32::from_le_bytes(b)
        };
        for i in 0..1024 {
            w(fl + i * 4, qh | LINK_QH);
        }
        let token =
            |pid: u32, len: u32, ep: u32| ((len.wrapping_sub(1) & 0x7FF) << 21) | ep << 15 | pid;
        // GET_DESCRIPTOR(device, 18): SETUP, IN 18 (short-packet detect), OUT status.
        mem.write(buf as u64, &[0x80, 6, 0, 1, 0, 0, 18, 0]);
        w(td0, td1 | LINK_DEPTH);
        w(td0 + 4, TD_ACTIVE | TD_ERRORS);
        w(td0 + 8, token(0x2D, 8, 0));
        w(td0 + 12, buf);
        w(td1, td2 | LINK_DEPTH);
        w(td1 + 4, TD_ACTIVE | TD_SPD | TD_ERRORS);
        w(td1 + 8, token(0x69, 64, 0));
        w(td1 + 12, buf + 0x100);
        w(td2, LINK_TERMINATE);
        w(td2 + 4, TD_ACTIVE | TD_IOC | TD_ERRORS);
        w(td2 + 8, token(0xE1, 0, 0));
        w(td2 + 12, 0);
        w(qh, LINK_TERMINATE);
        w(qh + 4, td0);

        u.write(0x08, 4, fl);
        u.write(0x04, 2, 0x04); // IOC interrupts
        u.0.lock().unwrap().run_frame(); // without RS: drive frames by hand
        // The 18-byte answer was short for the 64-byte TD: the queue stops.
        assert_eq!(r(td1 + 4) & (TD_ACTIVE | 0x7FF), 17);
        assert_eq!(r(qh + 4) & !0xF, td1, "queue halted on the short packet");
        let mut d = [0u8; 18];
        mem.read(buf as u64 + 0x100, &mut d);
        assert_eq!(&d[..4], &[18, 1, 0x10, 0x01]);
        // The driver moves the queue on to the status stage.
        w(qh + 4, td2);
        u.0.lock().unwrap().run_frame();
        assert_eq!(r(td2 + 4) & TD_ACTIVE, 0);
        assert_eq!(r(qh + 4), LINK_TERMINATE);
        assert_eq!(u.read(0x02, 2) & 1, 1, "USBINT");
        u.write(0x02, 2, 1);
        assert_eq!(u.read(0x02, 2) & 1, 0);

        // A TD for an address nobody has times out.
        w(td0 + 4, TD_ACTIVE | TD_ERRORS);
        w(td0 + 8, token(0x69, 8, 1) | 7 << 8);
        w(qh + 4, td0);
        u.0.lock().unwrap().run_frame();
        assert_ne!(r(td0 + 4) & TD_TIMEOUT, 0);
        assert_eq!(u.read(0x02, 2) & 2, 2, "error interrupt status");
    }

    /// A driver that lets go of the controller closes the interrupt gate in
    /// configuration space: a transfer completing later must not leave the
    /// shared line asserted, with nobody to release it.
    #[test]
    fn interrupt_gate() {
        let gate = UhciGate::default();
        let mut pci = PciBus::new(
            vec![(1, 2, piix3_uhci(Default::default(), &gate))],
            Default::default(),
        );
        let mut config = |reg: u32, v: u32| {
            pci.write(0, 4, 0x8000_0000 | 1 << 11 | 2 << 8 | reg);
            pci.write(4, 2, v);
        };
        let chipset = ChipsetHandle::new();
        let irq = PciIrq::new(PirqRouting::default(), chipset.clone(), 1, 3);
        let mem = Arc::new(GuestMemory::new(2).unwrap());
        let u = Uhci::new(mem, irq, gate.clone(), Arc::default(), [None, None]);
        let mut s = u.0.lock().unwrap();
        s.intr = 0x0F;
        (s.status2, s.sts) = (1, STS_USBINT);
        let mut asserted = || {
            s.tick(Instant::now());
            s.irq.asserted()
        };
        config(0xC0, 0x2000);
        assert!(asserted());
        config(0xC0, 0);
        assert!(!asserted());
        config(0xC0, 0x2000);
        assert!(asserted());

        // Windows takes the bus away from a running controller: it must not
        // read a schedule that is no longer there, and report errors.
        (s.status2, s.sts) = (0, 0);
        s.cmd = CMD_RS;
        let (fl, td) = (0x10000u32, 0x11000u32);
        s.flbase = fl;
        for i in 0..1024 {
            s.write32(fl + i * 4, td);
        }
        s.write32(td, LINK_TERMINATE);
        s.write32(td + 4, TD_ACTIVE | TD_ERRORS);
        s.write32(td + 8, 0x69 | 7 << 8); // IN from an absent device
        let mut frames = || {
            s.last_frame = Instant::now() - Duration::from_millis(5);
            s.tick(Instant::now());
            s.irq.asserted()
        };
        config(0x04, 0x00);
        assert!(!gate.bus_master());
        assert!(!frames());
        config(0x04, 0x05);
        assert!(frames(), "the error is reported once it runs");
    }

    /// Windows suspends an idle tablet, then the controller: moving the
    /// pointer wakes both.
    #[test]
    fn suspend_and_remote_wakeup() {
        let input = TabletHandle::default();
        let mut tablet = Tablet::new(input.clone());
        let mut feature = |request: u8| {
            let mut setup = [0x00, request, 1, 0, 0, 0, 0, 0];
            tablet.transfer(super::super::PID_SETUP, 0, &mut setup);
            tablet.transfer(super::super::PID_IN, 0, &mut []);
            let mut setup = [0x80, 0, 0, 0, 0, 0, 2, 0];
            tablet.transfer(super::super::PID_SETUP, 0, &mut setup);
            let mut status = [0u8; 2];
            tablet.transfer(super::super::PID_IN, 0, &mut status);
            status[0]
        };
        assert_eq!(feature(3), 2, "remote wakeup allowed");
        assert_eq!(feature(1), 0);
        assert_eq!(feature(3), 2);

        let irq = PciIrq::new(PirqRouting::default(), ChipsetHandle::new(), 1, 3);
        let mem = Arc::new(GuestMemory::new(2).unwrap());
        let mut u = Uhci::new(
            mem,
            irq,
            UhciGate::default(),
            Arc::default(),
            [Some(Box::new(tablet)), None],
        );
        let tick = |u: &Uhci| u.0.lock().unwrap().tick(Instant::now());
        // Reset has cleared the permission: enumerate again, as a host does.
        u.write(0x10, 2, 0x0004);
        {
            let mut s = u.0.lock().unwrap();
            let d = s.ports[0].device.as_mut().unwrap();
            let mut setup = [0x00, 3, 1, 0, 0, 0, 0, 0];
            d.transfer(super::super::PID_SETUP, 0, &mut setup);
            d.transfer(super::super::PID_IN, 0, &mut []);
        }
        u.write(0x04, 2, 0x0F);
        u.write(0x10, 2, 0x1085);
        assert!(u.0.lock().unwrap().device(0).is_none(), "suspended");
        u.write(0x00, 2, 0x0088);
        tick(&u);
        assert_eq!(u.read(0x02, 2) & 0x04, 0, "nothing to report");

        input.update(100, 100, 0, 0);
        tick(&u);
        assert_eq!(u.read(0x02, 2) & 0x04, 0x04, "resume interrupt");
        assert!(u.0.lock().unwrap().irq.asserted());
        assert_eq!(u.read(0x10, 2) & 0x40, 0x40, "resume on the port");
        // The driver acknowledges once, and is not interrupted again.
        u.write(0x02, 2, 0x04);
        tick(&u);
        assert!(!u.0.lock().unwrap().irq.asserted());
        u.write(0x00, 2, 0x0080);
        u.write(0x00, 2, 0x0081);
        u.write(0x10, 2, 0x10C5);
        u.write(0x10, 2, 0x0085);
        assert!(u.0.lock().unwrap().device(0).is_some());
        assert_eq!(u.read(0x10, 2) & 0x1040, 0);
    }

    /// Windows gives up on a controller whose frame counter stands still
    /// when it has just been started.
    #[test]
    fn frame_counter_moves_at_once() {
        let irq = PciIrq::new(PirqRouting::default(), ChipsetHandle::new(), 1, 3);
        let mem = Arc::new(GuestMemory::new(2).unwrap());
        for i in 0..1024u64 {
            mem.write(0x10_0000 + i * 4, &LINK_TERMINATE.to_le_bytes());
        }
        let mut u = Uhci::new(mem, irq, UhciGate::default(), Arc::default(), [None, None]);
        u.write(0x08, 4, 0x10_0000);
        for _ in 0..20 {
            u.write(0x00, 2, 0x0080);
            u.write(0x06, 2, 0x0401);
            u.write(0x00, 2, 0x0081);
            assert_eq!(u.read(0x02, 2) & 0x20, 0, "running");
            std::thread::sleep(Duration::from_millis(2));
            assert_ne!(u.read(0x06, 2), 0x0401);
        }
    }
}
