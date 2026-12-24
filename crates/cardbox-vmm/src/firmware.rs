//! Built-in PC firmware: SeaBIOS and SeaVGABIOS (LGPL-3.0, see
//! `firmware/README.md`), and the BIOS memory layout.

use crate::acpi::AcpiConfig;
use crate::devices::fwcfg::FwCfg;
use crate::memory::GuestMemory;
use crate::{Result, VmmError};

pub static SEABIOS: &[u8] = include_bytes!("../../../firmware/bios-256k.bin");
/// SeaVGABIOS for the Bochs/QEMU standard VGA (PCI 1234:1111, with VBE).
pub static VGABIOS: &[u8] = include_bytes!("../../../firmware/vgabios-stdvga.bin");

/// Maps the BIOS ROM at the top of the 4 GiB space (where the CPU fetches
/// the reset vector) and copies it (up to 256 KiB) below 1 MiB in RAM, as
/// a chipset does once the BIOS shadow RAM is unlocked: SeaBIOS runs from
/// and writes to that copy.
pub fn load_bios(mem: &mut GuestMemory, image: &[u8]) -> Result<()> {
    let size = image.len() as u64;
    if size == 0 || size % 65536 != 0 || size > 16 << 20 {
        return Err(VmmError::Backend(format!("invalid BIOS image size {size}")));
    }
    if mem.low_ram_bytes() < 1 << 20 {
        return Err(VmmError::Backend(
            "the BIOS needs at least 1 MB of RAM".into(),
        ));
    }
    let base = (1u64 << 32) - size;
    mem.add_region(base, size, true)?;
    mem.load(base, image);
    let low = &image[image.len() - 0x40000.min(image.len())..];
    mem.load(0x100000 - low.len() as u64, low);
    Ok(())
}

/// Locates the 8x16 VGA font inside the VGA BIOS (used to draw text mode).
pub fn vga_font() -> Option<&'static [u8]> {
    // Glyph 'A' of the standard IBM VGA font.
    const A: [u8; 16] = [
        0, 0, 0x10, 0x38, 0x6C, 0xC6, 0xC6, 0xFE, 0xC6, 0xC6, 0xC6, 0xC6, 0, 0, 0, 0,
    ];
    let pos = VGABIOS.windows(16).position(|w| w == A)?;
    let start = pos.checked_sub(0x41 * 16)?;
    VGABIOS.get(start..start + 256 * 16)
}

/// fw_cfg contents for SeaBIOS.
pub fn fw_cfg(ram_bytes: u64, boot_cd_first: bool, acpi: &AcpiConfig) -> FwCfg {
    let mut f = FwCfg::new(ram_bytes, acpi.cpus.max(1) as u16);
    crate::acpi::install(&mut f, acpi);
    // The option ROM of the PCI VGA, found by SeaBIOS by vendor/device.
    f.add_file("pci1234,1111.rom", VGABIOS.to_vec());
    // Shorter boot menu prompt (milliseconds).
    f.add_file("etc/boot-menu-wait", 1500u16.to_le_bytes().to_vec());
    let _ = boot_cd_first;
    f
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bios_layout_and_font() {
        let mut mem = GuestMemory::new(2).unwrap();
        load_bios(&mut mem, SEABIOS).unwrap();
        let mut reset = [0u8; 5];
        assert!(mem.read(0xFFFF_FFF0, &mut reset));
        assert_eq!(reset[0], 0xEA, "far jump at the reset vector");
        assert_eq!(mem.read_u8(0xFFFF0), 0xEA, "low copy");
        let font = vga_font().unwrap();
        assert_eq!(&font[0x41 * 16 + 2..0x41 * 16 + 4], &[0x10, 0x38]);
    }
}
