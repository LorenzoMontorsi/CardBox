//! Intel 8259A programmable interrupt controllers (master + slave on IRQ2).

#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
struct Pic {
    irr: u8,
    isr: u8,
    imr: u8,
    /// Level of each input line, for edge detection.
    lines: u8,
    elcr: u8,
    base: u8,
    init_state: u8,
    icw4: bool,
    single: bool,
    auto_eoi: bool,
    rotate_on_aeoi: bool,
    read_isr: bool,
    poll: bool,
    special_mask: bool,
    special_fully_nested: bool,
    priority_add: u8,
}

impl Pic {
    fn set_line(&mut self, irq: u8, level: bool) {
        let m = 1 << irq;
        if self.elcr & m != 0 {
            // Level triggered: IRR follows the line.
            if level { self.irr |= m } else { self.irr &= !m }
        } else if level && self.lines & m == 0 {
            self.irr |= m;
        }
        if level {
            self.lines |= m
        } else {
            self.lines &= !m
        }
    }

    /// Highest priority bit in `mask`, honoring rotation.
    fn priority(&self, mask: u8) -> Option<u8> {
        (0..8).find(|p| mask & (1 << ((p + self.priority_add) & 7)) != 0)
    }

    /// IRQ the PIC would raise now, if any.
    fn pending(&self) -> Option<u8> {
        let p = self.priority(self.irr & !self.imr)?;
        let mut isr = self.isr;
        if self.special_mask {
            isr &= !self.imr;
        }
        if self.special_fully_nested {
            isr &= !(1 << 2);
        }
        if let Some(cur) = self.priority(isr) {
            if cur <= p {
                return None;
            }
        }
        Some((p + self.priority_add) & 7)
    }

    fn ack(&mut self, irq: u8) {
        let m = 1 << irq;
        if self.auto_eoi {
            if self.rotate_on_aeoi {
                self.priority_add = (irq + 1) & 7;
            }
        } else {
            self.isr |= m;
        }
        if self.elcr & m == 0 {
            self.irr &= !m;
        }
    }

    fn reset(&mut self) {
        let elcr = self.elcr;
        *self = Pic {
            elcr,
            ..Default::default()
        };
    }

    fn write_command(&mut self, v: u8) {
        if v & 0x10 != 0 {
            // ICW1
            self.reset();
            self.init_state = 1;
            self.icw4 = v & 1 != 0;
            self.single = v & 2 != 0;
        } else if v & 0x08 != 0 {
            // OCW3
            if v & 0x04 != 0 {
                self.poll = true;
            }
            if v & 0x02 != 0 {
                self.read_isr = v & 1 != 0;
            }
            if v & 0x40 != 0 {
                self.special_mask = v & 0x20 != 0;
            }
        } else {
            // OCW2
            match v >> 5 {
                0 => self.rotate_on_aeoi = false,
                4 => self.rotate_on_aeoi = true,
                1 | 5 => {
                    if let Some(p) = self.priority(self.isr) {
                        let irq = (p + self.priority_add) & 7;
                        self.isr &= !(1 << irq);
                        if v >> 5 == 5 {
                            self.priority_add = (irq + 1) & 7;
                        }
                    }
                }
                3 => self.isr &= !(1 << (v & 7)),
                7 => {
                    self.isr &= !(1 << (v & 7));
                    self.priority_add = ((v & 7) + 1) & 7;
                }
                6 => self.priority_add = ((v & 7) + 1) & 7,
                _ => {}
            }
        }
    }

    fn write_data(&mut self, v: u8) {
        match self.init_state {
            0 => self.imr = v,
            1 => {
                self.base = v & 0xF8;
                self.init_state = if self.single {
                    if self.icw4 { 3 } else { 0 }
                } else {
                    2
                };
            }
            2 => self.init_state = if self.icw4 { 3 } else { 0 },
            _ => {
                self.auto_eoi = v & 0x02 != 0;
                self.special_fully_nested = v & 0x10 != 0;
                self.init_state = 0;
            }
        }
    }

    fn read_command(&mut self) -> u8 {
        if self.poll {
            self.poll = false;
            return match self.pending() {
                Some(irq) => {
                    self.ack(irq);
                    0x80 | irq
                }
                None => 0,
            };
        }
        if self.read_isr { self.isr } else { self.irr }
    }
}

/// The two cascaded PICs of a PC (IRQ 0-7 master, 8-15 slave).
#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct DualPic {
    master: Pic,
    slave: Pic,
}

impl DualPic {
    pub fn new() -> Self {
        Self::default()
    }

    fn update_cascade(&mut self) {
        let level = self.slave.pending().is_some();
        // The cascade input behaves as a level-triggered line.
        let m = 1 << 2;
        if level {
            self.master.irr |= m
        } else {
            self.master.irr &= !m
        }
    }

    pub fn set_irq(&mut self, irq: u8, level: bool) {
        match irq {
            0..=7 => self.master.set_line(irq, level),
            8..=15 => self.slave.set_line(irq - 8, level),
            _ => {}
        }
        self.update_cascade();
    }

    /// Raises and lowers an edge-triggered line.
    pub fn pulse(&mut self, irq: u8) {
        self.set_irq(irq, true);
        self.set_irq(irq, false);
    }

    /// Whether `irq` is latched in the request register (not yet taken).
    /// The IRQ is masked in the PIC (the guest routes it elsewhere, e.g.
    /// through the I/O APIC).
    pub fn masked(&self, irq: u8) -> bool {
        if irq < 8 {
            self.master.imr & (1 << irq) != 0
        } else {
            self.slave.imr & (1 << (irq - 8)) != 0 || self.master.imr & 4 != 0
        }
    }

    pub fn requested(&self, irq: u8) -> bool {
        if irq < 8 {
            self.master.irr & (1 << irq) != 0
        } else {
            self.slave.irr & (1 << (irq - 8)) != 0
        }
    }

    pub fn has_interrupt(&self) -> bool {
        self.master.pending().is_some()
    }

    /// INTA cycle: returns the vector to deliver.
    pub fn acknowledge(&mut self) -> Option<u8> {
        let irq = self.master.pending()?;
        self.master.ack(irq);
        let vector = if irq == 2 {
            match self.slave.pending() {
                Some(s) => {
                    self.slave.ack(s);
                    self.slave.base + s
                }
                None => self.slave.base + 7, // spurious
            }
        } else {
            self.master.base + irq
        };
        self.update_cascade();
        Some(vector)
    }

    /// Port access; `port` is the absolute I/O port.
    pub fn read(&mut self, port: u16) -> u8 {
        let r = match port {
            0x20 => self.master.read_command(),
            0x21 => self.master.imr,
            0xA0 => self.slave.read_command(),
            0xA1 => self.slave.imr,
            0x4D0 => self.master.elcr,
            0x4D1 => self.slave.elcr,
            _ => 0xFF,
        };
        self.update_cascade();
        r
    }

    pub fn write(&mut self, port: u16, v: u8) {
        match port {
            0x20 => self.master.write_command(v),
            0x21 => self.master.write_data(v),
            0xA0 => self.slave.write_command(v),
            0xA1 => self.slave.write_data(v),
            0x4D0 => self.master.elcr = v & 0xF8,
            0x4D1 => self.slave.elcr = v & 0xDE,
            _ => {}
        }
        self.update_cascade();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init(p: &mut DualPic) {
        // Standard BIOS programming: vectors 0x08 and 0x70.
        for (port, v) in [
            (0x20, 0x11),
            (0x21, 0x08),
            (0x21, 0x04),
            (0x21, 0x01),
            (0xA0, 0x11),
            (0xA1, 0x70),
            (0xA1, 0x02),
            (0xA1, 0x01),
        ] {
            p.write(port, v);
        }
        p.write(0x21, 0);
        p.write(0xA1, 0);
    }

    #[test]
    fn master_slave_priority_and_eoi() {
        let mut p = DualPic::new();
        init(&mut p);
        p.pulse(1);
        p.pulse(14);
        assert_eq!(p.acknowledge(), Some(0x09));
        // IRQ14 arrives via IRQ2, which has lower priority than in-service IRQ1.
        assert!(!p.has_interrupt());
        p.write(0x20, 0x20); // EOI
        assert_eq!(p.acknowledge(), Some(0x76));
        assert!(!p.has_interrupt());
        p.write(0xA0, 0x20);
        p.write(0x20, 0x20);
        p.write(0x21, 0x01); // mask IRQ0
        p.pulse(0);
        assert!(!p.has_interrupt());
        p.write(0x21, 0x00);
        assert_eq!(p.acknowledge(), Some(0x08));
    }

    #[test]
    fn edge_needs_new_edge() {
        let mut p = DualPic::new();
        init(&mut p);
        p.set_irq(4, true);
        assert_eq!(p.acknowledge(), Some(0x0C));
        p.write(0x20, 0x20);
        assert!(!p.has_interrupt(), "line still high, no new edge");
        p.set_irq(4, false);
        p.set_irq(4, true);
        assert!(p.has_interrupt());
    }
}
