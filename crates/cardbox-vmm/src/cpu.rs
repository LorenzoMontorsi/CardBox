use std::fmt;

/// Initial real-mode CPU state, as left by a BIOS before jumping to the
/// boot sector.
#[derive(Debug, Clone, Copy, Default)]
pub struct BootState {
    pub cs: u16,
    pub ip: u16,
    pub ss: u16,
    pub sp: u16,
    pub ds: u16,
    pub es: u16,
    /// DL holds the BIOS boot drive number (0x80 = first hard disk).
    pub dx: u16,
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
