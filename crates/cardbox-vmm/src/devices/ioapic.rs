//! I/O APIC (82093AA compatible) at 0xFEC00000.
//!
//! Interrupt lines come from the same sources as the 8259 PIC: ISA IRQ n
//! drives pin n, and the PIT (IRQ 0) also drives pin 2, where the ACPI
//! interrupt source override and most firmware tables place it. Each pin's
//! redirection entry turns it into a message for the local APIC, which the
//! hypervisor emulates: the message goes out through an [`ApicSink`].

use std::sync::Arc;
use std::time::{Duration, Instant};

pub const IOAPIC_BASE: u64 = 0xFEC0_0000;
pub const IOAPIC_SIZE: u64 = 0x20;
pub const PINS: usize = 24;

/// An interrupt message for the local APIC(s).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApicMessage {
    pub vector: u8,
    /// 0 fixed, 1 lowest priority, 2 SMI, 4 NMI, 5 INIT, 7 ExtINT.
    pub delivery_mode: u8,
    /// Physical APIC ID, or logical destination mask.
    pub destination: u8,
    pub logical: bool,
    pub level_triggered: bool,
}

/// The local APIC as the I/O APIC sees it; callable from any thread.
pub trait LocalApic: Send + Sync {
    fn deliver(&self, msg: ApicMessage);
    /// The redirection entry of `pin` changed: `msg` is what an edge on it
    /// sends now (None while masked). For backends that must know which
    /// vectors are level-triggered to report their EOI (KVM).
    fn route_changed(&self, _pin: usize, _msg: Option<ApicMessage>) {}
}

pub type ApicSink = Arc<dyn LocalApic>;

const MASKED: u64 = 1 << 16;
const LEVEL: u64 = 1 << 15;
const REMOTE_IRR: u64 = 1 << 14;

pub struct IoApic {
    id: u8,
    select: u8,
    redirect: [u64; PINS],
    /// Input lines asserted by their devices.
    lines: u32,
    /// Pins whose edges must not merge in the local APIC (the timer): they
    /// are sent as level-triggered so that the guest's EOI is reported, and
    /// the next edge waits for it.
    paced: u32,
    in_flight: [Option<Instant>; PINS],
    sink: ApicSink,
}

/// An EOI that never comes (guest stopped handling the vector) does not
/// stop the timer forever.
const IN_FLIGHT_TIMEOUT: Duration = Duration::from_millis(50);

impl IoApic {
    pub fn save(&self, w: &mut crate::state::StateWriter) {
        crate::save_fields!(w, self; id, select, redirect, lines, paced);
        for t in self.in_flight {
            w.opt_time(t);
        }
    }

    pub fn load(&mut self, r: &mut crate::state::StateReader) -> crate::Result<()> {
        crate::load_fields!(r, self; id, select, redirect, lines, paced);
        for t in &mut self.in_flight {
            *t = r.opt_time()?;
        }
        // The in-kernel local APIC (KVM) learns the routes again.
        for pin in 0..PINS {
            self.sink.route_changed(pin, self.message(pin));
        }
        Ok(())
    }

    pub fn new(sink: ApicSink) -> Self {
        IoApic {
            id: 0,
            select: 0,
            redirect: [MASKED; PINS],
            lines: 0,
            paced: 0,
            in_flight: [None; PINS],
            sink,
        }
    }

    /// Paces `pin` (see `paced`).
    pub fn set_paced(&mut self, pin: usize) {
        self.paced |= 1 << pin;
        self.sink.route_changed(pin, self.message(pin));
    }

    /// The message an edge on `pin` sends, or None if the pin is masked.
    fn message(&self, pin: usize) -> Option<ApicMessage> {
        let e = self.redirect[pin];
        if e & MASKED != 0 {
            return None;
        }
        let paced = self.paced & (1 << pin) != 0;
        Some(ApicMessage {
            vector: e as u8,
            delivery_mode: (e >> 8) as u8 & 7,
            destination: (e >> 56) as u8,
            logical: e & (1 << 11) != 0,
            level_triggered: e & LEVEL != 0 || paced,
        })
    }

    /// Asserts or releases input `pin`. The polarity bit of the redirection
    /// entry is ignored: guests clear it when they mask a pin, and a line
    /// released meanwhile would look asserted from then on.
    pub fn set_line(&mut self, pin: usize, asserted: bool) {
        if pin >= PINS {
            return;
        }
        let bit = 1u32 << pin;
        let was = self.lines & bit != 0;
        if asserted {
            self.lines |= bit;
        } else {
            self.lines &= !bit;
        }
        let entry = self.redirect[pin];
        if entry & LEVEL != 0 {
            if asserted {
                self.service(pin);
            }
        } else if asserted && !was {
            self.service(pin);
        }
    }

    pub fn pulse(&mut self, pin: usize) {
        self.set_line(pin, true);
        self.set_line(pin, false);
    }

    /// Sends the pin's message if it is unmasked (and, for level-triggered
    /// pins, not already waiting for an EOI).
    fn service(&mut self, pin: usize) {
        let Some(msg) = self.message(pin) else {
            return;
        };
        let e = self.redirect[pin];
        if e & LEVEL != 0 {
            if e & REMOTE_IRR != 0 {
                return;
            }
            self.redirect[pin] |= REMOTE_IRR;
        } else if self.paced & (1 << pin) != 0 {
            self.in_flight[pin] = Some(Instant::now());
        }
        log::trace!("IOAPIC pin {pin}: {msg:?}");
        self.sink.deliver(msg);
    }

    /// The pin is routed (unmasked) and its last message still waits in
    /// the local APIC.
    pub fn pin_pending(&self, pin: usize) -> bool {
        self.redirect[pin] & MASKED == 0
            && self.in_flight[pin].is_some_and(|t| t.elapsed() < IN_FLIGHT_TIMEOUT)
    }

    /// End of interrupt from the local APIC for a level-triggered vector:
    /// clears Remote IRR and re-sends if the line is still asserted.
    pub fn eoi(&mut self, vector: u8) {
        for pin in 0..PINS {
            let e = self.redirect[pin];
            if e as u8 == vector {
                self.in_flight[pin] = None;
            }
            if e as u8 == vector && e & REMOTE_IRR != 0 {
                self.redirect[pin] &= !REMOTE_IRR;
                if e & LEVEL != 0 && self.lines & (1 << pin) != 0 {
                    self.service(pin);
                }
            }
        }
    }

    pub fn mmio_read(&mut self, offset: u64) -> u32 {
        match offset {
            0x00 => self.select as u32,
            0x10 => self.read_register(),
            _ => 0,
        }
    }

    pub fn mmio_write(&mut self, offset: u64, value: u32) {
        match offset {
            0x00 => self.select = value as u8,
            0x10 => self.write_register(value),
            _ => {}
        }
    }

    fn read_register(&self) -> u32 {
        match self.select {
            0x00 => (self.id as u32) << 24,
            0x01 => ((PINS as u32 - 1) << 16) | 0x11, // version 0x11
            0x02 => (self.id as u32) << 24,           // arbitration ID
            r @ 0x10..=0x3F => {
                let pin = (r as usize - 0x10) / 2;
                if pin >= PINS {
                    return 0;
                }
                let e = self.redirect[pin];
                if r & 1 == 0 {
                    e as u32
                } else {
                    (e >> 32) as u32
                }
            }
            _ => 0,
        }
    }

    fn write_register(&mut self, value: u32) {
        match self.select {
            0x00 => self.id = (value >> 24) as u8 & 0x0F,
            r @ 0x10..=0x3F => {
                let pin = (r as usize - 0x10) / 2;
                if pin >= PINS {
                    return;
                }
                let old = self.redirect[pin];
                let new = if r & 1 == 0 {
                    // Delivery status (12) and Remote IRR (14) are read-only.
                    let ro = (1 << 12) | REMOTE_IRR;
                    (old & !0xFFFF_FFFF) | (value as u64 & !ro) | (old & ro)
                } else {
                    (old & 0xFFFF_FFFF) | (value as u64) << 32
                };
                self.redirect[pin] = if new & LEVEL == 0 {
                    new & !REMOTE_IRR
                } else {
                    new
                };
                let route = |e: u64| e & (0xFF | 0x7 << 8 | 1 << 11 | LEVEL | MASKED | 0xFF << 56);
                if route(old) != route(new) {
                    self.sink.route_changed(pin, self.message(pin));
                }
                // Unmasking a level-triggered pin whose line is asserted.
                if old & MASKED != 0
                    && new & MASKED == 0
                    && new & LEVEL != 0
                    && self.lines & (1 << pin) != 0
                {
                    self.service(pin);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Recorder(Arc<Mutex<Vec<ApicMessage>>>);

    impl LocalApic for Recorder {
        fn deliver(&self, msg: ApicMessage) {
            self.0.lock().unwrap().push(msg);
        }
    }

    fn ioapic() -> (IoApic, Arc<Mutex<Vec<ApicMessage>>>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        (IoApic::new(Arc::new(Recorder(sent.clone()))), sent)
    }

    fn program(io: &mut IoApic, pin: u32, low: u32, high: u32) {
        io.mmio_write(0, 0x10 + 2 * pin);
        io.mmio_write(0x10, low);
        io.mmio_write(0, 0x11 + 2 * pin);
        io.mmio_write(0x10, high);
    }

    #[test]
    fn edge_and_level_delivery() {
        let (mut io, sent) = ioapic();
        io.mmio_write(0, 1);
        assert_eq!(io.mmio_read(0x10), 0x0017_0011);
        // Masked after reset: nothing is sent.
        io.pulse(2);
        assert!(sent.lock().unwrap().is_empty());

        program(&mut io, 2, 0x30, 0);
        io.pulse(2);
        io.pulse(2);
        assert_eq!(sent.lock().unwrap().len(), 2);
        assert_eq!(sent.lock().unwrap()[0].vector, 0x30);

        // Level-triggered, active high: one message until EOI.
        program(&mut io, 9, 0x8000 | 0x41, 1 << 24);
        io.set_line(9, true);
        io.set_line(9, true);
        assert_eq!(sent.lock().unwrap().len(), 3);
        let m = sent.lock().unwrap()[2];
        assert!(m.level_triggered && m.destination == 1 && m.vector == 0x41);
        io.mmio_write(0, 0x10 + 18);
        assert_ne!(io.mmio_read(0x10) & (1 << 14), 0, "remote IRR set");
        io.eoi(0x41); // still asserted: sent again
        assert_eq!(sent.lock().unwrap().len(), 4);
        io.set_line(9, false);
        io.eoi(0x41);
        assert_eq!(sent.lock().unwrap().len(), 4);
        assert_eq!(io.mmio_read(0x10) & (1 << 14), 0);

        // A paced edge pin is sent as level and held until EOI.
        io.set_paced(2);
        io.pulse(2);
        assert!(sent.lock().unwrap()[4].level_triggered);
        assert!(io.pin_pending(2));
        io.eoi(0x30);
        assert!(!io.pin_pending(2));
    }

    /// Windows masks a pin with 0x10000 (polarity bit clear) while it
    /// changes the handlers of a shared line. A device letting go of the
    /// line meanwhile must not leave it asserted.
    #[test]
    fn pci_line_released_while_masked() {
        let (io, sent) = ioapic();
        let chipset = crate::devices::chipset::ChipsetHandle::new();
        let mut c = chipset.lock();
        c.ioapic = Some(io);
        const PCI: u32 = 0xA000 | 0x81; // level-triggered, active low
        program(c.ioapic.as_mut().unwrap(), 11, PCI, 1 << 24);
        assert!(sent.lock().unwrap().is_empty(), "idle line");

        c.set_pci_irq(None, 11, true);
        assert_eq!(sent.lock().unwrap().len(), 1);
        program(c.ioapic.as_mut().unwrap(), 11, 0x10000, 0);
        c.set_pci_irq(None, 11, false);
        c.ioapic.as_mut().unwrap().eoi(0x81);
        program(c.ioapic.as_mut().unwrap(), 11, PCI, 1 << 24);
        c.ioapic.as_mut().unwrap().eoi(0x81);
        assert_eq!(sent.lock().unwrap().len(), 1, "nobody asserts the line");

        // Asserted while masked: sent once unmasked.
        program(c.ioapic.as_mut().unwrap(), 11, 0x10000, 0);
        c.set_pci_irq(None, 11, true);
        assert_eq!(sent.lock().unwrap().len(), 1);
        program(c.ioapic.as_mut().unwrap(), 11, PCI, 1 << 24);
        assert_eq!(sent.lock().unwrap().len(), 2);
    }
}
