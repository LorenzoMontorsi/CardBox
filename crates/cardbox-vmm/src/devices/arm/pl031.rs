//! ARM PrimeCell real time clock (PL031): seconds since 1970, in UTC.

use crate::devices::MmioDevice;
use std::time::{SystemTime, UNIX_EPOCH};

const DR: u64 = 0x00;
const MR: u64 = 0x04;
const LR: u64 = 0x08;
const CR: u64 = 0x0C;
/// RTCPeriphID0-3 and RTCPCellID0-3.
const ID: u64 = 0xFE0;
const ID_VALUES: [u32; 8] = [0x31, 0x10, 0x04, 0x00, 0x0D, 0xF0, 0x05, 0xB1];

/// Without the alarm interrupt, which systems use only to wake from sleep.
#[derive(Default)]
pub struct Pl031 {
    /// Added to the clock of the host, when the guest sets its own.
    offset: u32,
    load: u32,
    alarm: u32,
}

fn host_seconds() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as u32)
}

impl MmioDevice for Pl031 {
    fn mmio_read(&mut self, offset: u64, data: &mut [u8]) {
        let v = match offset {
            DR => host_seconds().wrapping_add(self.offset),
            MR => self.alarm,
            LR => self.load,
            CR => 1, // always running
            _ if offset >= ID => ID_VALUES
                .get(((offset - ID) / 4) as usize)
                .copied()
                .unwrap_or(0),
            _ => 0,
        };
        let n = data.len().min(4);
        data.fill(0);
        data[..n].copy_from_slice(&v.to_le_bytes()[..n]);
    }

    fn mmio_write(&mut self, offset: u64, data: &[u8]) {
        let Some(v) = data.first_chunk().map(|b| u32::from_le_bytes(*b)) else {
            return;
        };
        match offset {
            LR => {
                self.load = v;
                self.offset = v.wrapping_sub(host_seconds());
            }
            MR => self.alarm = v,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_time_the_guest_sets() {
        let mut rtc = Pl031::default();
        let read = |rtc: &mut Pl031| {
            let mut b = [0; 4];
            rtc.mmio_read(DR, &mut b);
            u32::from_le_bytes(b)
        };
        assert!(read(&mut rtc).abs_diff(host_seconds()) <= 1);
        rtc.mmio_write(LR, &1000u32.to_le_bytes());
        assert!((1000..=1001).contains(&read(&mut rtc)));
    }
}
