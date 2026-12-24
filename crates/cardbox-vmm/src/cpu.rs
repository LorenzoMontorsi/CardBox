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
/// with APIC ID `id`.
pub fn cpuid_topology(leaf: u32, subleaf: u32, id: u32, count: u32, r: [u32; 4]) -> [u32; 4] {
    let count = count.max(1);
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
            let shift = 32 - (count - 1).leading_zeros();
            (a, b, c) = match subleaf {
                0 => (0, 1, 0x100),             // SMT level: one thread per core
                1 => (shift, count, 0x200 | 1), // core level
                n => (0, 0, n & 0xFF),          // no more levels
            };
            d = id;
        }
        _ => {}
    }
    [a, b, c, d]
}

#[cfg(test)]
mod topology_tests {
    use super::cpuid_topology;

    #[test]
    fn four_cores() {
        let [_, b, _, d] = cpuid_topology(1, 0, 2, 4, [0, 0x0001_0800, 0, 0]);
        assert_eq!(b >> 24, 2);
        assert_eq!((b >> 16) & 0xFF, 4);
        assert!(d & 1 << 28 != 0);
        assert_eq!(cpuid_topology(0xB, 1, 3, 4, [0; 4]), [2, 4, 0x201, 3]);
        assert_eq!(cpuid_topology(0xB, 0, 3, 4, [0; 4]), [0, 1, 0x100, 3]);
        let [a, ..] = cpuid_topology(4, 0, 0, 4, [0x0000_0121, 0, 0, 0]);
        assert_eq!(a >> 26, 3);
    }
}
