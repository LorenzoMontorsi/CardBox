//! The registers of a TPM 2.0 with a command response buffer (TCG "PC
//! Client Platform TPM Profile"), at the address every PC has it. The
//! guest writes a command in the buffer, sets the start bit and waits for
//! it to clear; the TPM itself is the `cardbox-tpm` crate and works on a
//! thread of its own, since making an RSA key takes a while.

use super::MmioDevice;
use crate::state::{StateReader, StateWriter};
use crate::{Result, VmmError};
use cardbox_tpm::MAX_COMMAND;
pub use cardbox_tpm::Tpm;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Locality 0, the only one.
pub const BASE: u64 = 0xFED4_0000;
pub const SIZE: u64 = 0x1000;
/// Offset of the control area, for the ACPI table.
pub const CONTROL_AREA: u64 = 0x40;

const LOC_STATE: usize = 0x00;
const LOC_CTRL: usize = 0x08;
const LOC_STS: usize = 0x0C;
const INTF_ID: usize = 0x30;
const CTRL_REQ: usize = 0x40;
const CTRL_STS: usize = 0x44;
const CTRL_START: usize = 0x4C;
const CMD_SIZE: usize = 0x58;
const CMD_ADDR: usize = 0x5C;
const RSP_SIZE: usize = 0x64;
const RSP_ADDR: usize = 0x68;
const BUFFER: usize = 0x80;

/// Version 1 CRB interface, 64 byte transfers, CRB selected.
const INTERFACE: u32 = 1 | 1 << 4 | 3 << 11 | 1 << 14 | 1 << 17;
const ESTABLISHED: u32 = 1;
const ASSIGNED: u32 = 1 << 1;
const VALID: u32 = 1 << 7;
const IDLE: u32 = 1 << 1;

pub struct TpmCrb {
    tpm: Arc<Mutex<Tpm>>,
    regs: Vec<u8>,
    /// Set while a command runs.
    running: Option<Receiver<Vec<u8>>>,
}

impl TpmCrb {
    pub fn new(tpm: Tpm) -> Self {
        let mut t = TpmCrb {
            tpm: Arc::new(Mutex::new(tpm)),
            regs: vec![0; SIZE as usize],
            running: None,
        };
        t.put(LOC_STATE, VALID | ESTABLISHED);
        t.put(INTF_ID, INTERFACE);
        t.put(CTRL_STS, IDLE);
        for (size, addr) in [(CMD_SIZE, CMD_ADDR), (RSP_SIZE, RSP_ADDR)] {
            t.put(size, MAX_COMMAND as u32);
            t.put(addr, BASE as u32 + BUFFER as u32);
        }
        t
    }

    fn get(&self, at: usize) -> u32 {
        u32::from_le_bytes(self.regs[at..at + 4].try_into().unwrap())
    }

    fn put(&mut self, at: usize, v: u32) {
        self.regs[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn start(&mut self) {
        let b = &self.regs[BUFFER..];
        let size = u32::from_be_bytes([b[2], b[3], b[4], b[5]]) as usize;
        let command = b[..size.clamp(10, MAX_COMMAND)].to_vec();
        let (done, running) = channel();
        let tpm = self.tpm.clone();
        std::thread::spawn(move || {
            let r = tpm
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .execute(&command);
            let _ = done.send(r);
        });
        self.put(CTRL_START, 1);
        self.running = Some(running);
        // Most commands are over before the guest could ask.
        self.finish(Duration::from_millis(1));
    }

    /// Takes the response, if it comes in time.
    fn finish(&mut self, wait: Duration) {
        let Some(r) = &self.running else { return };
        match r.recv_timeout(wait) {
            Ok(response) => {
                let n = response.len().min(MAX_COMMAND);
                self.regs[BUFFER..BUFFER + n].copy_from_slice(&response[..n]);
            }
            Err(RecvTimeoutError::Timeout) => return,
            Err(RecvTimeoutError::Disconnected) => {
                log::error!("the TPM crashed");
                self.put(CTRL_STS, self.get(CTRL_STS) | 1); // fatal error
            }
        }
        self.running = None;
        self.put(CTRL_START, 0);
    }

    fn register(&mut self, at: usize, v: u32) {
        match at {
            LOC_CTRL if v & 1 != 0 => {
                self.put(LOC_STATE, self.get(LOC_STATE) | ASSIGNED);
                self.put(LOC_STS, 1); // granted
            }
            LOC_CTRL if v & 2 != 0 => {
                self.put(LOC_STATE, self.get(LOC_STATE) & !ASSIGNED);
                self.put(LOC_STS, 0);
            }
            CTRL_REQ if v & 1 != 0 => self.put(CTRL_STS, self.get(CTRL_STS) & !IDLE),
            CTRL_REQ if v & 2 != 0 => self.put(CTRL_STS, self.get(CTRL_STS) | IDLE),
            CTRL_START if v & 1 != 0 && self.running.is_none() => self.start(),
            _ => {} // cancelling is optional: commands end by themselves
        }
    }
}

impl MmioDevice for TpmCrb {
    fn mmio_read(&mut self, offset: u64, data: &mut [u8]) {
        self.finish(Duration::ZERO);
        let at = offset as usize;
        for (i, d) in data.iter_mut().enumerate() {
            *d = self.regs.get(at + i).copied().unwrap_or(0xFF);
        }
    }

    fn mmio_write(&mut self, offset: u64, data: &[u8]) {
        self.finish(Duration::ZERO);
        let at = offset as usize;
        if at >= BUFFER {
            if self.running.is_none() {
                let n = data.len().min(self.regs.len().saturating_sub(at));
                self.regs[at..at + n].copy_from_slice(&data[..n]);
            }
            return;
        }
        // Registers are 32 bits; the flags are all in the first byte.
        for (i, c) in data.chunks(4).enumerate() {
            let mut v = [0; 4];
            v[..c.len()].copy_from_slice(c);
            self.register(at + 4 * i, u32::from_le_bytes(v));
        }
    }

    fn save(&mut self, w: &mut StateWriter) {
        self.finish(Duration::from_secs(60));
        w.put(&self.regs);
        let state = self.tpm.lock().unwrap_or_else(|e| e.into_inner()).save();
        w.put(&state);
    }

    fn load(&mut self, r: &mut StateReader) -> Result<()> {
        let regs: Vec<u8> = r.get()?;
        let state: Vec<u8> = r.get()?;
        if regs.len() != self.regs.len() {
            return Err(VmmError::State("the TPM registers are damaged".into()));
        }
        self.regs = regs;
        self.tpm
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .load(&state)
            .map_err(VmmError::State)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(t: &mut TpmCrb, at: usize) -> u32 {
        let mut b = [0; 4];
        t.mmio_read(at as u64, &mut b);
        u32::from_le_bytes(b)
    }

    fn command(t: &mut TpmCrb, c: &[u8]) -> Vec<u8> {
        t.mmio_write(CTRL_REQ as u64, &1u32.to_le_bytes());
        assert_eq!(read(t, CTRL_STS), 0, "ready");
        for (i, b) in c.chunks(8).enumerate() {
            t.mmio_write((BUFFER + i * 8) as u64, b);
        }
        t.mmio_write(CTRL_START as u64, &1u32.to_le_bytes());
        while read(t, CTRL_START) != 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        let mut head = [0; 6];
        t.mmio_read(BUFFER as u64, &mut head);
        let size = u32::from_be_bytes(head[2..6].try_into().unwrap());
        let mut r = vec![0; size as usize];
        t.mmio_read(BUFFER as u64, &mut r);
        r
    }

    #[test]
    fn commands_through_the_buffer() {
        let mut t = TpmCrb::new(Tpm::new(None).unwrap());
        assert_eq!(read(&mut t, INTF_ID) & 0xF, 1, "CRB interface");
        t.mmio_write(LOC_CTRL as u64, &1u32.to_le_bytes());
        assert_eq!(read(&mut t, LOC_STS), 1);
        assert_eq!(read(&mut t, CTRL_STS), IDLE);
        let ok = [0x80, 1, 0, 0, 0, 10, 0, 0, 0, 0];
        let startup = [0x80, 1, 0, 0, 0, 12, 0, 0, 1, 0x44, 0, 0];
        assert_eq!(command(&mut t, &startup), ok);
        assert_ne!(command(&mut t, &startup), ok, "already started");
        let random = [0x80, 1, 0, 0, 0, 12, 0, 0, 1, 0x7B, 0, 16];
        assert_eq!(command(&mut t, &random).len(), 28);

        // The state goes on in another machine.
        let mut w = StateWriter::new();
        t.save(&mut w);
        let mut u = TpmCrb::new(Tpm::new(None).unwrap());
        u.load(&mut StateReader::new(&w.into_bytes())).unwrap();
        assert_eq!(command(&mut u, &random).len(), 28, "still started");
    }
}
