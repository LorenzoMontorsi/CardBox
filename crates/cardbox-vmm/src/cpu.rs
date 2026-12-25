use std::fmt;

/// Initial real-mode CPU state: either the architectural reset state (the
/// CPU fetches from the firmware at 0xFFFFFFF0) or the state a BIOS leaves
/// before jumping to a boot sector.
#[derive(Debug, Clone, Copy, Default)]
pub struct BootState {
    pub cs: u16,
    /// Hidden CS base; `cs << 4` except right after reset (0xFFFF0000).
    pub cs_base: u32,
    pub ip: u16,
    pub ss: u16,
    pub sp: u16,
    pub ds: u16,
    pub es: u16,
    /// DL holds the BIOS boot drive number (0x80 = first hard disk).
    pub dx: u16,
}

impl BootState {
    /// x86 reset: CS=F000 with base FFFF0000, IP=FFF0.
    pub fn reset() -> Self {
        BootState {
            cs: 0xF000,
            cs_base: 0xFFFF_0000,
            ip: 0xFFF0,
            dx: 0x0600,
            ..Default::default()
        }
    }

    /// Real mode with `cs:ip`, flat segments at 0 and the stack at `sp`.
    pub fn real_mode(cs: u16, ip: u16, sp: u16, dx: u16) -> Self {
        BootState {
            cs,
            cs_base: (cs as u32) << 4,
            ip,
            sp,
            dx,
            ..Default::default()
        }
    }
}

/// Snapshot of the main guest registers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Registers {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rsp: u64,
    pub rbp: u64,
    pub rip: u64,
    pub rflags: u64,
    pub cs: u16,
    pub ds: u16,
    pub es: u16,
    pub ss: u16,
}

impl fmt::Display for Registers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "RAX={:016x} RBX={:016x} RCX={:016x} RDX={:016x}",
            self.rax, self.rbx, self.rcx, self.rdx
        )?;
        writeln!(
            f,
            "RSI={:016x} RDI={:016x} RSP={:016x} RBP={:016x}",
            self.rsi, self.rdi, self.rsp, self.rbp
        )?;
        write!(
            f,
            "RIP={:016x} RFLAGS={:08x} CS={:04x} DS={:04x} ES={:04x} SS={:04x}",
            self.rip, self.rflags, self.cs, self.ds, self.es, self.ss
        )
    }
}

/// Adjusts CPUID leaf `leaf`/`subleaf` (registers `r` = EAX..EDX) to
/// describe `count` single-threaded cores in one package, for the vCPU
/// with APIC ID `id`. Without this systems see one package per vCPU, and
/// client editions of Windows only use two packages. AMD processors
/// (`amd`) describe the topology in extended leaves of their own.
pub fn cpuid_topology(
    leaf: u32,
    subleaf: u32,
    id: u32,
    count: u32,
    amd: bool,
    r: [u32; 4],
) -> [u32; 4] {
    let count = count.max(1);
    // Bits of the APIC ID that number the cores.
    let shift = 32 - (count - 1).leading_zeros();
    let [mut a, mut b, mut c, mut d] = r;
    match leaf {
        1 => {
            b = (b & 0xFFFF) | count.min(255) << 16 | (id & 0xFF) << 24;
            if count > 1 {
                d |= 1 << 28; // HTT: several logical processors
            } else {
                d &= !(1 << 28);
            }
        }
        4 if a & 0x1F != 0 => {
            // Cache leaves: cores per package; the L3 is shared by all.
            let level = (a >> 5) & 7;
            let sharing = if level >= 3 { count - 1 } else { 0 };
            a = (a & 0x3FFF) | sharing.min(0xFFF) << 14 | (count - 1).min(63) << 26;
        }
        0xB | 0x1F => {
            (a, b, c) = match subleaf {
                0 => (0, 1, 0x100),             // SMT level: one thread per core
                1 => (shift, count, 0x200 | 1), // core level
                n => (0, 0, n & 0xFF),          // no more levels
            };
            d = id;
        }
        // CmpLegacy: the logical processors are cores, not threads.
        0x8000_0001 if amd => c = (c & !2) | ((count > 1) as u32) << 1,
        0x8000_0008 if amd => {
            c = (c & !0xF0FF) | shift.min(15) << 12 | (count - 1).min(255);
        }
        // Caches, like leaf 4.
        0x8000_001D if amd && a & 0x1F != 0 => {
            let sharing = if (a >> 5) & 7 >= 3 { count - 1 } else { 0 };
            a = (a & 0x3FFF) | sharing.min(0xFFF) << 14;
        }
        // APIC ID, core ID with one thread per core, one node.
        0x8000_001E if amd => (a, b, c, d) = (id, id & 0xFF, 0, 0),
        // Extended topology: no levels, leaf 0xB has them.
        0x8000_0026 if amd => (a, b, c, d) = (0, 0, subleaf & 0xFF, id),
        _ => {}
    }
    [a, b, c, d]
}

/// Model-specific registers that AMD processors have and systems use
/// without checking, but that some hypervisors do not provide; the values
/// are those of KVM and writes have no effect. None: no such register.
pub fn extra_msr(msr: u32) -> Option<u64> {
    host_is_amd().then(|| amd_msr(msr)).flatten()
}

/// The host has an AMD (or Hygon) processor.
pub fn host_is_amd() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: CPUID is always available on x86-64.
        #[allow(unused_unsafe)] // safe since Rust 1.94, unsafe before
        let vendor = unsafe { std::arch::x86_64::__cpuid(0) }.ebx;
        vendor == u32::from_le_bytes(*b"Auth") || vendor == u32::from_le_bytes(*b"Hygo")
    }
    #[cfg(not(target_arch = "x86_64"))]
    false
}

fn amd_msr(msr: u32) -> Option<u64> {
    match msr {
        // Performance counters: they do not count.
        0xC001_0000..=0xC001_0007 | 0xC001_0200..=0xC001_020B => Some(0),
        0xC001_0010 => Some(0),       // SYSCFG
        0xC001_0015 => Some(1 << 24), // HWCR: the TSC runs at the P0 frequency
        0xC001_001F => Some(0),       // NB_CFG
        0xC001_0055 => Some(0),       // interrupt pending
        0xC001_1022 => Some(0),       // DC_CFG
        0xC001_1029 => Some(1 << 1),  // DE_CFG: LFENCE serializes
        0xC001_102A => Some(0),       // BU_CFG2
        _ => None,
    }
}

#[cfg(test)]
mod topology_tests {
    use super::{amd_msr, cpuid_topology};

    #[test]
    fn known_and_unknown_msrs() {
        assert_eq!(amd_msr(0xC001_1029), Some(2));
        assert_eq!(amd_msr(0x1234_5678), None);
    }

    #[test]
    fn four_cores() {
        let [_, b, _, d] = cpuid_topology(1, 0, 2, 4, false, [0, 0x0001_0800, 0, 0]);
        assert_eq!(b >> 24, 2);
        assert_eq!((b >> 16) & 0xFF, 4);
        assert!(d & 1 << 28 != 0);
        assert_eq!(
            cpuid_topology(0xB, 1, 3, 4, false, [0; 4]),
            [2, 4, 0x201, 3]
        );
        assert_eq!(
            cpuid_topology(0xB, 0, 3, 4, false, [0; 4]),
            [0, 1, 0x100, 3]
        );
        let [a, ..] = cpuid_topology(4, 0, 0, 4, false, [0x0000_0121, 0, 0, 0]);
        assert_eq!(a >> 26, 3);
        // An Intel host keeps its extended leaves.
        assert_eq!(cpuid_topology(0x8000_0008, 0, 3, 4, false, [7; 4]), [7; 4]);
    }

    #[test]
    fn four_cores_amd() {
        let leaf = |l, r| cpuid_topology(l, 0, 3, 4, true, r);
        assert_eq!(leaf(0x8000_0001, [0; 4])[2], 2);
        // Three bits of core ID and 8 cores on the host: here 2 and 4.
        assert_eq!(
            leaf(0x8000_0008, [9, 9, 0x0001_3007, 9]),
            [9, 9, 0x0001_2003, 9]
        );
        assert_eq!(
            leaf(0x8000_001D, [0x0001_C163, 0, 0, 0])[0],
            3 << 14 | 0x163
        );
        assert_eq!(leaf(0x8000_001D, [0x0000_4121, 0, 0, 0])[0], 0x121);
        assert_eq!(leaf(0x8000_001E, [0xF, 0x107, 1, 0]), [3, 3, 0, 0]);
        // One processor alone.
        let one = cpuid_topology(0x8000_0008, 0, 0, 1, true, [0, 0, 0x3007, 0]);
        assert_eq!(one[2], 0);
    }
}
