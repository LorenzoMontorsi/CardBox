//! Built-in PC firmware: SeaBIOS and SeaVGABIOS (LGPL-3.0) for BIOS
//! machines, OVMF (BSD-2-Clause-Patent) for UEFI ones, and their memory
//! layout. See `firmware/README.md`.

use crate::acpi::AcpiConfig;
use crate::devices::fwcfg::FwCfg;
use crate::memory::{GuestMemory, RegionId};
use crate::{Result, VmmError};
use std::fs::File;
use std::path::Path;

pub static SEABIOS: &[u8] = include_bytes!("../../../firmware/bios-256k.bin");
/// SeaVGABIOS for the Bochs/QEMU standard VGA (PCI 1234:1111, with VBE).
pub static VGABIOS: &[u8] = include_bytes!("../../../firmware/vgabios-stdvga.bin");
/// OVMF for x86-64, without the variable store.
pub static OVMF_CODE: &[u8] = include_bytes!("../../../firmware/ovmf-x86_64-code.fd");
/// OVMF for 32-bit x86.
pub static OVMF_CODE_IA32: &[u8] = include_bytes!("../../../firmware/ovmf-ia32-code.fd");
/// The variable store of a machine with Secure Boot.
pub static OVMF_VARS_SECURE: &[u8] = include_bytes!("../../../firmware/ovmf-vars-secure.fd");
/// An empty variable store: the start of a new machine's NVRAM file.
pub static OVMF_VARS: &[u8] = include_bytes!("../../../firmware/ovmf-vars.fd");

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

/// The variable store of a UEFI machine, in guest memory.
pub struct Nvram {
    pub region: RegionId,
    pub gpa: u64,
    pub size: u64,
    /// Receives the changes (None: they are lost at power off).
    pub file: Option<File>,
}

/// Maps OVMF as QEMU's two flash chips: the code at the top of the 4 GiB
/// space and the variables right below it. The variables come from the
/// `nvram` file, created for a new machine; the keys of Secure Boot are
/// added or removed there when the setting changes.
pub fn load_uefi(
    mem: &mut GuestMemory,
    image: &[u8],
    nvram: Option<&Path>,
    secure_boot: bool,
) -> Result<Nvram> {
    let code = (1u64 << 32) - image.len() as u64;
    mem.add_region(code, image.len() as u64, true)?;
    mem.load(code, image);

    let size = OVMF_VARS.len() as u64;
    let gpa = code - size;
    let region = mem.add_flash(gpa, size)?;
    let new = if secure_boot {
        OVMF_VARS_SECURE
    } else {
        OVMF_VARS
    };
    let mut vars = new.to_vec();
    let mut file = None;
    if let Some(path) = nvram {
        let fail = |e: std::io::Error| VmmError::Backend(format!("{}: {e}", path.display()));
        if path.exists() {
            vars = std::fs::read(path).map_err(fail)?;
            if vars.len() != OVMF_VARS.len() {
                return Err(VmmError::Backend(format!(
                    "{}: not a UEFI variable store (delete it to start with an empty one)",
                    path.display()
                )));
            }
            if let Some(v) = crate::varstore::set_secure_boot(&vars, secure_boot) {
                log::info!("Secure Boot keys changed in {}", path.display());
                std::fs::write(path, &v).map_err(fail)?;
                vars = v;
            }
        } else {
            std::fs::write(path, new).map_err(fail)?;
        }
        file = Some(File::options().write(true).open(path).map_err(fail)?);
    }
    mem.load(gpa, &vars);
    Ok(Nvram {
        region,
        gpa,
        size,
        file,
    })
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

/// The PCI identities of the video card, taken from the devices themselves.
const VGA_IDS: [(u16, u16); 2] = [
    crate::devices::pci::STD_VGA_ID,
    crate::devices::virtio::VIRTIO_VGA_ID,
];

/// The VGA BIOS with the vendor/device of its PCI data structure set to
/// those of the card it runs on. SeaVGABIOS takes the card's PCI address
/// (and with it BAR0, the linear framebuffer of the VBE modes) only when the
/// card matches the ROM's own ids; otherwise it reports the framebuffer at
/// the fixed 0xE0000000, where there is no video RAM, and systems that draw
/// through VBE (the Windows boot manager) write into nothing. QEMU ships a
/// separate build of the same BIOS for virtio-vga for this reason.
fn vgabios_for(vendor: u16, device: u16) -> Vec<u8> {
    let mut rom = VGABIOS.to_vec();
    let pcir = u16::from_le_bytes([rom[0x18], rom[0x19]]) as usize;
    if rom.get(pcir..pcir + 4) != Some(&b"PCIR"[..]) {
        return rom;
    }
    rom[pcir + 4..pcir + 6].copy_from_slice(&vendor.to_le_bytes());
    rom[pcir + 6..pcir + 8].copy_from_slice(&device.to_le_bytes());
    // The bytes of the ROM must add up to zero; byte 6 holds the checksum.
    let len = (rom[2] as usize * 512).min(rom.len());
    rom[6] = 0;
    let sum = rom[..len].iter().fold(0u8, |a, b| a.wrapping_add(*b));
    rom[6] = sum.wrapping_neg();
    rom
}

/// fw_cfg contents for SeaBIOS.
pub fn fw_cfg(ram_bytes: u64, boot_cd_first: bool, acpi: &AcpiConfig) -> FwCfg {
    let mut f = FwCfg::new(ram_bytes, acpi.cpus.max(1) as u16);
    crate::acpi::install(&mut f, acpi);
    // The option ROM of the PCI VGA, found by SeaBIOS by vendor/device:
    // one copy for each identity the card can take (plain, or upgraded to
    // virtio-gpu), named after and patched with the ids the devices define.
    for (vendor, device) in VGA_IDS {
        let name = format!("pci{vendor:04x},{device:04x}.rom");
        f.add_file(&name, vgabios_for(vendor, device));
    }
    // Shorter boot menu prompt (milliseconds).
    f.add_file("etc/boot-menu-wait", 1500u16.to_le_bytes().to_vec());
    let _ = boot_cd_first;
    f
}

/// fw_cfg contents for OVMF. `boot_order` lists OpenFirmware device paths,
/// the first to boot first.
pub fn fw_cfg_uefi(ram_bytes: u64, boot_order: &[String], acpi: &AcpiConfig) -> FwCfg {
    let mut f = FwCfg::new(ram_bytes, acpi.cpus.max(1) as u16);
    crate::acpi::install(&mut f, acpi);
    let mut order = boot_order.join("\n").into_bytes();
    order.push(0);
    f.add_file("bootorder", order);
    // Time to press Esc for the firmware settings.
    f.enable_boot_menu();
    f.add_file("etc/boot-menu-wait", 2000u16.to_le_bytes().to_vec());
    f
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtio_vga_rom_carries_its_ids() {
        for (vendor, device) in VGA_IDS {
            let rom = vgabios_for(vendor, device);
            let pcir = u16::from_le_bytes([rom[0x18], rom[0x19]]) as usize;
            assert_eq!(&rom[pcir..pcir + 4], b"PCIR");
            assert_eq!(rom[pcir + 4..pcir + 6], vendor.to_le_bytes());
            assert_eq!(rom[pcir + 6..pcir + 8], device.to_le_bytes());
            let len = rom[2] as usize * 512;
            assert_eq!(rom[..len].iter().fold(0u8, |a, b| a.wrapping_add(*b)), 0);
            let name = format!("pci{vendor:04x},{device:04x}.rom");
            let acpi = AcpiConfig {
                low_ram_end: 64 << 20,
                apic: false,
                cpus: 1,
                tpm: false,
                battery: false,
            };
            let cfg = fw_cfg(64 << 20, false, &acpi);
            assert_eq!(cfg.file(&name), Some(&rom[..]));
        }
    }

    #[test]
    fn uefi_layout_and_nvram_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nvram.fd");
        for byte in [OVMF_VARS[100], 0x5A] {
            let mut mem = GuestMemory::new(2).unwrap();
            let nv = load_uefi(&mut mem, OVMF_CODE, Some(&path), false).unwrap();
            assert_eq!(nv.gpa, 0xFFC0_0000, "4 MiB in all");
            assert_ne!(mem.read_u8(0xFFFF_FFF0), 0xFF, "reset vector");
            assert_eq!(mem.read_u8(nv.gpa + 100), byte);
            let mut v = std::fs::read(&path).unwrap();
            v[100] = 0x5A;
            std::fs::write(&path, v).unwrap();
        }
        std::fs::write(&path, b"short").unwrap();
        assert!(
            load_uefi(
                &mut GuestMemory::new(2).unwrap(),
                OVMF_CODE_IA32,
                Some(&path),
                false
            )
            .is_err()
        );
    }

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
