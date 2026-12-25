//! Intel 8254 programmable interval timer, driven by host time.

use std::time::{Duration, Instant};

/// Overdue timer ticks caught up instead of dropped.
const MAX_TICK_BACKLOG: u32 = 50;

pub const PIT_HZ: u64 = 1_193_182;

fn ticks_to_duration(t: u64) -> Duration {
    Duration::from_nanos(t.saturating_mul(1_000_000_000) / PIT_HZ)
}

#[derive(Clone)]
struct Channel {
    reload: u32,
    mode: u8,
    access: u8,
    bcd: bool,
    load_time: Instant,
    /// The count has been written but not yet loaded.
    null_count: bool,
    write_hi_next: bool,
    write_lo: u8,
    read_hi_next: bool,
    latched: Option<u16>,
    status_latched: Option<u8>,
    gate: bool,
    /// When the next IRQ (channel 0) is due.
    next_irq: Option<Instant>,
    armed: bool,
}

impl Channel {
    fn new(now: Instant) -> Self {
        Channel {
            reload: 0x10000,
            mode: 3,
            access: 3,
            bcd: false,
            load_time: now,
            null_count: true,
            write_hi_next: false,
            write_lo: 0,
            read_hi_next: false,
            latched: None,
            status_latched: None,
            gate: true,
            next_irq: None,
            armed: false,
        }
    }

    fn elapsed_ticks(&self, now: Instant) -> u64 {
        let ns = now.saturating_duration_since(self.load_time).as_nanos() as u64;
        (ns as u128 * PIT_HZ as u128 / 1_000_000_000) as u64
    }

    fn count(&self, now: Instant) -> u16 {
        if !self.armed {
            return self.reload as u16;
        }
        let t = self.elapsed_ticks(now);
        let r = self.reload as u64;
        let c = match self.mode {
            2 => r - (t % r),
            3 => {
                // Counts down by two, twice per period.
                let half = (t * 2) % r;
                r - half
            }
            _ => (r.wrapping_sub(t)) & 0xFFFF,
        };
        c as u16
    }

    fn output(&self, now: Instant) -> bool {
        if !self.armed {
            return self.mode != 0;
        }
        let t = self.elapsed_ticks(now);
        let r = self.reload as u64;
        match self.mode {
            0 => t >= r,
            1 => t >= r,
            2 => (t % r) != r - 1,
            3 => (t % r) < r.div_ceil(2),
            4 | 5 => t != r,
            _ => true,
        }
    }

    fn arm(&mut self, now: Instant) {
        self.load_time = now;
        self.null_count = false;
        self.armed = true;
        self.next_irq = match self.mode {
            0 | 2 | 3 | 4 => Some(now + ticks_to_duration(self.reload as u64)),
            _ => None,
        };
    }

    fn period(&self) -> Duration {
        ticks_to_duration(self.reload as u64)
    }
}

#[derive(Clone)]
pub struct Pit {
    ch: [Channel; 3],
}

impl Pit {
    pub fn save(&self, w: &mut crate::state::StateWriter) {
        for c in &self.ch {
            crate::save_fields!(w, c; reload, mode, access, bcd, null_count, write_hi_next,
                write_lo, read_hi_next, latched, status_latched, gate, armed);
            w.time(c.load_time);
            w.opt_time(c.next_irq);
        }
    }

    pub fn load(&mut self, r: &mut crate::state::StateReader) -> crate::Result<()> {
        for c in &mut self.ch {
            crate::load_fields!(r, c; reload, mode, access, bcd, null_count, write_hi_next,
                write_lo, read_hi_next, latched, status_latched, gate, armed);
            c.load_time = r.time()?;
            c.next_irq = r.opt_time()?;
        }
        Ok(())
    }

    /// Moves the counters forward by a pause of the machine.
    pub fn paused_for(&mut self, time: Duration) {
        for c in &mut self.ch {
            c.load_time += time;
            c.next_irq = c.next_irq.map(|t| t + time);
        }
    }

    pub fn new() -> Self {
        let now = Instant::now();
        Pit {
            ch: [Channel::new(now), Channel::new(now), Channel::new(now)],
        }
    }

    /// Advances channel 0 by one period; returns true when IRQ0 must be
    /// raised. Call again to deliver ticks that are still overdue.
    pub fn tick(&mut self, now: Instant) -> bool {
        let c = &mut self.ch[0];
        let Some(due) = c.next_irq else { return false };
        if now < due {
            return false;
        }
        c.next_irq = match c.mode {
            2 | 3 => {
                let p = c.period().max(Duration::from_micros(50));
                let mut next = due + p;
                if now.saturating_duration_since(next) > p * MAX_TICK_BACKLOG {
                    // Far behind (host busy, IRQ0 masked): drop the backlog.
                    next = now + p;
                }
                // Otherwise missed ticks are delivered back to back, so a
                // guest counting timer interrupts (jiffies) keeps time.
                Some(next)
            }
            _ => None,
        };
        true
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.ch[0].next_irq
    }

    pub fn set_gate2(&mut self, gate: bool, now: Instant) {
        let c = &mut self.ch[2];
        if gate && !c.gate && c.armed {
            // Rising edge restarts modes 1, 5 and (re)triggers counting.
            c.load_time = now;
        }
        c.gate = gate;
    }

    pub fn out2(&self, now: Instant) -> bool {
        let c = &self.ch[2];
        if !c.gate && c.mode == 0 {
            return false;
        }
        c.output(now)
    }

    pub fn write(&mut self, port: u16, v: u8, now: Instant) {
        if port == 0x43 {
            let sel = (v >> 6) as usize;
            if sel == 3 {
                // Read-back command.
                for (i, c) in self.ch.iter_mut().enumerate() {
                    if v & (2 << i) == 0 {
                        continue;
                    }
                    if v & 0x20 == 0 && c.latched.is_none() {
                        c.latched = Some(c.count(now));
                        c.read_hi_next = false;
                    }
                    if v & 0x10 == 0 && c.status_latched.is_none() {
                        let out = c.output(now) as u8;
                        c.status_latched = Some(
                            out << 7
                                | (c.null_count as u8) << 6
                                | c.access << 4
                                | c.mode << 1
                                | c.bcd as u8,
                        );
                    }
                }
                return;
            }
            let c = &mut self.ch[sel];
            let access = (v >> 4) & 3;
            if access == 0 {
                if c.latched.is_none() {
                    c.latched = Some(c.count(now));
                    c.read_hi_next = false;
                }
                return;
            }
            c.access = access;
            c.mode = match (v >> 1) & 7 {
                6 => 2,
                7 => 3,
                m => m,
            };
            c.bcd = v & 1 != 0;
            c.write_hi_next = false;
            c.read_hi_next = false;
            c.null_count = true;
            c.armed = false;
            c.next_irq = None;
            return;
        }
        let idx = (port - 0x40) as usize;
        if idx > 2 {
            return;
        }
        let c = &mut self.ch[idx];
        let load = |c: &mut Channel, value: u16| {
            c.reload = if value == 0 { 0x10000 } else { value as u32 };
            c.arm(now);
        };
        match c.access {
            1 => load(c, v as u16),
            2 => load(c, (v as u16) << 8),
            _ => {
                if c.write_hi_next {
                    let value = c.write_lo as u16 | (v as u16) << 8;
                    c.write_hi_next = false;
                    load(c, value);
                } else {
                    c.write_lo = v;
                    c.write_hi_next = true;
                    if c.mode == 0 {
                        // Writing the first byte stops a mode 0 count.
                        c.armed = false;
                        c.next_irq = None;
                    }
                }
            }
        }
    }

    pub fn read(&mut self, port: u16, now: Instant) -> u8 {
        let idx = (port.wrapping_sub(0x40)) as usize;
        if idx > 2 {
            return 0xFF;
        }
        let c = &mut self.ch[idx];
        if let Some(s) = c.status_latched.take() {
            return s;
        }
        let value = c.latched.unwrap_or_else(|| c.count(now));
        let byte = match c.access {
            1 => {
                c.latched = None;
                value as u8
            }
            2 => {
                c.latched = None;
                (value >> 8) as u8
            }
            _ => {
                if c.read_hi_next {
                    c.read_hi_next = false;
                    c.latched = None;
                    (value >> 8) as u8
                } else {
                    c.read_hi_next = true;
                    value as u8
                }
            }
        };
        byte
    }
}

impl Default for Pit {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pause_does_not_move_the_counters() {
        let mut p = Pit::new();
        let t0 = Instant::now();
        p.ch[0].reload = 0x8000;
        p.ch[0].mode = 2;
        p.ch[0].arm(t0);
        let ms = Duration::from_millis;
        let (count, due) = (p.ch[0].count(t0 + ms(5)), p.next_deadline().unwrap());
        p.paused_for(ms(60_000));
        assert_eq!(p.ch[0].count(t0 + ms(60_005)), count);
        assert_eq!(p.next_deadline().unwrap(), due + ms(60_000));
    }

    #[test]
    fn periodic_irq0_and_counter() {
        let mut p = Pit::new();
        let t0 = Instant::now();
        p.write(0x43, 0x34, t0); // ch0, lo/hi, mode 2
        p.write(0x40, 0xA9, t0);
        p.write(0x40, 0x04, t0); // 1193 ticks = ~1 ms
        assert!(!p.tick(t0));
        assert!(p.tick(t0 + Duration::from_micros(1001)));
        assert!(!p.tick(t0 + Duration::from_micros(1500)));
        assert!(p.tick(t0 + Duration::from_micros(2002)));
        // Latch and read the counter: about half way at 0.5 ms.
        p.write(0x43, 0x00, t0 + Duration::from_micros(500));
        let lo = p.read(0x40, t0) as u16;
        let hi = p.read(0x40, t0) as u16;
        let c = lo | hi << 8;
        assert!((550..650).contains(&c), "{c}");
    }

    #[test]
    fn channel2_one_shot_via_gate() {
        let mut p = Pit::new();
        let t0 = Instant::now();
        p.set_gate2(false, t0);
        p.write(0x43, 0xB0, t0); // ch2, lo/hi, mode 0
        p.write(0x42, 0xFF, t0);
        p.write(0x42, 0xFF, t0);
        p.set_gate2(true, t0);
        assert!(!p.out2(t0 + Duration::from_millis(10)));
        assert!(p.out2(t0 + Duration::from_millis(60)));
    }
}
