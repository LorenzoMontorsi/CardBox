//! ACPI fixed-hardware registers (PIIX4-style, at I/O 0x600): PM1 event
//! block (status/enable), PM1 control (sleep type, used for power off) and
//! the 24-bit power management timer at 3.579545 MHz, which guests use as a
//! precise clock (Linux calibrates the TSC and the APIC timer against it).
//!
//! The power button raises the SCI (IRQ 9) when the guest enabled it, so the
//! host can ask the guest OS to shut down cleanly.

use super::PortDevice;
use super::chipset::ChipsetHandle;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const PM_BASE: u16 = 0x600;
pub const PM_LEN: u16 = 12;
/// Sleep type the DSDT's `\_S5` reports: writing it with SLP_EN powers off.
pub const SLP_TYP_S5: u8 = 5;
/// The PIIX4 value for S5, which UEFI firmware writes to power off.
const SLP_TYP_PIIX4_S5: u8 = 0;

const PM_TIMER_HZ: u128 = 3_579_545;
const PWRBTN: u16 = 1 << 8;
const SCI_EN: u16 = 1;
const SLP_EN: u16 = 1 << 13;

struct Regs {
    status: u16,
    enable: u16,
    control: u16,
}

/// Cloneable: the host keeps a handle to press the power button.
#[derive(Clone)]
pub struct AcpiPm {
    regs: Arc<Mutex<Regs>>,
    start: Instant,
    sci_irq: u8,
    chipset: Option<ChipsetHandle>,
    /// Set when the guest enters S5 (soft off).
    powered_off: Arc<AtomicBool>,
}

impl AcpiPm {
    pub fn new(sci_irq: u8, chipset: Option<ChipsetHandle>, powered_off: Arc<AtomicBool>) -> Self {
        AcpiPm {
            regs: Arc::new(Mutex::new(Regs {
                status: 0,
                enable: 0,
                control: SCI_EN,
            })),
            start: Instant::now(),
            sci_irq,
            chipset,
            powered_off,
        }
    }

    /// Presses the power button. Returns false if the guest has not enabled
    /// the power button event (no ACPI-aware OS running).
    pub fn press_power_button(&self) -> bool {
        let mut r = self.regs.lock().unwrap();
        r.status |= PWRBTN;
        let enabled = r.enable & PWRBTN != 0;
        log::debug!(
            "power button: status {:#x}, enable {:#x}",
            r.status,
            r.enable
        );
        self.update_sci(&r);
        enabled
    }

    fn update_sci(&self, r: &Regs) {
        if let Some(c) = &self.chipset {
            c.set_irq(self.sci_irq, r.status & r.enable & PWRBTN != 0);
        }
    }

    fn timer(&self) -> u32 {
        let ns = self.start.elapsed().as_nanos();
        ((ns * PM_TIMER_HZ / 1_000_000_000) & 0xFF_FFFF) as u32
    }

    fn read_byte(&self, r: &Regs, off: u16) -> u8 {
        let word = |v: u16, hi: bool| if hi { (v >> 8) as u8 } else { v as u8 };
        match off {
            0 | 1 => word(r.status, off == 1),
            2 | 3 => word(r.enable, off == 3),
            4 | 5 => word(r.control, off == 5),
            8..=11 => (self.timer() >> (8 * (off - 8))) as u8,
            _ => 0,
        }
    }
}

impl PortDevice for AcpiPm {
    fn save(&mut self, w: &mut crate::state::StateWriter) {
        let r = self.regs.lock().unwrap();
        crate::save_fields!(w, r; status, enable, control);
        drop(r);
        w.time(self.start);
    }

    fn load(&mut self, r: &mut crate::state::StateReader) -> crate::Result<()> {
        let mut g = self.regs.lock().unwrap();
        crate::load_fields!(r, g; status, enable, control);
        drop(g);
        self.start = r.time()?;
        Ok(())
    }

    fn paused_for(&mut self, time: Duration) {
        self.start += time;
    }

    fn read(&mut self, offset: u16, size: u8) -> u32 {
        let r = self.regs.lock().unwrap();
        if offset == 8 && size == 4 {
            return self.timer(); // one consistent sample
        }
        (0..size as u16).fold(0, |v, i| {
            v | (self.read_byte(&r, offset + i) as u32) << (8 * i)
        })
    }

    fn write(&mut self, offset: u16, size: u8, value: u32) {
        let mut r = self.regs.lock().unwrap();
        for i in 0..size as u16 {
            let b = (value >> (8 * i)) as u8 as u16;
            match offset + i {
                0 => r.status &= !b, // write 1 to clear
                1 => r.status &= !(b << 8),
                2 => r.enable = (r.enable & 0xFF00) | b,
                3 => r.enable = (r.enable & 0x00FF) | b << 8,
                4 => r.control = (r.control & 0xFF00) | b | SCI_EN,
                5 => {
                    let v = (r.control & 0x00FF) | b << 8;
                    let sleep_type = (v >> 10) as u8 & 7;
                    if v & SLP_EN != 0 && matches!(sleep_type, SLP_TYP_S5 | SLP_TYP_PIIX4_S5) {
                        log::info!("guest entered ACPI S5: powering off");
                        self.powered_off.store(true, Ordering::SeqCst);
                    }
                    r.control = v & !SLP_EN;
                }
                _ => {}
            }
        }
        self.update_sci(&r);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timer_power_button_and_s5() {
        let off = Arc::new(AtomicBool::new(false));
        let mut pm = AcpiPm::new(9, None, off.clone());
        assert_eq!(pm.read(4, 2) & 1, 1, "ACPI mode always enabled");
        let t1 = pm.read(8, 4);
        std::thread::sleep(std::time::Duration::from_millis(5));
        let t2 = pm.read(8, 4);
        let d = t2.wrapping_sub(t1) & 0xFF_FFFF;
        assert!((15_000..200_000).contains(&d), "~3.58 ticks/us, got {d}");

        assert!(!pm.press_power_button(), "not enabled yet");
        pm.write(0, 2, 0xFFFF);
        pm.write(2, 2, PWRBTN as u32);
        assert!(pm.press_power_button());
        assert_eq!(pm.read(0, 2) as u16 & PWRBTN, PWRBTN);
        pm.write(0, 2, PWRBTN as u32);
        assert_eq!(pm.read(0, 2), 0);

        pm.write(4, 2, (SLP_TYP_S5 as u32) << 10 | SLP_EN as u32);
        assert!(off.load(Ordering::SeqCst));
    }
}
