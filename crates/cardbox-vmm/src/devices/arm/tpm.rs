//! The TPM of the PC (`devices/tpm.rs`) at the address it has on an ARM
//! machine: a PC has it where the RAM is here.

use crate::devices::MmioDevice;
use crate::devices::tpm::{self, Tpm, TpmCrb};

pub const SIZE: u64 = tpm::SIZE;
/// The registers that tell where the buffers are: low and high half for the
/// command, then for the response.
const COMMAND_ADDRESS: u64 = 0x5C;
const RESPONSE_ADDRESS: u64 = 0x68;

pub struct ArmTpm {
    crb: TpmCrb,
    base: u32,
}

impl ArmTpm {
    pub fn new(tpm: Tpm, base: u32) -> Self {
        ArmTpm {
            crb: TpmCrb::new(tpm),
            base,
        }
    }
}

impl MmioDevice for ArmTpm {
    fn mmio_read(&mut self, offset: u64, data: &mut [u8]) {
        self.crb.mmio_read(offset, data);
        for register in [COMMAND_ADDRESS, RESPONSE_ADDRESS] {
            let mut address = [0; 4];
            self.crb.mmio_read(register, &mut address);
            let here = u32::from_le_bytes(address) - tpm::BASE as u32 + self.base;
            for (at, byte) in (register..).zip(here.to_le_bytes()) {
                if let Some(b) = at
                    .checked_sub(offset)
                    .and_then(|i| data.get_mut(i as usize))
                {
                    *b = byte;
                }
            }
        }
    }

    fn mmio_write(&mut self, offset: u64, data: &[u8]) {
        self.crb.mmio_write(offset, data);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_buffers_are_here() {
        let mut t = ArmTpm::new(Tpm::new(None).unwrap(), 0x0903_0000);
        let mut b = [0; 4];
        t.mmio_read(COMMAND_ADDRESS, &mut b);
        assert_eq!(u32::from_le_bytes(b), 0x0903_0080);
        let mut b = [0; 8];
        t.mmio_read(RESPONSE_ADDRESS - 4, &mut b);
        assert_eq!(b[4..], 0x0903_0080u32.to_le_bytes());
        assert_ne!(b[..4], [0; 4], "the size of the buffer stays");
    }
}
