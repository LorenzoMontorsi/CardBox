//! QEMU firmware configuration interface (ports 0x510 selector, 0x511
//! data), used by SeaBIOS and OVMF to find option ROMs, ACPI tables, the boot order
//! and settings.

use super::PortDevice;
use std::collections::HashMap;

pub const SELECTOR_PORT: u16 = 0x510;

const SIGNATURE: u16 = 0x0000;
const ID: u16 = 0x0001;
const RAM_SIZE: u16 = 0x0003;
const NB_CPUS: u16 = 0x0005;
const BOOT_MENU: u16 = 0x000E;
const MAX_CPUS: u16 = 0x000F;
const FILE_DIR: u16 = 0x0019;
const FILE_FIRST: u16 = 0x0020;

#[derive(Default)]
pub struct FwCfg {
    items: HashMap<u16, Vec<u8>>,
    files: Vec<(String, u16, usize)>,
    selector: u16,
    offset: usize,
}

impl FwCfg {
    pub fn new(ram_bytes: u64, cpus: u16) -> Self {
        let mut f = FwCfg::default();
        f.items.insert(SIGNATURE, b"QEMU".to_vec());
        f.items.insert(ID, 1u32.to_le_bytes().to_vec()); // traditional interface only
        f.items.insert(RAM_SIZE, ram_bytes.to_le_bytes().to_vec());
        f.items.insert(NB_CPUS, cpus.to_le_bytes().to_vec());
        f.items.insert(MAX_CPUS, cpus.to_le_bytes().to_vec());
        f.rebuild_dir();
        f
    }

    /// Asks the firmware to wait for its boot menu key.
    pub fn enable_boot_menu(&mut self) {
        self.items.insert(BOOT_MENU, 1u16.to_le_bytes().to_vec());
    }

    pub fn add_file(&mut self, name: &str, data: Vec<u8>) {
        assert!(name.len() < 56);
        let select = FILE_FIRST + self.files.len() as u16;
        self.files.push((name.to_string(), select, data.len()));
        self.items.insert(select, data);
        self.rebuild_dir();
    }

    /// Contents of a file added with [`FwCfg::add_file`].
    pub fn file(&self, name: &str) -> Option<&[u8]> {
        let (_, select, _) = self.files.iter().find(|f| f.0 == name)?;
        self.items.get(select).map(Vec::as_slice)
    }

    fn rebuild_dir(&mut self) {
        let mut dir = (self.files.len() as u32).to_be_bytes().to_vec();
        let mut sorted = self.files.clone();
        sorted.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, select, size) in sorted {
            dir.extend_from_slice(&(size as u32).to_be_bytes());
            dir.extend_from_slice(&select.to_be_bytes());
            dir.extend_from_slice(&0u16.to_be_bytes());
            let mut n = [0u8; 56];
            n[..name.len()].copy_from_slice(name.as_bytes());
            dir.extend_from_slice(&n);
        }
        self.items.insert(FILE_DIR, dir);
    }
}

impl PortDevice for FwCfg {
    fn save(&mut self, w: &mut crate::state::StateWriter) {
        crate::save_fields!(w, self; selector, offset);
    }

    fn load(&mut self, r: &mut crate::state::StateReader) -> crate::Result<()> {
        crate::load_fields!(r, self; selector, offset);
        Ok(())
    }

    /// Offset 0 = selector (0x510), 1 = data (0x511).
    fn read(&mut self, offset: u16, size: u8) -> u32 {
        if offset != 1 {
            return 0;
        }
        let mut v = 0u32;
        for i in 0..size.min(4) {
            let b = self
                .items
                .get(&self.selector)
                .and_then(|d| d.get(self.offset).copied())
                .unwrap_or(0);
            self.offset += 1;
            v |= (b as u32) << (8 * i);
        }
        v
    }

    fn write(&mut self, offset: u16, _: u8, value: u32) {
        if offset == 0 {
            self.selector = value as u16;
            self.offset = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_and_files() {
        let mut f = FwCfg::new(64 << 20, 1);
        f.add_file("bootorder", b"/hd\n".to_vec());
        f.write(0, 2, 0);
        let sig: Vec<u8> = (0..4).map(|_| f.read(1, 1) as u8).collect();
        assert_eq!(sig, b"QEMU");
        f.write(0, 2, FILE_DIR as u32);
        let count = (0..4).fold(0u32, |a, _| a << 8 | f.read(1, 1));
        assert_eq!(count, 1);
        let entry: Vec<u8> = (0..64).map(|_| f.read(1, 1) as u8).collect();
        assert_eq!(u16::from_be_bytes([entry[4], entry[5]]), FILE_FIRST);
        assert_eq!(&entry[8..17], b"bootorder");
    }
}
