//! ACPI tables for the guest, handed to SeaBIOS or OVMF through fw_cfg with QEMU's
//! "table loader" protocol: the tables live in the fw_cfg file
//! `etc/acpi/tables` (and the RSDP in `etc/acpi/rsdp`), and the commands in
//! `etc/table-loader` tell the firmware where to place them, which fields
//! are pointers to patch with the final addresses and which checksums to
//! fix afterwards.
//!
//! Tables: RSDP (ACPI 1.0 form) -> RSDT -> FADT (-> FACS, DSDT), MADT and,
//! with a TPM, TPM2.
//! The DSDT is generated AML that describes the PCI root bridge and the
//! legacy ISA devices, plus the `\_S5` sleep type used for power off.

use crate::devices::acpi_pm::{PM_BASE, SLP_TYP_S5};
use crate::devices::fwcfg::FwCfg;
use crate::devices::ioapic::IOAPIC_BASE;
use crate::devices::tpm;

const OEM_ID: &[u8; 6] = b"CRDBOX";
const OEM_TABLE_ID: &[u8; 8] = b"CARDBOX ";
pub const SCI_IRQ: u8 = 9;

const TABLES: &str = "etc/acpi/tables";
const RSDP: &str = "etc/acpi/rsdp";
const LOADER: &str = "etc/table-loader";
const TPM_LOG: &str = "etc/tpm/log";
const TPM_LOG_SIZE: u32 = 64 << 10;

/// What the tables describe.
pub struct AcpiConfig {
    /// Top of RAM below 4 GiB: PCI memory starts there.
    pub low_ram_end: u64,
    /// The guest has a local APIC and an I/O APIC (adds the MADT).
    pub apic: bool,
    /// Processors (APIC IDs 0 to cpus-1).
    pub cpus: u8,
    /// There is a TPM (`devices::tpm`).
    pub tpm: bool,
    /// The host has a battery: add a battery and AC adapter the guest can read
    /// (`devices::battery`).
    pub battery: bool,
}

/// Adds the ACPI tables and their loader script to `fw`.
pub fn install(fw: &mut FwCfg, cfg: &AcpiConfig) {
    let mut b = Builder::default();
    let facs = b.add(&facs(), 64);
    let dsdt = b.add_table(&dsdt(cfg), 16);
    let fadt_off = b.add_table(&fadt(), 16);
    b.pointer(fadt_off + 36, 4, facs);
    b.pointer(fadt_off + 40, 4, dsdt);
    b.pointer(fadt_off + 140, 8, dsdt); // X_DSDT
    let mut entries = vec![fadt_off];
    if cfg.apic {
        entries.push(b.add_table(&madt(cfg.cpus), 16));
    }
    if cfg.tpm {
        let off = b.add_table(&tpm2(), 16);
        b.loader
            .extend(add_pointer(TABLES, TPM_LOG, off as u32 + 68, 8));
        entries.push(off);
    }
    let mut rsdt = header(b"RSDT", 1);
    for _ in &entries {
        rsdt.extend_from_slice(&0u32.to_le_bytes());
    }
    let rsdt_off = b.add_table(&rsdt, 16);
    for (i, e) in entries.iter().enumerate() {
        b.pointer(rsdt_off + 36 + 4 * i, 4, *e);
    }
    // Checksums last: they cover the patched pointers.
    let checksums = std::mem::take(&mut b.tables);
    for (off, len) in &checksums {
        b.checksum(TABLES, *off, *len);
    }

    let mut rsdp = Vec::with_capacity(20);
    rsdp.extend_from_slice(b"RSD PTR ");
    rsdp.push(0); // checksum
    rsdp.extend_from_slice(OEM_ID);
    rsdp.push(0); // revision 0: ACPI 1.0, RSDT only
    rsdp.extend_from_slice(&(rsdt_off as u32).to_le_bytes());

    let mut loader = Vec::new();
    loader.extend(allocate(RSDP, 16, ZONE_FSEG));
    loader.extend(allocate(TABLES, 64, ZONE_HIGH));
    if cfg.tpm {
        loader.extend(allocate(TPM_LOG, 1, ZONE_HIGH));
        fw.add_file(TPM_LOG, vec![0; TPM_LOG_SIZE as usize]);
    }
    loader.extend(b.loader);
    loader.extend(add_pointer(RSDP, TABLES, 16, 4));
    loader.extend(add_checksum(RSDP, 8, 0, 20));

    fw.add_file(RSDP, rsdp);
    fw.add_file(TABLES, b.blob);
    fw.add_file(LOADER, loader);
}

// ---- table loader -------------------------------------------------------

const ZONE_HIGH: u8 = 1;
const ZONE_FSEG: u8 = 2;

fn command(cmd: u32, body: &[u8]) -> Vec<u8> {
    let mut e = cmd.to_le_bytes().to_vec();
    e.extend_from_slice(body);
    e.resize(128, 0);
    e
}

fn file_name(name: &str) -> [u8; 56] {
    let mut n = [0u8; 56];
    n[..name.len()].copy_from_slice(name.as_bytes());
    n
}

fn allocate(file: &str, align: u32, zone: u8) -> Vec<u8> {
    let mut b = file_name(file).to_vec();
    b.extend_from_slice(&align.to_le_bytes());
    b.push(zone);
    command(1, &b)
}

/// The `size`-byte field at `offset` in `dest` holds an offset in `src`;
/// the firmware adds the address where it placed `src`.
fn add_pointer(dest: &str, src: &str, offset: u32, size: u8) -> Vec<u8> {
    let mut b = file_name(dest).to_vec();
    b.extend_from_slice(&file_name(src));
    b.extend_from_slice(&offset.to_le_bytes());
    b.push(size);
    command(2, &b)
}

fn add_checksum(file: &str, offset: u32, start: u32, len: u32) -> Vec<u8> {
    let mut b = file_name(file).to_vec();
    for v in [offset, start, len] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    command(3, &b)
}

/// Lays the tables out in one blob and records the loader commands.
#[derive(Default)]
struct Builder {
    blob: Vec<u8>,
    loader: Vec<u8>,
    /// (offset, length) of tables with a standard header (checksummed).
    tables: Vec<(usize, usize)>,
}

impl Builder {
    fn add(&mut self, data: &[u8], align: usize) -> usize {
        let off = self.blob.len().div_ceil(align) * align;
        self.blob.resize(off, 0);
        self.blob.extend_from_slice(data);
        off
    }

    fn add_table(&mut self, data: &[u8], align: usize) -> usize {
        let mut t = data.to_vec();
        let len = t.len() as u32;
        t[4..8].copy_from_slice(&len.to_le_bytes());
        let off = self.add(&t, align);
        self.tables.push((off, t.len()));
        off
    }

    /// The field at `at` (blob offset) points to blob offset `target`.
    fn pointer(&mut self, at: usize, size: usize, target: usize) {
        let v = (target as u64).to_le_bytes();
        self.blob[at..at + size].copy_from_slice(&v[..size]);
        self.loader
            .extend(add_pointer(TABLES, TABLES, at as u32, size as u8));
    }

    fn checksum(&mut self, file: &str, off: usize, len: usize) {
        self.loader
            .extend(add_checksum(file, off as u32 + 9, off as u32, len as u32));
    }
}

// ---- tables ---------------------------------------------------------------

/// Standard 36-byte header; length and checksum are filled in later.
fn header(sig: &[u8; 4], revision: u8) -> Vec<u8> {
    let mut h = Vec::with_capacity(36);
    h.extend_from_slice(sig);
    h.extend_from_slice(&0u32.to_le_bytes()); // length
    h.push(revision);
    h.push(0); // checksum
    h.extend_from_slice(OEM_ID);
    h.extend_from_slice(OEM_TABLE_ID);
    h.extend_from_slice(&1u32.to_le_bytes()); // OEM revision
    h.extend_from_slice(b"CBOX");
    h.extend_from_slice(&1u32.to_le_bytes()); // creator revision
    h
}

fn facs() -> Vec<u8> {
    let mut f = vec![0u8; 64];
    f[0..4].copy_from_slice(b"FACS");
    f[4..8].copy_from_slice(&64u32.to_le_bytes());
    f[32] = 1; // version
    f
}

/// Generic address structure for a system I/O register.
fn gas_io(bits: u8, addr: u64) -> [u8; 12] {
    let mut g = [0u8; 12];
    g[0] = 1; // system I/O
    g[1] = bits;
    g[3] = match bits {
        8 => 1,
        16 => 2,
        _ => 3,
    };
    g[4..12].copy_from_slice(&addr.to_le_bytes());
    g
}

pub const PM1_EVT: u16 = PM_BASE;
pub const PM1_CNT: u16 = PM_BASE + 4;
pub const PM_TMR: u16 = PM_BASE + 8;

/// FADT revision 3 (ACPI 2.0 layout, 244 bytes).
fn fadt() -> Vec<u8> {
    let mut f = header(b"FACP", 3);
    f.resize(244, 0);
    let put32 =
        |f: &mut Vec<u8>, off: usize, v: u32| f[off..off + 4].copy_from_slice(&v.to_le_bytes());
    // 36 FIRMWARE_CTRL, 40 DSDT: patched by the loader.
    f[45] = 0; // preferred PM profile: unspecified
    f[46..48].copy_from_slice(&(SCI_IRQ as u16).to_le_bytes());
    // SMI_CMD = 0: ACPI mode is always on (SCI_EN reads 1).
    put32(&mut f, 56, PM1_EVT as u32);
    put32(&mut f, 64, PM1_CNT as u32);
    put32(&mut f, 76, PM_TMR as u32);
    f[88] = 4; // PM1_EVT_LEN
    f[89] = 2; // PM1_CNT_LEN
    f[91] = 4; // PM_TMR_LEN
    f[96..98].copy_from_slice(&0x0FFFu16.to_le_bytes()); // no C2
    f[98..100].copy_from_slice(&0x0FFFu16.to_le_bytes()); // no C3
    f[108] = 0x32; // CMOS century register
    f[109..111].copy_from_slice(&0x0003u16.to_le_bytes()); // legacy devices, 8042
    // WBINVD, PROC_C1, SLP_BUTTON (none), FIX_RTC, RESET_REG_SUP.
    put32(&mut f, 112, 1 | 1 << 2 | 1 << 5 | 1 << 6 | 1 << 10);
    f[116..128].copy_from_slice(&gas_io(8, 0xCF9)); // RESET_REG
    f[128] = 0x06; // RESET_VALUE: hard reset through 0xCF9
    f[148..160].copy_from_slice(&gas_io(32, PM1_EVT as u64));
    f[172..184].copy_from_slice(&gas_io(16, PM1_CNT as u64));
    f[208..220].copy_from_slice(&gas_io(32, PM_TMR as u64));
    f
}

fn madt(cpus: u8) -> Vec<u8> {
    let mut m = header(b"APIC", 1);
    m.extend_from_slice(&0xFEE0_0000u32.to_le_bytes());
    m.extend_from_slice(&1u32.to_le_bytes()); // PCAT_COMPAT: 8259s present
    for i in 0..cpus.max(1) {
        // Local APIC: processor UID i, APIC ID i, enabled.
        m.extend_from_slice(&[0, 8, i, i, 1, 0, 0, 0]);
    }
    m.extend_from_slice(&[1, 12, 0, 0]); // I/O APIC id 0
    m.extend_from_slice(&(IOAPIC_BASE as u32).to_le_bytes());
    m.extend_from_slice(&0u32.to_le_bytes()); // GSI base
    // ISA IRQ 0 (PIT) on GSI 2; SCI level-triggered, active high.
    m.extend_from_slice(&[2, 10, 0, 0]);
    m.extend_from_slice(&2u32.to_le_bytes());
    m.extend_from_slice(&0u16.to_le_bytes());
    m.extend_from_slice(&[2, 10, 0, SCI_IRQ]);
    m.extend_from_slice(&(SCI_IRQ as u32).to_le_bytes());
    m.extend_from_slice(&0x000Du16.to_le_bytes());
    // LINT1 of every processor is NMI.
    m.extend_from_slice(&[4, 6, 0xFF, 0, 0, 1]);
    m
}

/// The TPM: its registers and the area where a BIOS logs measurements
/// (patched by the loader; UEFI keeps its own log).
fn tpm2() -> Vec<u8> {
    let mut t = header(b"TPM2", 4);
    t.extend_from_slice(&[0; 4]); // client platform
    t.extend_from_slice(&(tpm::BASE + tpm::CONTROL_AREA).to_le_bytes());
    t.extend_from_slice(&7u32.to_le_bytes()); // command response buffer
    t.extend_from_slice(&[0; 12]);
    t.extend_from_slice(&TPM_LOG_SIZE.to_le_bytes());
    t.extend_from_slice(&[0; 8]);
    t
}

/// PCI interrupt routing for every slot and pin: the GSI the PIIX3 PIRQ
/// line of that pin is wired to (`pci::pci_irq`), the same in PIC and
/// I/O APIC mode.
fn pci_routing() -> Vec<u8> {
    use aml::*;
    let entries: Vec<Vec<u8>> = (1u8..32)
        .flat_map(|dev| {
            (0u8..4).map(move |pin| {
                package(&[
                    int((dev as u64) << 16 | 0xFFFF),
                    int(pin as u64),
                    int(0),
                    int(crate::devices::pci::pci_irq(dev, pin) as u64),
                ])
            })
        })
        .collect();
    package(&entries)
}

fn dsdt(cfg: &AcpiConfig) -> Vec<u8> {
    use aml::*;
    let pci_crs = {
        let mut r = Vec::new();
        r.extend(word_space(2, 0, 0xFF)); // bus numbers
        r.extend(io(0xCF8, 8));
        r.extend(word_space(1, 0x0000, 0x0CF7));
        r.extend(word_space(1, 0x0D00, 0xFFFF));
        r.extend(dword_memory(0x000A_0000, 0x000B_FFFF));
        r.extend(dword_memory(cfg.low_ram_end as u32, 0xFEBF_FFFF));
        r
    };
    let isa = [
        isa_device("KBD_", "PNP0303", &[io(0x60, 1), io(0x64, 1), irq(1)]),
        isa_device("MOU_", "PNP0F13", &[irq(12)]),
        isa_device("COM1", "PNP0501", &[io(0x3F8, 8), irq(4)]),
        isa_device("RTC_", "PNP0B00", &[io(0x70, 2), irq(8)]),
        isa_device("PIC_", "PNP0000", &[io(0x20, 2), io(0xA0, 2), irq(2)]),
        isa_device("TMR_", "PNP0100", &[io(0x40, 4), irq(0)]),
        isa_device(
            "DMAC",
            "PNP0200",
            &[io(0x00, 16), io(0x80, 16), io(0xC0, 32)],
        ),
        isa_device("FPU_", "PNP0C04", &[io(0xF0, 1), irq(13)]),
    ]
    .concat();
    let isa_bridge = device("ISA_", &[name("_ADR", &int(0x0001_0000)), isa].concat());
    let pci0 = device(
        "PCI0",
        &[
            name("_HID", &eisa_id("PNP0A03")),
            name("_ADR", &int(0)),
            name("_UID", &int(0)),
            name("_CRS", &resources(&pci_crs)),
            name("_PRT", &pci_routing()),
            isa_bridge,
        ]
        .concat(),
    );
    // Processor devices, matched to the MADT by _UID.
    let cpus: Vec<u8> = (0..cfg.cpus.max(1))
        .flat_map(|i| {
            device(
                &format!("C{i:03X}"),
                &[
                    name("_HID", &string("ACPI0007")),
                    name("_UID", &int(i as u64)),
                ]
                .concat(),
            )
        })
        .collect();
    let tpm = if cfg.tpm {
        device(
            "TPM_",
            &[
                name("_HID", &string("MSFT0101")),
                name("_CID", &string("MSFT0101")),
                name("_UID", &int(1)),
                name("_STA", &int(0xF)),
                name(
                    "_CRS",
                    &resources(&fixed_memory(tpm::BASE as u32, tpm::SIZE as u32)),
                ),
                tpm_dsm(),
            ]
            .concat(),
        )
    } else {
        Vec::new()
    };
    let battery = if cfg.battery {
        battery_devices()
    } else {
        Vec::new()
    };
    let body = [
        scope_root("_SB_", &[pci0, tpm, cpus, battery].concat()),
        // \_S5: SLP_TYPa, SLP_TYPb.
        name(
            "_S5_",
            &package(&[
                int(SLP_TYP_S5 as u64),
                int(SLP_TYP_S5 as u64),
                int(0),
                int(0),
            ]),
        ),
    ]
    .concat();
    let mut t = header(b"DSDT", 2);
    t.extend(body);
    t
}

/// Battery (`PNP0C0A`) and AC adapter (`ACPI0003`) that read the host's power
/// state through the I/O region backed by [`crate::devices::battery`].
fn battery_devices() -> Vec<u8> {
    use crate::devices::battery::{BASE, LEN, SCALE};
    use aml::*;
    // Eight 32-bit fields: present, AC online, _BST state, rate, remaining,
    // voltage, last-full and design capacity.
    let region = operation_region("BATR", 1, BASE as u64, LEN as u64);
    let units = [
        field_unit("PRES", 32),
        field_unit("ACON", 32),
        field_unit("BSTA", 32),
        field_unit("BRAT", 32),
        field_unit("BRMN", 32),
        field_unit("BVOL", 32),
        field_unit("BLFC", 32),
        field_unit("BDCP", 32),
    ]
    .concat();
    let fields = field("BATR", 0x03, &units); // DWordAcc, NoLock, Preserve
    // _STA: 0x1F when a battery is present (bit 4), else 0x0F (slot empty).
    let sta = method(
        "_STA",
        0,
        &[when(&name_ref("PRES"), &give(&int(0x1F))), give(&int(0x0F))].concat(),
    );
    // _BIF and _BST return packages filled from the fields each call.
    let pbif = name(
        "PBIF",
        &package(&[
            int(0),                 // power unit: mW / mWh
            int(0),                 // design capacity (filled below)
            int(0),                 // last full capacity (filled below)
            int(1),                 // battery technology: rechargeable
            int(0),                 // design voltage (filled below)
            int(SCALE as u64 / 10), // design capacity of warning
            int(SCALE as u64 / 20), // design capacity of low
            int(1),                 // capacity granularity 1
            int(1),                 // capacity granularity 2
            string("CardBox"),      // model number
            string("0"),            // serial number
            string("LION"),         // battery type
            string("CardBox"),      // OEM information
        ]),
    );
    let bif = method(
        "_BIF",
        0,
        &[
            store(&name_ref("BDCP"), &index(&name_ref("PBIF"), 1)),
            store(&name_ref("BLFC"), &index(&name_ref("PBIF"), 2)),
            store(&name_ref("BVOL"), &index(&name_ref("PBIF"), 4)),
            give(&name_ref("PBIF")),
        ]
        .concat(),
    );
    let pbst = name("PBST", &package(&[int(0), int(0), int(0), int(0)]));
    let bst = method(
        "_BST",
        0,
        &[
            store(&name_ref("BSTA"), &index(&name_ref("PBST"), 0)),
            store(&name_ref("BRAT"), &index(&name_ref("PBST"), 1)),
            store(&name_ref("BRMN"), &index(&name_ref("PBST"), 2)),
            store(&name_ref("BVOL"), &index(&name_ref("PBST"), 3)),
            give(&name_ref("PBST")),
        ]
        .concat(),
    );
    let bat0 = device(
        "BAT0",
        &[
            name("_HID", &eisa_id("PNP0C0A")),
            name("_UID", &int(0)),
            sta,
            pbif,
            pbst,
            bif,
            bst,
        ]
        .concat(),
    );
    // AC adapter: _PSR returns whether mains power is online.
    let adp0 = device(
        "ADP0",
        &[
            name("_HID", &string("ACPI0003")),
            name("_UID", &int(0)),
            method("_PSR", 0, &give(&name_ref("ACON"))),
            name("_STA", &int(0x0F)),
        ]
        .concat(),
    );
    [region, fields, bat0, adp0].concat()
}

/// `_DSM` of the TPM: the Physical Presence Interface, with which an OS
/// asks the firmware for operations on the TPM at the next boot. Windows
/// logs errors without it; here no operation is offered.
fn tpm_dsm() -> Vec<u8> {
    use aml::*;
    const PPI: [u8; 16] = [
        // 3dddfaa6-361b-4eb4-a424-8d10089d1653
        0xA6, 0xFA, 0xDD, 0x3D, 0x1B, 0x36, 0xB4, 0x4E, 0xA4, 0x24, 0x8D, 0x10, 0x08, 0x9D, 0x16,
        0x53,
    ];
    let zero = || int(0);
    let answers = [
        buffer(&[0xFF, 0x01]),              // functions 0-8 are here
        string("1.3"),                      // version of the interface
        int(1),                             // request: not supported
        package(&[zero(), zero()]),         // no request pending
        zero(),                             // no action to start one
        package(&[zero(), zero(), zero()]), // no request done
        int(3),                             // language: not supported
        int(1),                             // request: not supported
        zero(),                             // whether it may be done: not supported
    ];
    let functions: Vec<u8> = answers
        .iter()
        .enumerate()
        .flat_map(|(i, a)| when(&equal(&arg(2), &int(i as u64)), &give(a)))
        .collect();
    let body = [
        when(&equal(&arg(0), &buffer(&PPI)), &functions),
        give(&buffer(&[0])), // nothing else is known
    ];
    method("_DSM", 4, &body.concat())
}

/// A minimal AML encoder: just what the DSDT above needs.
mod aml {
    /// PkgLength followed by `content` (the length counts its own bytes).
    pub fn pkg(content: &[u8]) -> Vec<u8> {
        let l = content.len();
        let mut out = if l + 1 < 0x40 {
            vec![(l + 1) as u8]
        } else {
            let n = if l + 2 < 1 << 12 {
                2
            } else if l + 3 < 1 << 20 {
                3
            } else {
                4
            };
            let total = l + n;
            let mut v = vec![((n - 1) << 6) as u8 | (total & 0xF) as u8];
            for i in 1..n {
                v.push((total >> (4 + 8 * (i - 1))) as u8);
            }
            v
        };
        out.extend_from_slice(content);
        out
    }

    fn seg(n: &str) -> &[u8] {
        assert_eq!(n.len(), 4, "AML name segments are 4 characters");
        n.as_bytes()
    }

    pub fn int(v: u64) -> Vec<u8> {
        match v {
            0 => vec![0x00],
            1 => vec![0x01],
            2..=0xFF => vec![0x0A, v as u8],
            0x100..=0xFFFF => [&[0x0B][..], &(v as u16).to_le_bytes()].concat(),
            0x1_0000..=0xFFFF_FFFF => [&[0x0C][..], &(v as u32).to_le_bytes()].concat(),
            _ => [&[0x0E][..], &v.to_le_bytes()].concat(),
        }
    }

    pub fn string(v: &str) -> Vec<u8> {
        [&[0x0D][..], v.as_bytes(), &[0]].concat()
    }

    pub fn name(n: &str, value: &[u8]) -> Vec<u8> {
        [&[0x08][..], seg(n), value].concat()
    }

    pub fn scope_root(n: &str, body: &[u8]) -> Vec<u8> {
        [&[0x10][..], &pkg(&[&[b'\\'][..], seg(n), body].concat())].concat()
    }

    pub fn device(n: &str, body: &[u8]) -> Vec<u8> {
        [&[0x5B, 0x82][..], &pkg(&[seg(n), body].concat())].concat()
    }

    pub fn method(n: &str, args: u8, body: &[u8]) -> Vec<u8> {
        [&[0x14][..], &pkg(&[seg(n), &[args], body].concat())].concat()
    }

    /// If (`condition`) { `body` }
    pub fn when(condition: &[u8], body: &[u8]) -> Vec<u8> {
        [&[0xA0][..], &pkg(&[condition, body].concat())].concat()
    }

    pub fn equal(a: &[u8], b: &[u8]) -> Vec<u8> {
        [&[0x93][..], a, b].concat()
    }

    pub fn arg(n: u8) -> Vec<u8> {
        vec![0x68 + n]
    }

    /// Return (`value`)
    pub fn give(value: &[u8]) -> Vec<u8> {
        [&[0xA4][..], value].concat()
    }

    pub fn buffer(data: &[u8]) -> Vec<u8> {
        let c = [&int(data.len() as u64)[..], data].concat();
        [&[0x11][..], &pkg(&c)].concat()
    }

    pub fn package(elems: &[Vec<u8>]) -> Vec<u8> {
        let mut c = vec![elems.len() as u8];
        for e in elems {
            c.extend_from_slice(e);
        }
        [&[0x12][..], &pkg(&c)].concat()
    }

    /// Compressed EISA ID, e.g. "PNP0A03".
    pub fn eisa_id(id: &str) -> Vec<u8> {
        let b = id.as_bytes();
        let l = |c: u8| (c - b'@') as u32 & 0x1F;
        let hex = |c: u8| (c as char).to_digit(16).unwrap();
        let v = (l(b[0]) << 26 | l(b[1]) << 21 | l(b[2]) << 16)
            | hex(b[3]) << 12
            | hex(b[4]) << 8
            | hex(b[5]) << 4
            | hex(b[6]);
        // Stored big-endian in a DWord.
        [&[0x0C][..], &v.swap_bytes().to_le_bytes()].concat()
    }

    /// A Buffer holding a resource template (with its end tag).
    pub fn resources(descriptors: &[u8]) -> Vec<u8> {
        buffer(&[descriptors, &[0x79, 0x00]].concat())
    }

    pub fn io(base: u16, len: u8) -> Vec<u8> {
        let b = base.to_le_bytes();
        vec![0x47, 0x01, b[0], b[1], b[0], b[1], 0x01, len]
    }

    pub fn irq(n: u8) -> Vec<u8> {
        let m = (1u16 << n).to_le_bytes();
        vec![0x22, m[0], m[1]]
    }

    /// Word address space produced by a bridge (type 1 = I/O, 2 = bus).
    pub fn word_space(kind: u8, min: u16, max: u16) -> Vec<u8> {
        let type_flags = if kind == 1 { 0x03 } else { 0x00 };
        let mut d = vec![0x88, 0x0D, 0x00, kind, 0x0C, type_flags];
        for v in [0, min, max, 0, max - min + 1] {
            d.extend_from_slice(&v.to_le_bytes());
        }
        d
    }

    pub fn dword_memory(min: u32, max: u32) -> Vec<u8> {
        let mut d = vec![0x87, 0x17, 0x00, 0x00, 0x0C, 0x03];
        for v in [0, min, max, 0, max - min + 1] {
            d.extend_from_slice(&v.to_le_bytes());
        }
        d
    }

    /// Memory at a fixed address, read and written.
    pub fn fixed_memory(base: u32, len: u32) -> Vec<u8> {
        let mut d = vec![0x86, 9, 0, 1];
        d.extend_from_slice(&base.to_le_bytes());
        d.extend_from_slice(&len.to_le_bytes());
        d
    }

    /// OperationRegion (`space` 1 = SystemIO) at `offset` for `len` bytes.
    pub fn operation_region(n: &str, space: u8, offset: u64, len: u64) -> Vec<u8> {
        [&[0x5B, 0x80][..], seg(n), &[space], &int(offset), &int(len)].concat()
    }

    /// Field inside a region: `flags` is access type | lock | update (3 =
    /// DWordAcc, NoLock, Preserve). `units` is a list of [`field_unit`]s.
    pub fn field(region: &str, flags: u8, units: &[u8]) -> Vec<u8> {
        [
            &[0x5B, 0x81][..],
            &pkg(&[seg(region), &[flags], units].concat()),
        ]
        .concat()
    }

    /// One named field of `bits` bits (under 64) inside a [`field`].
    pub fn field_unit(n: &str, bits: u8) -> Vec<u8> {
        assert!(bits < 0x40);
        [seg(n), &[bits]].concat()
    }

    /// A reference to a named object (a single four-character name).
    pub fn name_ref(n: &str) -> Vec<u8> {
        seg(n).to_vec()
    }

    /// Store (`src` -> `dst`).
    pub fn store(src: &[u8], dst: &[u8]) -> Vec<u8> {
        [&[0x70][..], src, dst].concat()
    }

    /// Index (`obj`, `idx`) as a store target (its own target is null).
    pub fn index(obj: &[u8], idx: u64) -> Vec<u8> {
        [&[0x88][..], obj, &int(idx), &[0x00]].concat()
    }

    pub fn isa_device(n: &str, hid: &str, crs: &[Vec<u8>]) -> Vec<u8> {
        device(
            n,
            &[
                name("_HID", &eisa_id(hid)),
                name("_CRS", &resources(&crs.concat())),
            ]
            .concat(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sum(b: &[u8]) -> u8 {
        b.iter().fold(0u8, |a, x| a.wrapping_add(*x))
    }

    #[test]
    fn aml_encoding() {
        assert_eq!(aml::pkg(&[0; 10])[0], 11);
        let long = aml::pkg(&[0; 100]);
        assert_eq!(&long[..2], &[0x40 | (102 & 0xF), (102 >> 4) as u8]);
        // EISAID("PNP0A03") is 0x030AD041.
        assert_eq!(aml::eisa_id("PNP0A03"), vec![0x0C, 0x41, 0xD0, 0x0A, 0x03]);
        assert_eq!(aml::int(0x1234), vec![0x0B, 0x34, 0x12]);
    }

    /// Runs the loader script the way SeaBIOS does, with the tables at
    /// fixed addresses, and checks pointers and checksums.
    #[test]
    fn loader_links_tables() {
        let mut fw = FwCfg::new(64 << 20, 1);
        install(
            &mut fw,
            &AcpiConfig {
                low_ram_end: 64 << 20,
                apic: true,
                cpus: 4,
                tpm: true,
                battery: true,
            },
        );
        let file = |n: &str| fw.file(n).unwrap().to_vec();
        let mut rsdp = file(RSDP);
        let mut tables = file(TABLES);
        let loader = file(LOADER);
        let (rsdp_at, tables_at) = (0xF0000u64, 0x10_0000u64);
        for e in loader.chunks(128) {
            let cmd = u32::from_le_bytes(e[0..4].try_into().unwrap());
            let name = |o: usize| {
                let n = &e[o..o + 56];
                String::from_utf8(n[..n.iter().position(|&c| c == 0).unwrap()].to_vec()).unwrap()
            };
            let u32_at = |o: usize| u32::from_le_bytes(e[o..o + 4].try_into().unwrap()) as usize;
            match cmd {
                1 => {}
                2 => {
                    let (dest, src, off, size) = (name(4), name(60), u32_at(116), e[120] as usize);
                    let base = match src.as_str() {
                        TABLES => tables_at,
                        TPM_LOG => 0x20_0000,
                        _ => rsdp_at,
                    };
                    let d = if dest == TABLES {
                        &mut tables
                    } else {
                        &mut rsdp
                    };
                    let mut v = [0u8; 8];
                    v[..size].copy_from_slice(&d[off..off + size]);
                    let p = u64::from_le_bytes(v) + base;
                    d[off..off + size].copy_from_slice(&p.to_le_bytes()[..size]);
                }
                3 => {
                    let (f, off, start, len) = (name(4), u32_at(60), u32_at(64), u32_at(68));
                    let d = if f == TABLES { &mut tables } else { &mut rsdp };
                    d[off] = 0;
                    d[off] = 0u8.wrapping_sub(sum(&d[start..start + len]));
                }
                _ => panic!("unknown loader command {cmd}"),
            }
        }
        assert_eq!(sum(&rsdp), 0);
        let rsdt = u32::from_le_bytes(rsdp[16..20].try_into().unwrap()) as u64 - tables_at;
        let table = |at: u64| {
            let at = at as usize;
            let len = u32::from_le_bytes(tables[at + 4..at + 8].try_into().unwrap()) as usize;
            &tables[at..at + len]
        };
        let r = table(rsdt);
        assert_eq!(&r[..4], b"RSDT");
        assert_eq!(sum(r), 0);
        let sigs: Vec<&[u8]> = r[36..]
            .chunks(4)
            .map(|p| &table(u32::from_le_bytes(p.try_into().unwrap()) as u64 - tables_at)[..4])
            .collect();
        assert_eq!(sigs, [b"FACP", b"APIC", b"TPM2"]);
        let tpm = table(u32::from_le_bytes(r[44..48].try_into().unwrap()) as u64 - tables_at);
        assert_eq!((tpm.len(), sum(tpm)), (76, 0));
        assert_eq!(tpm[68..], 0x20_0000u64.to_le_bytes(), "log area");
        let madt_at = u32::from_le_bytes(r[40..44].try_into().unwrap()) as u64 - tables_at;
        let madt = table(madt_at);
        let mut at = 44;
        let mut ids = Vec::new();
        while at < madt.len() {
            if madt[at] == 0 {
                ids.push(madt[at + 3]);
            }
            at += madt[at + 1] as usize;
        }
        assert_eq!(ids, [0, 1, 2, 3]);
        let fadt_at = u32::from_le_bytes(r[36..40].try_into().unwrap()) as u64 - tables_at;
        let fadt = table(fadt_at);
        assert_eq!(sum(fadt), 0);
        let dsdt_at = u32::from_le_bytes(fadt[40..44].try_into().unwrap()) as u64 - tables_at;
        let dsdt = table(dsdt_at);
        assert_eq!(&dsdt[..4], b"DSDT");
        assert_eq!(sum(dsdt), 0);
        let x_dsdt = u64::from_le_bytes(fadt[140..148].try_into().unwrap());
        assert_eq!(x_dsdt - tables_at, dsdt_at);
        let facs_at =
            u32::from_le_bytes(fadt[36..40].try_into().unwrap()) as usize - tables_at as usize;
        assert_eq!(&tables[facs_at..facs_at + 4], b"FACS");
        assert_eq!(facs_at % 64, 0);
    }
}
