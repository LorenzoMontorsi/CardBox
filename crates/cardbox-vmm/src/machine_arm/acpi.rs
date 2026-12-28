//! ACPI tables of ARM machines, given to the UEFI firmware through fw_cfg
//! with QEMU's "table loader" protocol, as for a PC (`crate::acpi`). With
//! them the firmware does not show the device tree to the guest.
//!
//! The tables are those of a "hardware reduced" machine: processors and
//! GICv3 (MADT), timers (GTDT), PCI Express (MCFG), console (SPCR). The rest
//! is in the DSDT. The interrupt pins of PCI devices lead nowhere, so the
//! bridge has no `_PRT`: every device sends messages.

use super::*;

const OEM_ID: &[u8; 6] = b"CRDBOX";
const OEM_TABLE_ID: &[u8; 8] = b"CARDBOX ";
const TABLES: &str = "etc/acpi/tables";
const RSDP: &str = "etc/acpi/rsdp";
const LOADER: &str = "etc/table-loader";

/// Adds the tables and their loader script to `fw`. `gicr_size` is the size
/// of the region of the redistributors.
pub fn install(fw: &mut FwCfg, config: &ArmConfig, gicr_size: u64) {
    let mut b = Builder::default();
    let dsdt = b.add(dsdt(config));
    let fadt = b.add(fadt());
    b.pointer(fadt + 140, dsdt);
    let mut entries = vec![
        fadt,
        b.add(madt(config.cpus, gicr_size)),
        b.add(gtdt()),
        b.add(mcfg()),
        b.add(spcr()),
    ];
    if config.tpm.is_some() {
        entries.push(b.add(tpm2()));
    }
    let mut xsdt = header(b"XSDT", 1);
    xsdt.resize(36 + 8 * entries.len(), 0);
    let xsdt = b.add(xsdt);
    for (i, e) in entries.iter().enumerate() {
        b.pointer(xsdt + 36 + 8 * i, *e);
    }

    let mut rsdp = b"RSD PTR \0".to_vec();
    rsdp.extend(OEM_ID);
    rsdp.push(2); // revision: with an XSDT
    rsdp.extend([0; 4]); // no RSDT
    rsdp.extend(36u32.to_le_bytes());
    rsdp.extend((xsdt as u64).to_le_bytes());
    rsdp.extend([0; 4]); // checksum of the whole, reserved

    let mut loader = [allocate(RSDP, 16, 2), allocate(TABLES, 64, 1)].concat();
    loader.extend(b.pointers);
    // Checksums last: they cover the patched pointers.
    for (at, len) in b.tables {
        loader.extend(checksum(TABLES, at + 9, at, len));
    }
    loader.extend(pointer(RSDP, 24));
    loader.extend(checksum(RSDP, 8, 0, 20));
    loader.extend(checksum(RSDP, 32, 0, 36));
    fw.add_file(RSDP, rsdp);
    fw.add_file(TABLES, b.blob);
    fw.add_file(LOADER, loader);
}

// ---- table loader ---------------------------------------------------------

fn command(kind: u32, body: &[&[u8]]) -> Vec<u8> {
    let mut e = kind.to_le_bytes().to_vec();
    e.extend(body.concat());
    e.resize(128, 0);
    e
}

fn file_name(name: &str) -> [u8; 56] {
    let mut n = [0; 56];
    n[..name.len()].copy_from_slice(name.as_bytes());
    n
}

fn allocate(file: &str, align: u32, zone: u8) -> Vec<u8> {
    command(1, &[&file_name(file), &align.to_le_bytes(), &[zone]])
}

/// The 8 bytes at `at` in `dest` are an offset in the tables, which the
/// firmware turns into an address.
fn pointer(dest: &str, at: usize) -> Vec<u8> {
    let (dest, tables) = (file_name(dest), file_name(TABLES));
    command(2, &[&dest, &tables, &(at as u32).to_le_bytes(), &[8]])
}

fn checksum(file: &str, at: usize, start: usize, len: usize) -> Vec<u8> {
    let [at, start, len] = [at, start, len].map(|v| (v as u32).to_le_bytes());
    command(3, &[&file_name(file), &at, &start, &len])
}

#[derive(Default)]
struct Builder {
    blob: Vec<u8>,
    pointers: Vec<u8>,
    /// Offset and length of each table.
    tables: Vec<(usize, usize)>,
}

impl Builder {
    fn add(&mut self, mut table: Vec<u8>) -> usize {
        let len = table.len();
        table[4..8].copy_from_slice(&(len as u32).to_le_bytes());
        let at = self.blob.len().next_multiple_of(16);
        self.blob.resize(at, 0);
        self.blob.extend(table);
        self.tables.push((at, len));
        at
    }

    fn pointer(&mut self, at: usize, target: usize) {
        self.blob[at..at + 8].copy_from_slice(&(target as u64).to_le_bytes());
        self.pointers.extend(pointer(TABLES, at));
    }
}

// ---- tables ---------------------------------------------------------------

/// The standard header; length and checksum are filled in later.
fn header(signature: &[u8; 4], revision: u8) -> Vec<u8> {
    let mut h = signature.to_vec();
    h.extend([0, 0, 0, 0, revision, 0]);
    h.extend(OEM_ID);
    h.extend(OEM_TABLE_ID);
    h.extend(1u32.to_le_bytes());
    h.extend(b"CBOX");
    h.extend(1u32.to_le_bytes());
    h
}

fn put(t: &mut [u8], at: usize, value: &[u8]) {
    t[at..at + value.len()].copy_from_slice(value);
}

/// ACPI 6.3: no fixed hardware, power control through PSCI hypercalls.
fn fadt() -> Vec<u8> {
    const HW_REDUCED: u32 = 1 << 20;
    const PSCI_COMPLIANT: u16 = 1 << 0;
    const PSCI_USE_HVC: u16 = 1 << 1;
    let mut t = header(b"FACP", 6);
    t.resize(276, 0);
    put(&mut t, 112, &HW_REDUCED.to_le_bytes());
    put(&mut t, 129, &(PSCI_COMPLIANT | PSCI_USE_HVC).to_le_bytes());
    t[131] = 3; // minor revision
    put(&mut t, 268, b"CARDBOX "); // hypervisor vendor
    t
}

/// The private interrupt of the performance counters, fixed by the framework.
const PMU_INTERRUPT: u32 = 23;

fn madt(cpus: u8, gicr_size: u64) -> Vec<u8> {
    let mut t = header(b"APIC", 5);
    t.extend([0; 8]); // no local APIC, no flags
    for n in 0..cpus as u32 {
        let mut e = vec![0; 80];
        put(&mut e, 0, &[0x0B, 80]);
        put(&mut e, 4, &n.to_le_bytes()); // interface number
        put(&mut e, 8, &n.to_le_bytes()); // _UID
        put(&mut e, 12, &1u32.to_le_bytes()); // enabled
        put(&mut e, 20, &PMU_INTERRUPT.to_le_bytes());
        put(&mut e, 68, &(n as u64).to_le_bytes()); // MPIDR
        t.extend(e);
    }
    let mut distributor = vec![0; 24];
    put(&mut distributor, 0, &[0x0C, 24]);
    put(&mut distributor, 8, &GICD_BASE.to_le_bytes());
    distributor[20] = 3; // GICv3
    t.extend(distributor);
    let mut redistributors = vec![0x0E, 16, 0, 0];
    redistributors.extend(GICR_BASE.to_le_bytes());
    redistributors.extend((gicr_size as u32).to_le_bytes());
    t.extend(redistributors);
    let mut messages = vec![0x0D, 24, 0, 0, 0, 0, 0, 0];
    messages.extend(MSI_BASE.to_le_bytes());
    messages.extend(1u32.to_le_bytes()); // the next fields count
    messages.extend((MESSAGE_COUNT as u16).to_le_bytes());
    messages.extend((FIRST_MESSAGE as u16).to_le_bytes());
    t.extend(messages);
    t
}

/// The timers of the processors, level-triggered and never stopped.
fn gtdt() -> Vec<u8> {
    const ALWAYS_ON: u32 = 1 << 2;
    let mut t = header(b"GTDT", 2);
    t.extend(u64::MAX.to_le_bytes()); // no counter registers in memory
    t.extend([0; 4]);
    // Secure, non-secure, virtual and hypervisor timers.
    for interrupt in [29u32, 30, 27, 26] {
        t.extend(interrupt.to_le_bytes());
        t.extend(ALWAYS_ON.to_le_bytes());
    }
    t.extend(u64::MAX.to_le_bytes());
    t.extend([0; 8]); // no platform timers
    t
}

fn mcfg() -> Vec<u8> {
    let mut t = header(b"MCFG", 1);
    t.extend([0; 8]);
    t.extend(PCI_ECAM_BASE.to_le_bytes());
    t.extend([0; 8]); // segment 0, bus 0 only
    t
}

fn spcr() -> Vec<u8> {
    let mut t = header(b"SPCR", 2);
    t.resize(80, 0);
    t[36] = 3; // PL011
    put(&mut t, 40, &[0, 32, 0, 3]); // memory, 32-bit registers
    put(&mut t, 44, &UART_BASE.to_le_bytes());
    t[52] = 1 << 3; // interrupt through the GIC
    put(&mut t, 54, &(SPI_BASE + UART_SPI).to_le_bytes());
    t[58] = 7; // 115200 baud
    t[60] = 1; // one stop bit
    t[63] = 3; // ANSI terminal
    put(&mut t, 64, &[0xFF; 4]); // not a PCI device
    t
}

/// The TPM: where its registers are. The firmware has its own log.
fn tpm2() -> Vec<u8> {
    const COMMAND_RESPONSE_BUFFER: u32 = 7;
    let mut t = header(b"TPM2", 4);
    t.extend([0; 4]); // client platform
    t.extend((TPM_BASE + crate::devices::tpm::CONTROL_AREA).to_le_bytes());
    t.extend(COMMAND_RESPONSE_BUFFER.to_le_bytes());
    t
}

fn dsdt(config: &ArmConfig) -> Vec<u8> {
    use aml::*;
    let cpus: Vec<u8> = (0..config.cpus)
        .flat_map(|n| {
            let hid = name("_HID", &string("ACPI0007"));
            device(&format!("C{n:03X}"), &[hid, name("_UID", &int(n as u64))])
        })
        .collect();
    let uart = device(
        "COM0",
        &[
            name("_HID", &string("ARMH0011")),
            name("_UID", &int(0)),
            name(
                "_CRS",
                &resources(&[
                    fixed_memory(UART_BASE as u32, UART_SIZE as u32),
                    interrupt(SPI_BASE + UART_SPI),
                ]),
            ),
        ],
    );
    let ecam = device(
        "RES0",
        &[
            name("_HID", &eisa_id("PNP0C02")),
            name("_UID", &int(0)),
            name(
                "_CRS",
                &resources(&[fixed_memory(PCI_ECAM_BASE as u32, pcie::ECAM_SIZE as u32)]),
            ),
        ],
    );
    let tpm = match config.tpm {
        Some(_) => device(
            "TPM0",
            &[
                name("_HID", &string("MSFT0101")),
                name("_CID", &string("MSFT0101")),
                name("_UID", &int(0)),
                name(
                    "_CRS",
                    &resources(&[fixed_memory(TPM_BASE as u32, tpm::SIZE as u32)]),
                ),
            ],
        ),
        None => Vec::new(),
    };
    let (memory, io) = (PCI_MEMORY_BASE as u32, PCI_IO_BASE as u32);
    let ports = pcie::IO_WINDOW_SIZE as u32;
    let pci = device(
        "PCI0",
        &[
            name("_HID", &eisa_id("PNP0A08")),
            name("_CID", &eisa_id("PNP0A03")),
            name("_SEG", &int(0)),
            name("_BBN", &int(0)),
            name("_UID", &int(0)),
            name("_CCA", &int(1)), // coherent
            name(
                "_CRS",
                &resources(&[
                    bus_range(0, 0),
                    dword_space(0, 1, memory, io - 1, 0),
                    dword_space(1, 3, PCI_FIRST_PORT, ports - 1, io),
                ]),
            ),
            osc(),
            // Interrupt pins: only the sound card needs its own.
            name(
                "_PRT",
                &package(&[package(&[
                    int((AUDIO_DEV as u64) << 16 | 0xFFFF),
                    int(0),
                    b"LNKA".to_vec(),
                    int(0),
                ])]),
            ),
        ],
    );
    let line = resources(&[interrupt(SPI_BASE + AUDIO_SPI)]);
    let link = device(
        "LNKA",
        &[
            name("_HID", &eisa_id("PNP0C0F")),
            name("_UID", &int(0)),
            name("_PRS", &line),
            name("_CRS", &line),
            method("_SRS", 1, &[]), // it cannot be changed
            method("_DIS", 0, &[]),
        ],
    );
    let mut t = header(b"DSDT", 2);
    t.extend(scope_root("_SB_", &[cpus, uart, ecam, tpm, link, pci]));
    t
}

/// `_OSC` of the PCI Express bridge: the guest asks for features to manage
/// (hot plug, error reports, ...) and gets none, as there are none.
fn osc() -> Vec<u8> {
    use aml::*;
    const PCI_EXPRESS: [u8; 16] = [
        // 33db4d5b-1ff7-401c-9657-7441c03dd766
        0x5B, 0x4D, 0xDB, 0x33, 0xF7, 0x1F, 0x1C, 0x40, 0x96, 0x57, 0x74, 0x41, 0xC0, 0x3D, 0xD7,
        0x66,
    ];
    const UNKNOWN_ID: u64 = 1 << 2;
    const UNKNOWN_REVISION: u64 = 1 << 3;
    const MASKED: u64 = 1 << 4;
    let (status, control) = (b"CDW1", b"CDW3");
    let answer = [
        dword_field(&arg(3), 8, "CDW3"),
        when(control, &[or(status, MASKED), store(&int(0), control)]),
        when(
            &not(&equal(&arg(1), &int(1))),
            &[or(status, UNKNOWN_REVISION)],
        ),
        give(&arg(3)),
    ];
    let body = [
        dword_field(&arg(3), 0, "CDW1"),
        when(&equal(&arg(0), &buffer(&PCI_EXPRESS)), &answer),
        or(status, UNKNOWN_ID),
        give(&arg(3)),
    ];
    method("_OSC", 4, &body)
}

/// Just the AML that the DSDT above needs.
mod aml {
    fn pkg(content: &[u8]) -> Vec<u8> {
        // The length counts its own bytes.
        let mut out = match content.len() {
            n @ 0..0x3F => vec![n as u8 + 1],
            n @ 0x3F..0xFFE => vec![0x40 | (n + 2) as u8 & 0xF, ((n + 2) >> 4) as u8],
            n => {
                let n = n + 3;
                assert!(n < 1 << 20);
                vec![0x80 | n as u8 & 0xF, (n >> 4) as u8, (n >> 12) as u8]
            }
        };
        out.extend(content);
        out
    }

    fn segment(n: &str) -> &[u8] {
        assert_eq!(n.len(), 4, "AML names have 4 characters");
        n.as_bytes()
    }

    pub fn int(v: u64) -> Vec<u8> {
        match v {
            0 | 1 => vec![v as u8],
            2..=0xFF => vec![0x0A, v as u8],
            0x100..=0xFFFF => [&[0x0B], &v.to_le_bytes()[..2]].concat(),
            0x1_0000..=0xFFFF_FFFF => [&[0x0C], &v.to_le_bytes()[..4]].concat(),
            _ => [&[0x0E], &v.to_le_bytes()[..]].concat(),
        }
    }

    pub fn string(v: &str) -> Vec<u8> {
        [&[0x0D], v.as_bytes(), &[0]].concat()
    }

    pub fn name(n: &str, value: &[u8]) -> Vec<u8> {
        [&[0x08], segment(n), value].concat()
    }

    pub fn scope_root(n: &str, body: &[Vec<u8>]) -> Vec<u8> {
        let content = [b"\\", segment(n), &body.concat()].concat();
        [&[0x10], &pkg(&content)[..]].concat()
    }

    pub fn device(n: &str, body: &[Vec<u8>]) -> Vec<u8> {
        let content = [segment(n), &body.concat()].concat();
        [&[0x5B, 0x82], &pkg(&content)[..]].concat()
    }

    pub fn method(n: &str, args: u8, body: &[Vec<u8>]) -> Vec<u8> {
        let content = [segment(n), &[args], &body.concat()].concat();
        [&[0x14], &pkg(&content)[..]].concat()
    }

    pub fn when(condition: &[u8], body: &[Vec<u8>]) -> Vec<u8> {
        let content = [condition, &body.concat()].concat();
        [&[0xA0], &pkg(&content)[..]].concat()
    }

    pub fn equal(a: &[u8], b: &[u8]) -> Vec<u8> {
        [&[0x93], a, b].concat()
    }

    pub fn not(a: &[u8]) -> Vec<u8> {
        [&[0x92], a].concat()
    }

    pub fn arg(n: u8) -> Vec<u8> {
        vec![0x68 + n]
    }

    pub fn give(value: &[u8]) -> Vec<u8> {
        [&[0xA4], value].concat()
    }

    pub fn store(value: &[u8], to: &[u8]) -> Vec<u8> {
        [&[0x70], value, to].concat()
    }

    /// `target` |= `bits`
    pub fn or(target: &[u8], bits: u64) -> Vec<u8> {
        [&[0x7D], target, &int(bits), target].concat()
    }

    /// Names the 32 bits at `at` in a buffer.
    pub fn dword_field(buffer: &[u8], at: u64, n: &str) -> Vec<u8> {
        [&[0x8A], buffer, &int(at), segment(n)].concat()
    }

    pub fn buffer(data: &[u8]) -> Vec<u8> {
        let content = [&int(data.len() as u64), data].concat();
        [&[0x11], &pkg(&content)[..]].concat()
    }

    pub fn package(elements: &[Vec<u8>]) -> Vec<u8> {
        let content = [&[elements.len() as u8], &elements.concat()[..]].concat();
        [&[0x12], &pkg(&content)[..]].concat()
    }

    /// Compressed EISA ID, such as "PNP0A03".
    pub fn eisa_id(id: &str) -> Vec<u8> {
        let (letters, digits) = id.split_at(3);
        let vendor = letters
            .bytes()
            .fold(0, |v, c| v << 5 | (c - b'@') as u32 & 0x1F);
        let product = u32::from_str_radix(digits, 16).unwrap();
        [&[0x0C], &(vendor << 16 | product).to_be_bytes()[..]].concat()
    }

    pub fn resources(descriptors: &[Vec<u8>]) -> Vec<u8> {
        buffer(&[&descriptors.concat()[..], &[0x79, 0]].concat())
    }

    /// Memory at a fixed address, read and written.
    pub fn fixed_memory(base: u32, len: u32) -> Vec<u8> {
        [
            &[0x86, 9, 0, 1],
            &base.to_le_bytes()[..],
            &len.to_le_bytes(),
        ]
        .concat()
    }

    /// A level-triggered interrupt, active high, not shared.
    pub fn interrupt(n: u32) -> Vec<u8> {
        [&[0x89, 6, 0, 1, 1], &n.to_le_bytes()[..]].concat()
    }

    pub fn bus_range(first: u16, last: u16) -> Vec<u8> {
        let mut d = vec![0x88, 13, 0, 2, 0x0C, 0];
        for v in [0, first, last, 0, last - first + 1] {
            d.extend(v.to_le_bytes());
        }
        d
    }

    /// Addresses that a bridge passes on: `kind` 0 memory, 1 I/O; `offset`
    /// is added to them on the side of the processor.
    pub fn dword_space(kind: u8, flags: u8, first: u32, last: u32, offset: u32) -> Vec<u8> {
        let mut d = vec![0x87, 23, 0, kind, 0x0C, flags];
        for v in [0, first, last, offset, last - first + 1] {
            d.extend(v.to_le_bytes());
        }
        d
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aml_encoding() {
        assert_eq!(aml::eisa_id("PNP0A03"), [0x0C, 0x41, 0xD0, 0x0A, 0x03]);
        assert_eq!(aml::int(0x1234), [0x0B, 0x34, 0x12]);
        assert_eq!(aml::buffer(&[0; 0x3C])[..2], [0x11, 0x3F]);
        // 102 bytes: the two of the length, the size (2) and the data.
        assert_eq!(aml::buffer(&[0; 98])[..3], [0x11, 0x46, 0x06]);
    }

    /// Runs the loader script as the firmware does.
    #[test]
    fn the_loader_links_the_tables() {
        let mut fw = FwCfg::new(1 << 30, 2);
        let boot = ArmBoot::Uefi {
            code: Vec::new(),
            vars: PathBuf::new(),
            order: Vec::new(),
        };
        let mut config = ArmConfig::new(boot);
        config.cpus = 2;
        config.tpm = Some(PathBuf::new());
        install(&mut fw, &config, 0x200_0000);
        const AT: u64 = 0x8000_0000;
        let sum = |b: &[u8]| b.iter().fold(0u8, |a, x| a.wrapping_add(*x));
        let mut rsdp = fw.file(RSDP).unwrap().to_vec();
        let mut tables = fw.file(TABLES).unwrap().to_vec();
        for e in fw.file(LOADER).unwrap().chunks(128) {
            let number = |at: usize| u32::from_le_bytes(*e[at..].first_chunk().unwrap()) as usize;
            let file = if e[4..].starts_with(TABLES.as_bytes()) {
                &mut tables
            } else {
                &mut rsdp
            };
            match number(0) {
                1 => {}
                2 => {
                    let field = &mut file[number(116)..][..8];
                    let v = u64::from_le_bytes(field.try_into().unwrap());
                    field.copy_from_slice(&(v + AT).to_le_bytes());
                }
                3 => {
                    let s = sum(&file[number(64)..][..number(68)]);
                    file[number(60)] = 0u8.wrapping_sub(s);
                }
                n => panic!("unknown command {n}"),
            }
        }
        assert_eq!((sum(&rsdp[..20]), sum(&rsdp)), (0, 0));
        let table = |b: &[u8]| {
            let at = (u64::from_le_bytes(*b.first_chunk().unwrap()) - AT) as usize;
            let len = u32::from_le_bytes(*tables[at + 4..].first_chunk().unwrap());
            let t = &tables[at..at + len as usize];
            assert_eq!(sum(t), 0);
            t
        };
        let xsdt = table(&rsdp[24..]);
        let found: Vec<_> = xsdt[36..].chunks(8).map(table).collect();
        let names: Vec<_> = found.iter().map(|t| &t[..4]).collect();
        assert_eq!(
            names,
            [b"FACP", b"APIC", b"GTDT", b"MCFG", b"SPCR", b"TPM2"]
        );
        assert_eq!(&table(&found[0][140..])[..4], b"DSDT");
        assert_eq!(found[1].len(), 44 + 2 * 80 + 24 + 16 + 24);
        assert_eq!(found[2].len(), 96);
    }
}
