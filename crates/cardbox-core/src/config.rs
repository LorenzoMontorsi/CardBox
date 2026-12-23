use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use uuid::Uuid;

/// Execution engine used to run the guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Accel {
    /// Hardware acceleration if available, otherwise the interpreter.
    #[default]
    Auto,
    /// Hardware acceleration only (WHP on Windows, KVM on Linux).
    Hw,
    /// Portable software interpreter (works everywhere).
    Interp,
}

impl std::str::FromStr for Accel {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Ok(Accel::Auto),
            "hw" | "hardware" => Ok(Accel::Hw),
            "interp" | "interpreter" | "sw" | "software" => Ok(Accel::Interp),
            _ => Err(format!("unknown accelerator '{s}' (auto, hw, interp)")),
        }
    }
}

impl std::fmt::Display for Accel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Accel::Auto => "auto",
            Accel::Hw => "hw",
            Accel::Interp => "interp",
        })
    }
}

/// How the machine starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Firmware {
    /// PC BIOS (SeaBIOS) with hardware acceleration; direct boot on the
    /// interpreter.
    #[default]
    Auto,
    /// Always boot through the BIOS.
    Bios,
    /// Load the boot sector of disk 0 directly at 0000:7C00, without
    /// firmware (works on every backend, no BIOS services).
    Direct,
}

impl std::str::FromStr for Firmware {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Ok(Firmware::Auto),
            "bios" | "seabios" => Ok(Firmware::Bios),
            "direct" | "none" => Ok(Firmware::Direct),
            _ => Err(format!("unknown firmware '{s}' (auto, bios, direct)")),
        }
    }
}

impl std::fmt::Display for Firmware {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Firmware::Auto => "auto",
            Firmware::Bios => "bios",
            Firmware::Direct => "direct",
        })
    }
}

/// Where the guest's first serial port (COM1) goes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase", tag = "mode", content = "path")]
pub enum SerialMode {
    /// Host console (stdout).
    #[default]
    Console,
    /// Append to a file.
    File(PathBuf),
    /// Discard output.
    Disconnected,
}

/// A disk attached to the IDE controller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskAttachment {
    /// Slot: 0 = primary master, 1 = primary slave.
    pub slot: u8,
    /// Path of the image, absolute or relative to the machine folder.
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotInfo {
    pub id: Uuid,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Seconds since the Unix epoch.
    pub created: u64,
}

/// Persistent definition of a virtual machine (stored as `<name>.cbox`, TOML).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmConfig {
    pub uuid: Uuid,
    pub name: String,
    #[serde(default = "default_os")]
    pub os_type: String,
    pub memory_mb: u32,
    pub cpus: u32,
    #[serde(default)]
    pub accel: Accel,
    #[serde(default)]
    pub serial: SerialMode,
    #[serde(default)]
    pub firmware: Firmware,
    #[serde(default)]
    pub disks: Vec<DiskAttachment>,
    /// ISO image in the CD/DVD drive (secondary IDE master).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdrom: Option<PathBuf>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub snapshots: Vec<SnapshotInfo>,
}

fn default_os() -> String {
    "Other".to_string()
}

impl VmConfig {
    pub const MIN_MEMORY_MB: u32 = 1;
    pub const MAX_MEMORY_MB: u32 = 65536;
    pub const MAX_CPUS: u32 = 64;

    pub fn new(name: impl Into<String>) -> Self {
        VmConfig {
            uuid: Uuid::new_v4(),
            name: name.into(),
            os_type: default_os(),
            memory_mb: 64,
            cpus: 1,
            accel: Accel::Auto,
            serial: SerialMode::Console,
            firmware: Firmware::Auto,
            disks: Vec::new(),
            cdrom: None,
            description: String::new(),
            snapshots: Vec::new(),
        }
    }

    pub fn validate(&self) -> crate::Result<()> {
        if !(Self::MIN_MEMORY_MB..=Self::MAX_MEMORY_MB).contains(&self.memory_mb) {
            return Err(crate::Error::Invalid(format!(
                "memory must be between {} and {} MB",
                Self::MIN_MEMORY_MB,
                Self::MAX_MEMORY_MB
            )));
        }
        if self.cpus == 0 || self.cpus > Self::MAX_CPUS {
            return Err(crate::Error::Invalid(format!(
                "cpus must be between 1 and {}",
                Self::MAX_CPUS
            )));
        }
        let mut slots: Vec<u8> = self.disks.iter().map(|d| d.slot).collect();
        slots.sort_unstable();
        if slots.windows(2).any(|w| w[0] == w[1]) {
            return Err(crate::Error::Invalid("two disks use the same slot".into()));
        }
        if slots.iter().any(|&s| s > 1) {
            return Err(crate::Error::Invalid("disk slot must be 0 or 1".into()));
        }
        Ok(())
    }
}
