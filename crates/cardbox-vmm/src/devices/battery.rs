//! A control-method battery (ACPI `PNP0C0A`) and AC adapter (`ACPI0003`)
//! that mirror the host's battery, so a guest running on a laptop shows the
//! charge, whether it is charging and whether it is on mains power. The AML
//! in [`crate::acpi`] reads these values through an I/O region backed by this
//! device; the host is polled at most a few times a second.
//!
//! Capacities are reported on a fixed scale (so percentage =
//! remaining / [`SCALE`]); the real milliwatt-hours are not needed, every OS
//! derives the percentage. A present rate is reported on the same scale
//! (capacity per hour) when the host knows how fast the battery is draining
//! or charging, so the guest can show the time remaining; it stays unknown
//! otherwise, and then the guest shows the charge with no made-up time.

use super::PortDevice;
use std::time::{Duration, Instant};

/// First I/O port of the block the AML's `OperationRegion` maps: eight
/// 32-bit fields, read only.
pub const BASE: u16 = 0x610;
pub const LEN: u16 = 32;

/// Full-charge capacity on the reported scale.
pub const SCALE: u32 = 10_000;
/// Reported nominal voltage, in millivolts.
const VOLT_MV: u32 = 12_000;
/// ACPI `_BST` "rate unknown".
const RATE_UNKNOWN: u32 = 0xFFFF_FFFF;

/// A snapshot of the host's power state.
#[derive(Clone, Copy)]
pub struct Power {
    pub present: bool,
    pub ac_online: bool,
    /// ACPI `_BST` state bits: 1 discharging, 2 charging, 0 otherwise.
    pub state: u32,
    /// Remaining charge, 0..=[`SCALE`].
    pub remaining: u32,
    /// ACPI `_BST` present rate, on the same scale as the capacities (so the
    /// guest reads time = capacity / rate in hours), or [`RATE_UNKNOWN`] when
    /// the host does not report how fast the battery is charging or draining.
    pub rate: u32,
}

impl Power {
    fn none() -> Self {
        Power {
            present: false,
            ac_online: true,
            state: 0,
            remaining: SCALE,
            rate: RATE_UNKNOWN,
        }
    }
}

/// A fake battery for testing or a demo on a host without one: set
/// `CARDBOX_FAKE_BATTERY` to a percentage, with a trailing `c` for charging
/// (e.g. `77` or `90c`).
fn parse_fake(v: &str) -> Option<Power> {
    let v = v.trim();
    let charging = v.ends_with(['c', 'C']);
    let pct: u32 = v.trim_end_matches(['c', 'C']).parse().ok()?;
    let pct = pct.min(100);
    Some(Power {
        present: true,
        ac_online: charging,
        state: if charging { 2 } else { 1 },
        remaining: pct * SCALE / 100,
        // A plausible rate so a demo shows a time remaining: a full battery
        // lasts ~5 h, or charges in ~4 h.
        rate: if charging { SCALE / 4 } else { SCALE / 5 },
    })
}

fn env_override() -> Option<Power> {
    parse_fake(&std::env::var("CARDBOX_FAKE_BATTERY").ok()?)
}

/// The host power state (or the test override), if there is a battery.
fn read_power() -> Option<Power> {
    env_override().or_else(host::read)
}

/// Whether the host has a battery now (so the guest should get one).
pub fn host_has_battery() -> bool {
    read_power().is_some()
}

pub struct Battery {
    cached: Option<(Instant, Power)>,
}

impl Default for Battery {
    fn default() -> Self {
        Battery::new()
    }
}

impl Battery {
    pub fn new() -> Self {
        Battery { cached: None }
    }

    /// The host power state, re-read at most every 800 ms so one `_BST`
    /// evaluation (several field reads in a row) sees consistent values.
    fn power(&mut self) -> Power {
        if let Some((t, p)) = self.cached {
            if t.elapsed() < Duration::from_millis(800) {
                return p;
            }
        }
        let p = read_power().unwrap_or_else(Power::none);
        self.cached = Some((Instant::now(), p));
        p
    }
}

impl PortDevice for Battery {
    fn read(&mut self, offset: u16, _: u8) -> u32 {
        let p = self.power();
        match offset {
            0 => p.present as u32,   // PRES
            4 => p.ac_online as u32, // ACON
            8 => p.state,            // BSTA: _BST state
            12 => p.rate,            // BRAT: _BST present rate
            16 => p.remaining,       // BRMN: _BST remaining capacity
            20 => VOLT_MV,           // BVOL: present voltage
            24 => SCALE,             // BLFC: last full capacity
            28 => SCALE,             // BDCP: design capacity
            _ => 0,
        }
    }

    fn write(&mut self, _: u16, _: u8, _: u32) {}
    // Nothing to save: the state is read back from the host on resume.
}

#[cfg(windows)]
mod host {
    use super::{Power, RATE_UNKNOWN, SCALE};

    #[repr(C)]
    struct SystemPowerStatus {
        ac_line_status: u8,
        battery_flag: u8,
        battery_life_percent: u8,
        system_status_flag: u8,
        battery_life_time: u32,
        battery_full_life_time: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetSystemPowerStatus(status: *mut SystemPowerStatus) -> i32;
    }

    pub fn read() -> Option<Power> {
        let mut s = SystemPowerStatus {
            ac_line_status: 0,
            battery_flag: 0,
            battery_life_percent: 0,
            system_status_flag: 0,
            battery_life_time: 0,
            battery_full_life_time: 0,
        };
        if unsafe { GetSystemPowerStatus(&mut s) } == 0 {
            return None;
        }
        // battery_flag: 128 = no system battery, 255 = unknown.
        if s.battery_flag == 128 || s.battery_flag == 255 || s.battery_life_percent > 100 {
            return None;
        }
        let ac = s.ac_line_status == 1;
        let charging = s.battery_flag & 8 != 0;
        let state = if charging {
            2
        } else if !ac {
            1
        } else {
            0
        };
        let remaining = s.battery_life_percent as u32 * SCALE / 100;
        // Windows reports the seconds of runtime left while discharging (and
        // 0xFFFFFFFF when unknown); turn it into a rate = remaining / hours so
        // the guest shows the same time. It reports no time-to-full, so while
        // charging or on mains the rate stays unknown.
        let rate = if state == 1 {
            match s.battery_life_time {
                0xFFFF_FFFF | 0 => RATE_UNKNOWN,
                secs => {
                    let r = (remaining as u64 * 3600) / secs as u64;
                    if r == 0 { RATE_UNKNOWN } else { r as u32 }
                }
            }
        } else {
            RATE_UNKNOWN
        };
        Some(Power {
            present: true,
            ac_online: ac,
            state,
            remaining,
            rate,
        })
    }
}

#[cfg(target_os = "linux")]
mod host {
    use super::{Power, RATE_UNKNOWN, SCALE};

    fn field(path: &str) -> Option<String> {
        std::fs::read_to_string(path)
            .ok()
            .map(|s| s.trim().to_string())
    }

    /// The present rate on the capacity scale (per hour): the power flowing in
    /// or out (`power_now`, or `current_now`·`voltage_now`) over the full
    /// energy (`energy_full`, or `charge_full`·`voltage_now`), times [`SCALE`].
    /// Unknown when the host does not report a flow.
    fn rate(dir: &str) -> u32 {
        let num = |name: &str| field(&format!("{dir}/{name}")).and_then(|s| s.parse::<u64>().ok());
        let volt_uv = num("voltage_now");
        // Power drawn or supplied, in microwatts.
        let power_uw = num("power_now").or_else(|| Some(num("current_now")? * volt_uv? / 1_000_000));
        // Full energy, in microwatt-hours.
        let full_uwh = num("energy_full").or_else(|| Some(num("charge_full")? * volt_uv? / 1_000_000));
        match (power_uw, full_uwh) {
            (Some(p), Some(f)) if p > 0 && f > 0 => ((p * SCALE as u64) / f) as u32,
            _ => RATE_UNKNOWN,
        }
    }

    pub fn read() -> Option<Power> {
        let base = "/sys/class/power_supply";
        let mut ac_online: Option<bool> = None;
        let mut battery: Option<String> = None;
        for entry in std::fs::read_dir(base).ok()?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            match field(&format!("{base}/{name}/type")).as_deref() {
                Some("Battery") if battery.is_none() => battery = Some(name),
                Some("Mains") => {
                    ac_online = field(&format!("{base}/{name}/online")).map(|o| o == "1");
                }
                _ => {}
            }
        }
        let battery = battery?;
        let capacity: u32 = field(&format!("{base}/{battery}/capacity"))?.parse().ok()?;
        let status = field(&format!("{base}/{battery}/status")).unwrap_or_default();
        let state = match status.as_str() {
            "Charging" => 2,
            "Discharging" => 1,
            _ => 0,
        };
        Some(Power {
            present: true,
            ac_online: ac_online.unwrap_or(status != "Discharging"),
            state,
            remaining: capacity.min(100) * SCALE / 100,
            rate: if state == 0 {
                RATE_UNKNOWN // full or idle: no meaningful flow
            } else {
                rate(&format!("{base}/{battery}"))
            },
        })
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod host {
    pub fn read() -> Option<super::Power> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_fake_battery() {
        let d = parse_fake("77").unwrap();
        assert!(d.present && !d.ac_online && d.state == 1);
        assert_eq!(d.remaining, 7700);
        assert_eq!(d.rate, SCALE / 5); // discharging
        let c = parse_fake("90c").unwrap();
        assert!(c.ac_online && c.state == 2 && c.remaining == 9000);
        assert_eq!(c.rate, SCALE / 4); // charging
        assert_eq!(parse_fake("150").unwrap().remaining, SCALE); // clamped
        assert!(parse_fake("abc").is_none());
    }

    #[test]
    fn reports_the_fields_of_a_charge() {
        let mut b = Battery::new();
        b.cached = Some((Instant::now(), parse_fake("60c").unwrap()));
        assert_eq!(b.read(0, 4), 1); // present
        assert_eq!(b.read(4, 4), 1); // AC online
        assert_eq!(b.read(8, 4), 2); // charging
        assert_eq!(b.read(12, 4), SCALE / 4); // present rate (time remaining)
        assert_eq!(b.read(16, 4), 6000); // remaining
        assert_eq!(b.read(24, 4), SCALE); // last full
    }
}
