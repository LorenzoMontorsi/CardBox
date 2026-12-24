//! State shared between the vCPU thread, the timer thread and devices that
//! raise interrupts asynchronously (keyboard input from the UI).

use super::PortDevice;
use super::pic::DualPic;
use super::pit::Pit;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub struct Chipset {
    pub pic: DualPic,
    pub pit: Pit,
    /// Port 0x61 bits 0-3 (PIT gate 2, speaker, parity/check enables).
    port61: u8,
    start: Instant,
}

impl Chipset {
    /// Raises IRQ0 if the PIT has fired.
    pub fn update_timers(&mut self, now: Instant) {
        // One tick at a time: the next one is raised once the guest has
        // taken the previous interrupt (an edge on a latched IRR is lost).
        if !self.pic.requested(0) && self.pit.tick(now) {
            self.pic.pulse(0);
        }
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        if self.pic.requested(0) {
            return None; // waiting for the guest to take IRQ0
        }
        self.pit.next_deadline()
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
                pit: Pit::new(),
                port61: 0,
                start: Instant::now(),
            }),
            Condvar::new(),
        )))
    }

    pub fn lock(&self) -> MutexGuard<'_, Chipset> {
        self.0.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Edge-triggered interrupt request from a device.
    pub fn pulse_irq(&self, irq: u8) {
        self.lock().pic.pulse(irq);
        self.0.1.notify_all();
    }

    pub fn set_irq(&self, irq: u8, level: bool) {
        self.lock().pic.set_irq(irq, level);
        self.0.1.notify_all();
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
