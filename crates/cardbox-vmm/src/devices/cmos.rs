//! MC146818 CMOS/RTC (ports 0x70-0x71): clock and BIOS configuration NVRAM.

use super::PortDevice;
use super::chipset::ChipsetHandle;
use std::time::{SystemTime, UNIX_EPOCH};

pub const REG_A: usize = 0x0A;
pub const REG_B: usize = 0x0B;
pub const REG_C: usize = 0x0C;
pub const REG_D: usize = 0x0D;

pub struct Cmos {
    index: usize,
    nvram: [u8; 128],
    /// The clock shows the local time of the host, not UTC.
    local: bool,
    /// Register A (rate) and B (PIE) feed the RTC periodic timer here, which
    /// raises IRQ8; register C reads its flags back.
    chipset: ChipsetHandle,
}

/// Seconds to add to UTC for the local time of the host, now.
#[cfg(windows)]
fn local_offset(_utc: u64) -> i64 {
    use windows::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};
    let mut z = TIME_ZONE_INFORMATION::default();
    // SAFETY: `z` is a valid structure to fill.
    let season = match unsafe { GetTimeZoneInformation(&mut z) } {
        1 => z.StandardBias,
        2 => z.DaylightBias,
        _ => 0,
    };
    -((z.Bias + season) as i64) * 60
}

#[cfg(unix)]
fn local_offset(utc: u64) -> i64 {
    let t = utc as libc::time_t;
    // SAFETY: plain C structure, filled by the call below.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the call.
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return 0;
    }
    tm.tm_gmtoff as i64
}

/// What the clock shows, in milliseconds after the start of 1970: UTC, or
/// the local time of the host.
pub fn shown(local: bool) -> u64 {
    let utc = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let offset = if local { local_offset(utc / 1000) } else { 0 };
    utc.saturating_add_signed(offset * 1000)
}

/// (year, month, day, hours, minutes, seconds, weekday 1-7), in UTC or in
/// the local time of the host.
fn now(local: bool) -> (u32, u32, u32, u32, u32, u32, u32) {
    civil(shown(local) / 1000)
}

/// Register A's UIP bit at `subsec` nanoseconds into the second: the chip
/// raises it 244 us before the once-a-second update and keeps it up through
/// the update (1984 us). Guests time themselves on its edges: the Windows HAL
/// waits for UIP to fall and then rise again, so an RTC that never shows an
/// update in progress hangs it at "Starting Windows".
fn update_in_progress(subsec: u32) -> bool {
    subsec >= 1_000_000_000 - 244_000 || subsec < 1_984_000
}

/// Calendar date and time of `secs` seconds after 1970.
fn civil(secs: u64) -> (u32, u32, u32, u32, u32, u32, u32) {
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    let weekday = ((days + 4).rem_euclid(7) + 1) as u32; // 1970-01-01 was a Thursday; Sunday = 1
    (
        y as u32,
        m as u32,
        d as u32,
        (rem / 3600) as u32,
        (rem / 60 % 60) as u32,
        (rem % 60) as u32,
        weekday,
    )
}

impl Cmos {
    pub fn new(chipset: ChipsetHandle) -> Self {
        let mut nvram = [0u8; 128];
        nvram[REG_A] = 0x26; // 32.768 kHz, 1024 Hz periodic rate
        nvram[REG_B] = 0x02; // 24 hour, BCD
        nvram[REG_D] = 0x80; // battery good
        Cmos {
            index: 0,
            nvram,
            local: false,
            chipset,
        }
    }

    /// The clock shows the local time of the host rather than UTC.
    pub fn set_local(&mut self, local: bool) {
        self.local = local;
    }

    pub fn set(&mut self, index: usize, value: u8) {
        self.nvram[index & 0x7F] = value;
    }

    pub fn get(&self, index: usize) -> u8 {
        self.nvram[index & 0x7F]
    }

    /// Stores the memory size where BIOSes look for it.
    pub fn set_memory(&mut self, low_ram: u64, high_ram: u64) {
        self.set(0x15, 0x80); // 640 KB base memory
        self.set(0x16, 0x02);
        let ext_kb = (low_ram.saturating_sub(1 << 20) / 1024).min(0xFFFF) as u16;
        for (lo, hi) in [(0x17, 0x18), (0x30, 0x31)] {
            self.set(lo, ext_kb as u8);
            self.set(hi, (ext_kb >> 8) as u8);
        }
        let above16 = (low_ram.saturating_sub(16 << 20) / 65536).min(0xFFFF) as u16;
        self.set(0x34, above16 as u8);
        self.set(0x35, (above16 >> 8) as u8);
        let above4g = high_ram / 65536;
        self.set(0x5B, above4g as u8);
        self.set(0x5C, (above4g >> 8) as u8);
        self.set(0x5D, (above4g >> 16) as u8);
    }

    fn encode(&self, v: u32) -> u8 {
        if self.nvram[REG_B] & 0x04 != 0 {
            v as u8
        } else {
            ((v / 10) << 4 | (v % 10)) as u8
        }
    }

    fn read_reg(&mut self, i: usize) -> u8 {
        let (y, mo, d, h, mi, s, wd) = now(self.local);
        match i {
            0x00 => self.encode(s),
            0x02 => self.encode(mi),
            0x04 => {
                if self.nvram[REG_B] & 0x02 != 0 {
                    self.encode(h)
                } else {
                    let h12 = if h % 12 == 0 { 12 } else { h % 12 };
                    self.encode(h12) | if h >= 12 { 0x80 } else { 0 }
                }
            }
            0x06 => self.encode(wd),
            0x07 => self.encode(d),
            0x08 => self.encode(mo),
            0x09 => self.encode(y % 100),
            0x32 => self.encode(y / 100),
            REG_A => {
                let running = self.nvram[REG_A] & 0x70 == 0x20 && self.nvram[REG_B] & 0x80 == 0;
                let subsec = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.subsec_nanos());
                let uip = running && update_in_progress(subsec);
                (self.nvram[REG_A] & 0x7F) | if uip { 0x80 } else { 0 }
            }
            REG_C => self.chipset.rtc_read_c(),
            _ => self.nvram[i],
        }
    }
}

impl PortDevice for Cmos {
    fn save(&mut self, w: &mut crate::state::StateWriter) {
        w.put(&self.index);
        w.put(&self.nvram[..]);
    }

    fn load(&mut self, r: &mut crate::state::StateReader) -> crate::Result<()> {
        self.index = r.get()?;
        r.fill(&mut self.nvram)
    }

    fn read(&mut self, offset: u16, _: u8) -> u32 {
        match offset {
            1 => self.read_reg(self.index) as u32,
            _ => 0xFF,
        }
    }

    fn write(&mut self, offset: u16, _: u8, value: u32) {
        let v = value as u8;
        match offset {
            0 => self.index = (value & 0x7F) as usize, // bit 7 masks NMI
            _ => match self.index {
                REG_C | REG_D => {}
                0x00..=0x09 | 0x32 => {} // the clock follows the host
                REG_A => {
                    self.nvram[REG_A] = v;
                    self.chipset.rtc_write_a(v); // periodic rate
                }
                REG_B => {
                    self.nvram[REG_B] = v;
                    self.chipset.rtc_set_pie(v & 0x40 != 0); // periodic interrupt enable
                }
                i => self.nvram[i] = v,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_in_progress_window() {
        assert!(update_in_progress(999_900_000), "244 us before the update");
        assert!(update_in_progress(0) && update_in_progress(1_900_000), "during it");
        assert!(!update_in_progress(2_000_000) && !update_in_progress(500_000_000));
        let mut c = Cmos::new(ChipsetHandle::new());
        c.nvram[REG_B] |= 0x80; // SET: updates stopped
        assert_eq!(c.read_reg(REG_A), 0x26, "no update while SET");
    }

    #[test]
    fn memory_and_clock() {
        let mut c = Cmos::new(ChipsetHandle::new());
        c.set_memory(64 << 20, 0);
        assert_eq!(
            c.get(0x34) as u32 | (c.get(0x35) as u32) << 8,
            (48u32 << 20) / 65536
        );
        c.write(0, 1, 0x09);
        let year = c.read(1, 1) as u8;
        assert!(year >> 4 <= 9 && year & 0xF <= 9, "BCD year {year:#x}");
        c.write(0, 1, 0x32);
        assert_eq!(c.read(1, 1), 0x20);
    }

    #[test]
    fn local_time() {
        // Friday 25 December 2026, 18:30:05.
        assert_eq!(civil(1_798_223_405), (2026, 12, 25, 18, 30, 5, 6));
        let offset = local_offset(1_798_223_405);
        assert!(offset.abs() <= 14 * 3600 && offset % 900 == 0, "{offset}");
        let minutes = |t: (u32, u32, u32, u32, u32, u32, u32)| (t.3 * 60 + t.4) as i64;
        let apart = minutes(now(true)) - minutes(now(false)) - offset / 60;
        // The minute may change between the two readings.
        assert!(matches!(apart.rem_euclid(1440), 0 | 1 | 1439), "{apart}");
    }
}
