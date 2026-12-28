//! A CD drive on USB: the drive of the PC (`devices/ata.rs`) behind the mass
//! storage protocol that UEFI, Linux and Windows have drivers for ("bulk
//! only" transport). A command block arrives, the data goes one way or the
//! other, then a status.

use crate::devices::ata::{Cdrom, Scsi};
use crate::devices::usb::{
    ControlHandler, ControlPipe, PID_IN, PID_OUT, Setup, UsbDevice, UsbResult,
};

/// Sectors read from the image at once.
const CHUNK: u32 = 32;
const COMMAND: &[u8] = b"USBC";
const STATUS: &[u8] = b"USBS";
const MEDIUM_ERROR: (u8, u8) = (3, 0x11);

const DEVICE: [u8; 18] = [
    18, 1, // device descriptor
    0x00, 0x02, // USB 2.0
    0, 0, 0,  // class per interface
    64, // max packet size on endpoint 0
    0xF4, 0x46, // vendor 0x46F4 (as QEMU's drive)
    0x01, 0x00, // product
    0x00, 0x01, // device release 1.00
    1, 2, 3, // manufacturer, product, serial number strings
    1, // configurations
];

const CONFIGURATION: [u8; 32] = [
    9, 2, 32, 0, 1, 1, 0, 0xC0, 0, // configuration, self powered
    9, 4, 0, 0, 2, 8, 6, 0x50, 0, // mass storage, SCSI, bulk only
    7, 5, 0x81, 2, 0, 2, 0, // endpoint 1 IN, bulk, 512 bytes
    7, 5, 0x02, 2, 0, 2, 0, // endpoint 2 OUT, the same
];

/// For the time when it is connected to a full speed port: never.
const QUALIFIER: [u8; 10] = [10, 6, 0, 2, 0, 0, 0, 64, 1, 0];

fn string(index: u8) -> Option<Vec<u8>> {
    let s = match index {
        0 => return Some(vec![4, 3, 0x09, 0x04]), // English (US)
        1 => "CardBox",
        2 => "USB CD-ROM",
        3 => "CB0000000001", // the protocol wants 12 hexadecimal digits or more
        _ => return None,
    };
    let mut v = vec![0, 3];
    v.extend(s.encode_utf16().flat_map(u16::to_le_bytes));
    v[0] = v.len() as u8;
    Some(v)
}

struct Requests {
    /// The guest asked for a reset of the protocol.
    reset: bool,
}

impl ControlHandler for Requests {
    fn control(&mut self, setup: &Setup, _data: &[u8], _configuration: u8) -> Option<Vec<u8>> {
        match (setup.request_type, setup.request, setup.value >> 8) {
            (0x80, 6, 1) => Some(DEVICE.to_vec()),
            (0x80, 6, 2) => Some(CONFIGURATION.to_vec()),
            (0x80, 6, 3) => string(setup.value as u8),
            (0x80, 6, 6) => Some(QUALIFIER.to_vec()),
            (0xA1, 0xFE, _) => Some(vec![0]), // one unit
            (0x21, 0xFF, _) => {
                self.reset = true;
                Some(Vec::new())
            }
            _ => None,
        }
    }
}

enum Stage {
    /// Waiting for a command.
    Command,
    /// To the guest: `data` from `sent`, then `sectors` from `lba`.
    Input {
        data: Vec<u8>,
        sent: usize,
        lba: u64,
        sectors: u32,
    },
    /// From the guest: ignored, no command of the drive needs it.
    Output,
    Status,
}

pub struct UsbCdrom {
    control: ControlPipe,
    requests: Requests,
    drive: Cdrom,
    stage: Stage,
    /// Of the command, given back with its status.
    tag: [u8; 4],
    /// Bytes the guest wants to move and has not moved yet.
    left: usize,
    failed: bool,
}

impl UsbCdrom {
    pub fn new(drive: Cdrom) -> Self {
        UsbCdrom {
            control: ControlPipe::default(),
            requests: Requests { reset: false },
            drive,
            stage: Stage::Command,
            tag: [0; 4],
            left: 0,
            failed: false,
        }
    }

    fn command(&mut self, block: &[u8]) -> UsbResult {
        if block.len() != 31 || !block.starts_with(COMMAND) {
            return UsbResult::Stall;
        }
        self.tag.copy_from_slice(&block[4..8]);
        self.left = u32::from_le_bytes(*block[8..].first_chunk().unwrap()) as usize;
        let result = self.drive.scsi(block[15..].first_chunk().unwrap());
        self.failed = matches!(result, Scsi::Check(..));
        let to_guest = block[12] & 0x80 != 0;
        self.stage = if self.left == 0 {
            Stage::Status
        } else if !to_guest {
            Stage::Output
        } else {
            let (data, lba, sectors) = match result {
                Scsi::Data(data) => (data, 0, 0),
                Scsi::Read { lba, count } => (Vec::new(), lba, count),
                Scsi::Check(..) => (Vec::new(), 0, 0),
            };
            Stage::Input {
                data,
                sent: 0,
                lba,
                sectors,
            }
        };
        UsbResult::Ok(block.len())
    }

    fn input(&mut self, out: &mut [u8]) -> UsbResult {
        match &mut self.stage {
            Stage::Input {
                data,
                sent,
                lba,
                sectors,
            } => {
                let mut n = 0;
                while n < out.len() && self.left > 0 {
                    if *sent == data.len() {
                        let count = (*sectors).min(CHUNK);
                        if count == 0 {
                            break;
                        }
                        (*sent, *sectors) = (0, *sectors - count);
                        data.clear();
                        if let Err(e) = self.drive.read(*lba, count as usize, data) {
                            log::error!("CD image, sector {lba}: {e}");
                            data.clear();
                            *sectors = 0;
                            self.drive.sense = MEDIUM_ERROR;
                            self.failed = true;
                            break;
                        }
                        *lba += count as u64;
                    }
                    let part = (out.len() - n).min(data.len() - *sent).min(self.left);
                    out[n..n + part].copy_from_slice(&data[*sent..*sent + part]);
                    (n, *sent, self.left) = (n + part, *sent + part, self.left - part);
                }
                if self.left == 0 {
                    self.stage = Stage::Status;
                } else if n < out.len() {
                    // Less than what the guest wanted: a short packet ends
                    // the data; if there is nothing to send, a halt does.
                    self.stage = Stage::Status;
                    if n == 0 {
                        return UsbResult::Stall;
                    }
                }
                UsbResult::Ok(n)
            }
            Stage::Status => {
                let mut status = [0; 13];
                status[..4].copy_from_slice(STATUS);
                status[4..8].copy_from_slice(&self.tag);
                status[8..12].copy_from_slice(&(self.left as u32).to_le_bytes());
                status[12] = self.failed as u8;
                let n = status.len().min(out.len());
                out[..n].copy_from_slice(&status[..n]);
                self.stage = Stage::Command;
                UsbResult::Ok(n)
            }
            Stage::Command | Stage::Output => UsbResult::Nak,
        }
    }
}

impl UsbDevice for UsbCdrom {
    fn reset(&mut self) {
        self.control.reset();
        self.stage = Stage::Command;
    }

    fn address(&self) -> u8 {
        self.control.address()
    }

    fn transfer(&mut self, pid: u8, ep: u8, data: &mut [u8]) -> UsbResult {
        match (ep, pid) {
            (0, _) => {
                let r = self.control.transfer(pid, data, &mut self.requests);
                if std::mem::take(&mut self.requests.reset) {
                    self.stage = Stage::Command;
                }
                r
            }
            (1, PID_IN) => self.input(data),
            (2, PID_OUT) => match self.stage {
                Stage::Output => {
                    self.left = self.left.saturating_sub(data.len());
                    if self.left == 0 {
                        self.stage = Stage::Status;
                    }
                    UsbResult::Ok(data.len())
                }
                // Also instead of the status, by a guest that gave up.
                _ => self.command(data),
            },
            _ => UsbResult::Stall,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACKET: usize = 512;
    const CD_SECTOR: u64 = 2048;

    fn send(d: &mut UsbCdrom, length: u32, cdb: &[u8]) {
        let mut block = [COMMAND, b"tag!", &length.to_le_bytes(), &[0x80, 0, 12]].concat();
        block.extend(cdb);
        block.resize(31, 0);
        assert_eq!(d.transfer(PID_OUT, 2, &mut block), UsbResult::Ok(31));
    }

    /// The bytes left and the result.
    fn status(d: &mut UsbCdrom) -> (u8, u8) {
        let mut s = [0; 13];
        assert_eq!(d.transfer(PID_IN, 1, &mut s), UsbResult::Ok(13));
        assert_eq!(&s[..8], b"USBStag!");
        (s[8], s[12])
    }

    #[test]
    fn commands() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cd.iso");
        let image: Vec<u8> = (0..100 * CD_SECTOR).map(|n| (n / 512) as u8).collect();
        std::fs::write(&path, &image).unwrap();
        let mut d = UsbCdrom::new(Cdrom::open(&path).unwrap());
        let mut packet = [0; PACKET];
        assert_eq!(d.transfer(PID_IN, 1, &mut packet), UsbResult::Nak);

        // INQUIRY: a short packet.
        send(&mut d, 64, &[0x12, 0, 0, 0, 64]);
        assert_eq!(d.transfer(PID_IN, 1, &mut packet[..64]), UsbResult::Ok(36));
        assert_eq!(packet[0], 5);
        assert_eq!(status(&mut d), (28, 0));

        // READ(10) of 40 sectors from 3.
        send(&mut d, 40 * 2048, &[0x28, 0, 0, 0, 0, 3, 0, 0, 40]);
        let mut read = Vec::new();
        for _ in 0..160 {
            assert_eq!(d.transfer(PID_IN, 1, &mut packet), UsbResult::Ok(PACKET));
            read.extend(packet);
        }
        assert!(read == image[3 * 2048..43 * 2048]);
        assert_eq!(status(&mut d), (0, 0));

        // Beyond the end: a halt, then the failure and its reason.
        send(&mut d, 200, &[0x28, 0, 0, 0, 0, 99, 0, 0, 2]);
        assert_eq!(d.transfer(PID_IN, 1, &mut packet), UsbResult::Stall);
        assert_eq!(status(&mut d), (200, 1));
        send(&mut d, 18, &[3, 0, 0, 0, 18]);
        assert_eq!(d.transfer(PID_IN, 1, &mut packet[..18]), UsbResult::Ok(18));
        assert_eq!(packet[2], 5);
        assert_eq!(status(&mut d), (0, 0));

        // TEST UNIT READY: no data.
        send(&mut d, 0, &[0]);
        assert_eq!(status(&mut d), (0, 0));
    }
}
