//! State shared between the vCPU thread, the timer thread and devices that
//! raise interrupts asynchronously (keyboard input from the UI).

use super::PortDevice;
use super::ioapic::{ApicSink, IoApic};
use super::pic::DualPic;
use super::pit::Pit;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// The periodic interrupt of the MC146818 RTC (IRQ8). Windows 7 and earlier
/// drive the system clock from it (`HalpInitializeClock`), so
/// [`crate::devices::cmos`] forwards the rate (register A) and the enable
/// (register B bit 6, PIE) here, and the chipset's timer loop raises IRQ8 like
/// the PIT raises IRQ0. Without it those guests bugcheck 0x5C at boot.
#[derive(Clone)]
struct RtcTimer {
    /// Register B bit 6 (PIE): the periodic interrupt is on.
    enabled: bool,
    /// The period from register A's rate, or None when the rate is 0.
    period: Option<Duration>,
    /// When the next interrupt is due.
    next: Option<Instant>,
    /// Register C flags (IRQF|PF) are pending until the guest reads them.
    flag: bool,
}

impl RtcTimer {
    /// The default register A (0x26) selects 1024 Hz.
    fn new() -> Self {
        RtcTimer {
            enabled: false,
            period: Self::period_of(0x26),
            next: None,
            flag: false,
        }
    }

    /// The period of register A's rate select (bits 3:0): 32768 >> (rate-1) Hz.
    fn period_of(reg_a: u8) -> Option<Duration> {
        let rate = (reg_a & 0x0F) as u32;
        if rate == 0 {
            return None;
        }
        let hz = 32_768u32 >> (rate - 1);
        (hz != 0).then(|| Duration::from_nanos(1_000_000_000 / hz as u64))
    }

    fn reschedule(&mut self, now: Instant) {
        self.next = match (self.enabled, self.period) {
            (true, Some(p)) => Some(now + p),
            _ => None,
        };
    }

    fn set_rate(&mut self, reg_a: u8, now: Instant) {
        self.period = Self::period_of(reg_a);
        self.reschedule(now);
    }

    fn set_enabled(&mut self, on: bool, now: Instant) {
        self.enabled = on;
        self.reschedule(now);
    }

    /// Advances one period; returns true when IRQ8 must be raised. Call again
    /// to deliver ticks that are still overdue.
    fn tick(&mut self, now: Instant) -> bool {
        let (Some(due), Some(p)) = (self.next, self.period) else {
            return false;
        };
        if !self.enabled || now < due {
            return false;
        }
        let p = p.max(Duration::from_micros(100));
        let mut next = due + p;
        if now.saturating_duration_since(next) > p * 100 {
            next = now + p; // far behind (host busy, IRQ8 masked): drop the backlog
        }
        self.next = Some(next);
        self.flag = true;
        true
    }

    /// Reads register C: the pending flags (IRQF|PF), then clears them.
    fn read_c(&mut self) -> u8 {
        if std::mem::take(&mut self.flag) { 0xC0 } else { 0 }
    }
}

pub struct Chipset {
    pub pic: DualPic,
    /// Present when the hypervisor emulates the local APIC.
    pub ioapic: Option<IoApic>,
    pub pit: Pit,
    rtc: RtcTimer,
    /// Port 0x61 bits 0-3 (PIT gate 2, speaker, parity/check enables).
    port61: u8,
    /// PCI pins asserted on each I/O APIC input (wired-OR).
    pci_lines: [u8; 24],
    start: Instant,
    /// Since when the machine is paused: the timers stand still.
    paused: Option<Instant>,
}

impl Chipset {
    /// Drives ISA interrupt line `irq` on the PIC and the I/O APIC.
    pub fn set_irq(&mut self, irq: u8, level: bool) {
        self.pic.set_irq(irq, level);
        if let Some(io) = &mut self.ioapic {
            io.set_line(irq as usize, level);
            if irq == 0 {
                io.set_line(2, level); // ACPI/MP interrupt source override
            }
        }
    }

    pub fn pulse(&mut self, irq: u8) {
        self.set_irq(irq, true);
        self.set_irq(irq, false);
    }

    /// A PCI interrupt pin (shareable, level-triggered, active low on the
    /// wire) asserted or released: `pic` is the ISA IRQ the PIIX3 steers
    /// it to, if any, `gsi` the I/O APIC input.
    pub fn set_pci_irq(&mut self, pic: Option<u8>, gsi: u8, asserted: bool) {
        let g = gsi as usize % self.pci_lines.len();
        if asserted {
            self.pci_lines[g] += 1;
        } else {
            self.pci_lines[g] = self.pci_lines[g].saturating_sub(1);
        }
        let any = self.pci_lines[g] > 0;
        if let Some(irq) = pic {
            self.pic.set_irq(irq, any);
        }
        if let Some(io) = &mut self.ioapic {
            io.set_line(g, any);
        }
    }

    /// The PIC or the local APIC still holds an IRQ0 the guest has not
    /// taken.
    fn irq0_waiting(&self) -> bool {
        (self.pic.requested(0) && !self.pic.masked(0))
            || self
                .ioapic
                .as_ref()
                .is_some_and(|io| io.pin_pending(0) || io.pin_pending(2))
    }

    /// The PIC or the local APIC still holds an IRQ8 (RTC) the guest has not
    /// taken.
    fn irq8_waiting(&self) -> bool {
        (self.pic.requested(8) && !self.pic.masked(8))
            || self.ioapic.as_ref().is_some_and(|io| io.pin_pending(8))
    }

    /// Raises IRQ0 if the PIT has fired, and IRQ8 if the RTC has.
    pub fn update_timers(&mut self, now: Instant) {
        if self.paused.is_some() {
            return;
        }
        // One tick at a time: the next one is raised once the guest has
        // taken the previous interrupt (an edge on a latched IRR is lost).
        if !self.irq0_waiting() && self.pit.tick(now) {
            self.pulse(0);
        }
        if !self.irq8_waiting() && self.rtc.tick(now) {
            self.pulse(8);
        }
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        if self.paused.is_some() {
            return None;
        }
        // Each timer is ignored while the guest has not taken its interrupt.
        let pit = (!self.irq0_waiting()).then(|| self.pit.next_deadline()).flatten();
        let rtc = (!self.irq8_waiting()).then_some(self.rtc.next).flatten();
        match (pit, rtc) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

#[derive(Clone)]
pub struct ChipsetHandle(Arc<(Mutex<Chipset>, Condvar)>);

impl Default for ChipsetHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl ChipsetHandle {
    pub fn new() -> Self {
        ChipsetHandle(Arc::new((
            Mutex::new(Chipset {
                pic: DualPic::new(),
                ioapic: None,
                pit: Pit::new(),
                rtc: RtcTimer::new(),
                port61: 0,
                pci_lines: [0; 24],
                start: Instant::now(),
                paused: None,
            }),
            Condvar::new(),
        )))
    }

    pub fn lock(&self) -> MutexGuard<'_, Chipset> {
        self.0.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Adds the I/O APIC; its messages go to `sink`.
    pub fn attach_ioapic(&self, sink: ApicSink) {
        let mut io = IoApic::new(sink);
        io.set_paced(0);
        io.set_paced(2);
        io.set_paced(8); // the RTC periodic interrupt, like the PIT on IRQ0
        self.lock().ioapic = Some(io);
    }

    /// Edge-triggered interrupt request from a device.
    pub fn pulse_irq(&self, irq: u8) {
        self.lock().pulse(irq);
        self.0.1.notify_all();
    }

    pub fn set_irq(&self, irq: u8, level: bool) {
        self.lock().set_irq(irq, level);
        self.0.1.notify_all();
    }

    pub fn set_pci_irq(&self, pic: Option<u8>, gsi: u8, asserted: bool) {
        self.lock().set_pci_irq(pic, gsi, asserted);
        self.0.1.notify_all();
    }

    /// RTC register A was written: the periodic rate (bits 3:0).
    pub fn rtc_write_a(&self, value: u8) {
        self.lock().rtc.set_rate(value, Instant::now());
        self.notify(); // a sooner deadline may apply
    }

    /// RTC register B was written: `pie` is the periodic-interrupt-enable bit.
    pub fn rtc_set_pie(&self, pie: bool) {
        self.lock().rtc.set_enabled(pie, Instant::now());
        self.notify();
    }

    /// Reads and clears RTC register C (the interrupt flags), which the guest's
    /// handler reads to acknowledge the periodic interrupt.
    pub fn rtc_read_c(&self) -> u8 {
        self.lock().rtc.read_c()
    }

    /// Stops the timers since a moment, until [`PortDevice::paused_for`].
    pub fn pause(&self, since: Instant) {
        self.lock().paused = Some(since);
        self.notify();
    }

    /// Wakes threads blocked in [`ChipsetHandle::wait`].
    pub fn notify(&self) {
        self.0.1.notify_all();
    }

    /// Updates the timers and reports whether an interrupt is pending.
    pub fn interrupt_pending(&self) -> bool {
        let mut c = self.lock();
        c.update_timers(Instant::now());
        c.pic.has_interrupt()
    }

    pub fn acknowledge(&self) -> Option<u8> {
        let mut c = self.lock();
        c.update_timers(Instant::now());
        c.pic.acknowledge()
    }

    /// Blocks until an interrupt is pending, `stop()` is true, or `max`
    /// elapses.
    pub fn wait(&self, max: Duration, stop: impl Fn() -> bool) {
        let limit = Instant::now() + max;
        let mut c = self.lock();
        loop {
            let now = Instant::now();
            c.update_timers(now);
            if c.pic.has_interrupt() || stop() || now >= limit {
                return;
            }
            let until = c.next_deadline().map_or(limit, |d| d.min(limit));
            let timeout = until
                .saturating_duration_since(now)
                .max(Duration::from_micros(50));
            c = self
                .0
                .1
                .wait_timeout(c, timeout)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

/// PIC (0x20-0x21, 0xA0-0xA1, 0x4D0-0x4D1), PIT (0x40-0x43) and port 0x61.
/// Mapped with absolute port numbers as offsets.
pub struct ChipsetPorts(pub ChipsetHandle);

impl PortDevice for ChipsetPorts {
    fn save(&mut self, w: &mut crate::state::StateWriter) {
        let c = self.0.lock();
        w.put(&c.pic);
        c.pit.save(w);
        w.put(&c.ioapic.is_some());
        if let Some(io) = &c.ioapic {
            io.save(w);
        }
        // RTC periodic timer.
        w.put(&c.rtc.enabled);
        w.put(&c.rtc.period.map_or(0u64, |p| p.as_nanos() as u64));
        w.opt_time(c.rtc.next);
        w.put(&c.rtc.flag);
        crate::save_fields!(w, c; port61, pci_lines);
        w.time(c.start);
    }

    fn load(&mut self, r: &mut crate::state::StateReader) -> crate::Result<()> {
        let mut c = self.0.lock();
        c.pic = r.get()?;
        c.pit.load(r)?;
        let had_ioapic: bool = r.get()?;
        match (&mut c.ioapic, had_ioapic) {
            (Some(io), true) => io.load(r)?,
            (None, false) => {}
            _ => {
                return Err(crate::VmmError::State(
                    "the saved state was made with a different interrupt controller".into(),
                ));
            }
        }
        // RTC periodic timer.
        c.rtc.enabled = r.get()?;
        let rtc_nanos: u64 = r.get()?;
        c.rtc.period = (rtc_nanos != 0).then(|| Duration::from_nanos(rtc_nanos));
        c.rtc.next = r.opt_time()?;
        c.rtc.flag = r.get()?;
        crate::load_fields!(r, c; port61, pci_lines);
        c.start = r.time()?;
        drop(c);
        self.0.notify();
        Ok(())
    }

    fn paused_for(&mut self, time: Duration) {
        let mut c = self.0.lock();
        c.pit.paused_for(time);
        c.rtc.next = c.rtc.next.map(|t| t + time);
        c.start += time;
        c.paused = None;
        drop(c);
        self.0.notify();
    }

    fn read(&mut self, port: u16, _: u8) -> u32 {
        let now = Instant::now();
        let mut c = self.0.lock();
        let v = match port {
            0x20 | 0x21 | 0xA0 | 0xA1 | 0x4D0 | 0x4D1 => c.pic.read(port),
            0x40..=0x43 => c.pit.read(port, now),
            0x61 => {
                // Bit 4 toggles every ~15 us (DRAM refresh), bit 5 is OUT2.
                let refresh = ((now - c.start).as_nanos() / 15_085) as u8 & 1;
                let out2 = c.pit.out2(now) as u8;
                (c.port61 & 0x0F) | refresh << 4 | out2 << 5
            }
            _ => 0xFF,
        };
        v as u32
    }

    fn write(&mut self, port: u16, _: u8, value: u32) {
        let now = Instant::now();
        let v = value as u8;
        let mut c = self.0.lock();
        match port {
            0x20 | 0x21 | 0xA0 | 0xA1 | 0x4D0 | 0x4D1 => c.pic.write(port, v),
            0x40..=0x43 => c.pit.write(port, v, now),
            0x61 => {
                c.port61 = v & 0x0F;
                c.pit.set_gate2(v & 1 != 0, now);
            }
            _ => {}
        }
        drop(c);
        // A newly programmed timer may have an earlier deadline.
        self.0.notify();
    }
}
