//! SMBIOS (DMI) tables: maker, model, UUID, processors and memory, as the
//! system information of the guest shows them. SeaBIOS and OVMF take them
//! from fw_cfg and put them in memory.

use crate::devices::fwcfg::FwCfg;

const TABLES: &str = "etc/smbios/smbios-tables";
const ANCHOR: &str = "etc/smbios/smbios-anchor";
const MAKER: &str = "CardBox";
const MODEL: &str = "CardBox Virtual Machine";
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Of the firmware images.
const FIRMWARE_DATE: &str = "08/22/2025";
/// SMBIOS 2.8: the last with a 32-bit entry point, which SeaBIOS wants.
const SMBIOS_VERSION: (u8, u8) = (2, 8);

// Handles, as other tables refer to them.
const SYSTEM: u16 = 0x100;
const BOARD: u16 = 0x200;
const CHASSIS: u16 = 0x300;
const PROCESSOR: u16 = 0x400;
const MEMORY_ARRAY: u16 = 0x1000;
const MEMORY_DEVICE: u16 = 0x1100;
const MEMORY_RANGE: u16 = 0x1300;
const BOOT: u16 = 0x2000;
const END: u16 = 0x7F00;
const NONE: u16 = 0xFFFE;

pub struct SmbiosConfig {
    /// Big endian, as written.
    pub uuid: [u8; 16],
    pub uefi: bool,
    pub cpus: u8,
    pub low_ram: u64,
    /// Memory from 4 GiB up.
    pub high_ram: u64,
}

/// One structure: the formatted area, then its strings.
struct Table {
    data: Vec<u8>,
    strings: Vec<u8>,
    count: u8,
}

impl Table {
    fn new(kind: u8, handle: u16) -> Self {
        let mut data = vec![kind, 0];
        data.extend(handle.to_le_bytes());
        Table {
            data,
            strings: Vec::new(),
            count: 0,
        }
    }

    fn bytes(mut self, b: &[u8]) -> Self {
        self.data.extend_from_slice(b);
        self
    }

    fn word(self, v: u16) -> Self {
        self.bytes(&v.to_le_bytes())
    }

    fn dword(self, v: u32) -> Self {
        self.bytes(&v.to_le_bytes())
    }

    fn qword(self, v: u64) -> Self {
        self.bytes(&v.to_le_bytes())
    }

    fn string(mut self, s: &str) -> Self {
        self.strings.extend(s.as_bytes());
        self.strings.push(0);
        self.count += 1;
        self.data.push(self.count);
        self
    }

    fn finish(mut self) -> Vec<u8> {
        self.data[1] = self.data.len() as u8;
        if self.strings.is_empty() {
            self.strings.push(0);
        }
        self.strings.push(0);
        self.data.append(&mut self.strings);
        self.data
    }
}

/// CPUID leaf 1 of the host, which the guest sees too: EAX and EDX.
fn processor_id() -> [u32; 2] {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::__cpuid;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::__cpuid;
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        #[allow(unused_unsafe)] // safe in newer toolchains
        let r = unsafe { __cpuid(1) };
        [r.eax, r.edx]
    }
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    [0, 0]
}

fn tables(cfg: &SmbiosConfig) -> Vec<Vec<u8>> {
    let u = cfg.uuid;
    let serial: String = u.iter().map(|b| format!("{b:02x}")).collect();
    // The first three fields of the UUID are little endian here.
    let uuid = [
        u[3], u[2], u[1], u[0], u[5], u[4], u[7], u[6], u[8], u[9], u[10], u[11], u[12], u[13],
        u[14], u[15],
    ];
    let ram = cfg.low_ram + cfg.high_ram;
    let mb = ram >> 20;
    let [eax, edx] = processor_id();
    let virtual_machine = 1 << 4;
    let uefi = if cfg.uefi { 1 << 3 } else { 0 };
    let mut t = vec![
        Table::new(0, 0) // firmware
            .string(MAKER)
            .string(VERSION)
            .word(0xE800)
            .string(FIRMWARE_DATE)
            .bytes(&[0]) // 64 KiB
            .qword(1 << 3) // characteristics not given
            .bytes(&[0, 1 << 2 | virtual_machine | uefi])
            .bytes(&[0, 0, 0xFF, 0xFF]), // no release, no embedded controller
        Table::new(1, SYSTEM)
            .string(MAKER)
            .string(MODEL)
            .string(VERSION)
            .string(&serial)
            .bytes(&uuid)
            .bytes(&[6]) // power switch
            .bytes(&[0]) // SKU
            .string("Virtual Machine"),
        Table::new(2, BOARD)
            .string(MAKER)
            .string(MODEL)
            .string(VERSION)
            .bytes(&[0, 0, 1, 0]) // serial, asset, motherboard, location
            .word(CHASSIS)
            .bytes(&[0x0A, 0]), // motherboard, no other objects
        Table::new(3, CHASSIS)
            .string(MAKER)
            .bytes(&[1]) // other
            .string(VERSION)
            .bytes(&[0, 0, 3, 3, 3, 2]) // safe states
            .dword(0)
            .bytes(&[0; 5]),
        Table::new(4, PROCESSOR)
            .string("CPU 0")
            .bytes(&[3, 1]) // central processor, other family
            .string(MAKER)
            .dword(eax)
            .dword(edx)
            .string("Virtual CPU")
            .bytes(&[0])
            .word(0) // external clock: unknown
            .word(0)
            .word(0)
            .bytes(&[0x41, 1]) // populated and enabled, other socket
            .word(0xFFFF)
            .word(0xFFFF)
            .word(0xFFFF)
            .bytes(&[0, 0, 0, cfg.cpus, cfg.cpus, cfg.cpus])
            .word(if cfg!(target_pointer_width = "64") {
                1 << 2
            } else {
                1 << 1
            })
            .word(1),
        Table::new(16, MEMORY_ARRAY)
            .bytes(&[3, 3, 3]) // motherboard, system memory, no correction
            .dword((ram >> 10) as u32)
            .word(NONE)
            .word(1)
            .qword(0),
        Table::new(17, MEMORY_DEVICE)
            .word(MEMORY_ARRAY)
            .word(NONE)
            .word(64)
            .word(64)
            .word(mb.min(0x7FFF) as u16)
            .bytes(&[9, 0]) // DIMM
            .string("DIMM 0")
            .bytes(&[0, 7]) // RAM
            .word(1 << 1)
            .word(0)
            .string(MAKER)
            .bytes(&[0, 0, 0, 0])
            .dword(if mb >= 0x7FFF { mb as u32 } else { 0 })
            .word(0)
            .word(0)
            .word(0)
            .word(0),
    ];
    let ranges = [(0, cfg.low_ram), (1 << 32, cfg.high_ram)];
    for (i, (start, len)) in ranges.into_iter().filter(|r| r.1 > 0).enumerate() {
        t.push(
            Table::new(19, MEMORY_RANGE + i as u16)
                .dword((start >> 10) as u32)
                .dword(((start + len - 1) >> 10) as u32)
                .word(MEMORY_ARRAY)
                .bytes(&[1])
                .qword(0)
                .qword(0),
        );
    }
    t.push(Table::new(32, BOOT).bytes(&[0; 7])); // no errors
    t.push(Table::new(127, END));
    t.into_iter().map(Table::finish).collect()
}

fn checksum(b: &[u8]) -> u8 {
    b.iter().fold(0u8, |a, v| a.wrapping_sub(*v))
}

/// The entry point; the firmware fills in the address of the tables.
fn anchor(tables: &[Vec<u8>]) -> Vec<u8> {
    let longest = tables.iter().map(Vec::len).max().unwrap_or(0) as u16;
    let size = tables.iter().map(Vec::len).sum::<usize>() as u16;
    let (major, minor) = SMBIOS_VERSION;
    let mut a = b"_SM_\0\x1F".to_vec();
    a.extend([major, minor]);
    a.extend(longest.to_le_bytes());
    a.extend([0; 6]);
    a.extend(b"_DMI_\0");
    a.extend(size.to_le_bytes());
    a.extend([0; 4]);
    a.extend((tables.len() as u16).to_le_bytes());
    a.push(major << 4 | minor);
    a[21] = checksum(&a[16..]);
    a[4] = checksum(&a);
    a
}

/// Adds the tables to `fw`.
pub fn install(fw: &mut FwCfg, cfg: &SmbiosConfig) {
    let t = tables(cfg);
    fw.add_file(ANCHOR, anchor(&t));
    fw.add_file(TABLES, t.concat());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn well_formed() {
        for (low, high) in [(64 << 20, 0), (3 << 30, 45 << 30)] {
            let cfg = SmbiosConfig {
                uuid: *b"\x00\x11\x22\x33\x44\x55\x66\x77\x88\x99\xAA\xBB\xCC\xDD\xEE\xFF",
                uefi: true,
                cpus: 4,
                low_ram: low,
                high_ram: high,
            };
            let mut fw = FwCfg::new(low + high, 4);
            install(&mut fw, &cfg);
            let a = fw.file(ANCHOR).unwrap();
            assert_eq!(a.len(), 31);
            assert_eq!(checksum(a), 0);
            assert_eq!(checksum(&a[16..]), 0);
            let t = fw.file(TABLES).unwrap();
            assert_eq!(u16::from_le_bytes([a[22], a[23]]) as usize, t.len());

            // Walks the structures as a guest does: lengths of SMBIOS 2.8.
            let (mut at, mut kinds, mut longest) = (0, Vec::new(), 0);
            while at < t.len() {
                let (kind, len) = (t[at], t[at + 1] as usize);
                let expected = match kind {
                    0 => 24,
                    1 => 27,
                    2 => 15,
                    3 => 22,
                    4 => 42,
                    16 => 23,
                    17 => 40,
                    19 => 31,
                    32 => 11,
                    _ => 4,
                };
                assert_eq!(len, expected, "type {kind}");
                if kind == 1 {
                    assert_eq!(t[at + 8..at + 12], [0x33, 0x22, 0x11, 0x00], "UUID");
                }
                if kind == 17 && high > 0 {
                    assert_eq!(t[at + 12..at + 14], [0xFF, 0x7F]);
                    assert_eq!(t[at + 28..at + 32], (48u32 << 10).to_le_bytes());
                }
                let end = t[at + len..].windows(2).position(|w| w == [0, 0]).unwrap();
                longest = longest.max(len + end + 2);
                at += len + end + 2;
                kinds.push(kind);
            }
            let ranges = if high > 0 { vec![19, 19] } else { vec![19] };
            let expected = [&[0, 1, 2, 3, 4, 16, 17][..], &ranges, &[32, 127]].concat();
            assert_eq!(kinds, expected);
            assert_eq!(u16::from_le_bytes([a[28], a[29]]) as usize, kinds.len());
            assert_eq!(u16::from_le_bytes([a[8], a[9]]) as usize, longest);
        }
    }
}
