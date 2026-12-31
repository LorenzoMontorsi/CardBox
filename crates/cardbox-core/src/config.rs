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
    /// Boot through UEFI (OVMF, 64-bit; needs hardware acceleration).
    Uefi,
    /// 32-bit UEFI, for the systems and boot loaders made for it.
    Uefi32,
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
            "uefi" | "efi" | "ovmf" => Ok(Firmware::Uefi),
            "uefi32" | "efi32" | "ovmf32" => Ok(Firmware::Uefi32),
            "direct" | "none" => Ok(Firmware::Direct),
            _ => Err(format!(
                "unknown firmware '{s}' (auto, bios, uefi, uefi32, direct)"
            )),
        }
    }
}

impl std::fmt::Display for Firmware {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Firmware::Auto => "auto",
            Firmware::Bios => "bios",
            Firmware::Uefi => "uefi",
            Firmware::Uefi32 => "uefi32",
            Firmware::Direct => "direct",
        })
    }
}

impl Firmware {
    pub fn is_uefi(self) -> bool {
        matches!(self, Firmware::Uefi | Firmware::Uefi32)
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

/// IDE positions: the CD/DVD drive is always the secondary master.
pub const SLOT_PRIMARY_MASTER: u8 = 0;
pub const SLOT_PRIMARY_SLAVE: u8 = 1;
pub const SLOT_SECONDARY_SLAVE: u8 = 3;
/// Slots a hard disk can use.
pub const DISK_SLOTS: [u8; 3] = [
    SLOT_PRIMARY_MASTER,
    SLOT_PRIMARY_SLAVE,
    SLOT_SECONDARY_SLAVE,
];

/// What the hardware clock of the machine shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ClockMode {
    /// Local time for Windows and DOS (going by the OS type), else UTC.
    #[default]
    Auto,
    Utc,
    Local,
}

/// The controller the disks and the CD/DVD drive are attached to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum StorageController {
    /// PIIX3 IDE: two channels, master and slave.
    #[default]
    Ide,
    /// AHCI SATA (Intel ICH9): faster, native command queuing; one port
    /// per slot (slot 2 is the CD/DVD drive).
    Sata,
    /// Paravirtual disks (virtio-blk), one PCI device per disk; the CD/DVD
    /// drive stays on the IDE controller (secondary master).
    Virtio,
}

impl StorageController {
    /// Where `slot` is, in Italian, for the user interface.
    pub fn slot_name(self, slot: u8) -> &'static str {
        match self {
            StorageController::Ide => slot_name(slot),
            StorageController::Sata => match slot {
                0 => "SATA porta 0",
                1 => "SATA porta 1",
                2 => "SATA porta 2",
                _ => "SATA porta 3",
            },
            StorageController::Virtio => match slot {
                0 => "VirtIO disco 0",
                1 => "VirtIO disco 1",
                2 => "IDE secondario master",
                _ => "VirtIO disco 2",
            },
        }
    }
}

/// Where `slot` is on the IDE controller, in Italian.
pub fn slot_name(slot: u8) -> &'static str {
    match slot {
        0 => "IDE primario master",
        1 => "IDE primario slave",
        2 => "IDE secondario master",
        _ => "IDE secondario slave",
    }
}

/// A disk attached to the IDE controller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskAttachment {
    /// Slot: 0 = primary master, 1 = primary slave, 3 = secondary slave.
    pub slot: u8,
    /// Path of the image, absolute or relative to the machine folder.
    pub path: PathBuf,
}

/// What a network adapter is connected to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum NetAttachment {
    /// Built-in NAT: the guest reaches the host's network through CardBox
    /// (DHCP, DNS, TCP and UDP), like VirtualBox's "NAT".
    #[default]
    Nat,
    /// VirtualBox's "internal network": the machines on the same named
    /// network see each other and nothing else (no DHCP server).
    Internal,
    /// VirtualBox's "NAT network": like [`Nat`](Self::Nat), but the machines
    /// on the same named network also see each other. Each machine keeps its
    /// own user-mode NAT to the outside and gets a distinct address, shared
    /// over the same bus as [`Internal`](Self::Internal).
    NatNetwork,
    /// VirtualBox's "host-only": an isolated named network whose machines see
    /// each other and the host, but not the outside. The host gets an address
    /// on the segment; each machine gets a distinct one by DHCP. No driver on
    /// Unix; on Windows the host side uses the bundled TAP adapter.
    HostOnly,
    /// VirtualBox's "bridged": the machine sits directly on the host's physical
    /// network and gets its address from that network. On Windows the host's
    /// TAP adapter is joined to a bridge with the physical card.
    Bridged,
    /// Cable unplugged.
    None,
}

/// Emulated network card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum NicModel {
    /// Intel PRO/1000 MT Desktop (82540EM): drivers in every common OS.
    #[default]
    E1000,
    /// Paravirtual network card (virtio-net): fastest; drivers built into
    /// Linux and the BSDs, virtio-win on Windows.
    Virtio,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Tcp,
    Udp,
}

/// NAT port forwarding: host port -> guest port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortForward {
    pub protocol: Protocol,
    pub host_port: u16,
    pub guest_port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetAdapter {
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub attachment: NetAttachment,
    #[serde(default)]
    pub model: NicModel,
    /// "52:54:00:12:34:56"
    pub mac: String,
    #[serde(default)]
    pub port_forwards: Vec<PortForward>,
    /// Name of the internal network (attachment `internal`).
    #[serde(default = "default_internal_network")]
    pub internal_network: String,
}

fn yes() -> bool {
    true
}

impl NetAdapter {
    pub const MAX: usize = 4;

    /// An enabled NAT adapter with a new random MAC address.
    pub fn new_nat() -> Self {
        NetAdapter {
            enabled: true,
            attachment: NetAttachment::Nat,
            model: NicModel::E1000,
            mac: random_mac(),
            port_forwards: Vec::new(),
            internal_network: default_internal_network(),
        }
    }

    /// The MAC address as bytes, if well formed.
    pub fn mac_bytes(&self) -> Option<[u8; 6]> {
        parse_mac(&self.mac)
    }
}

pub fn default_internal_network() -> String {
    "intnet".into()
}

/// Whether `name` can name an internal network: 1-64 letters, digits,
/// `-`, `_` or `.`, not starting with a dot.
pub fn valid_network_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// A locally administered unicast MAC with the 52:54:00 prefix.
pub fn random_mac() -> String {
    let b = Uuid::new_v4().into_bytes();
    format!("52:54:00:{:02x}:{:02x}:{:02x}", b[0], b[1], b[2])
}

pub fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let parts: Vec<u8> = s
        .split([':', '-'])
        .map(|p| u8::from_str_radix(p, 16).ok())
        .collect::<Option<_>>()?;
    let mac: [u8; 6] = parts.try_into().ok()?;
    (mac[0] & 1 == 0).then_some(mac) // not multicast
}

fn default_network() -> Vec<NetAdapter> {
    vec![NetAdapter::new_nat()]
}

/// Pixels of a screen, written `1920x1080`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Resolution {
    pub width: u16,
    pub height: u16,
}

impl Resolution {
    /// The native resolution of the monitor unless configured.
    pub const DEFAULT: Resolution = Resolution {
        width: 1280,
        height: 800,
    };
}

impl std::fmt::Display for Resolution {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}

impl std::str::FromStr for Resolution {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bad = || format!("`{s}` is not a resolution such as 1920x1080");
        let (w, h) = s.split_once(['x', 'X']).ok_or_else(bad)?;
        let (width, height) = (w.parse().map_err(|_| bad())?, h.parse().map_err(|_| bad())?);
        if !(640..=3840).contains(&width) || !(480..=2160).contains(&height) || width % 8 != 0 {
            return Err(format!(
                "{s}: the resolution goes from 640x480 to 3840x2160, with a width multiple of 8"
            ));
        }
        Ok(Resolution { width, height })
    }
}

impl TryFrom<String> for Resolution {
    type Error = String;

    fn try_from(s: String) -> Result<Self, String> {
        s.parse()
    }
}

impl From<Resolution> for String {
    fn from(r: Resolution) -> String {
        r.to_string()
    }
}

/// The video card. Both are a VGA for the firmware and for systems without
/// a driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GraphicsCard {
    /// Bochs/QEMU standard VGA.
    #[default]
    Vga,
    /// The same with virtio-gpu: the resolution can change while running.
    Virtio,
}

/// Video card settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayConfig {
    /// Video memory in MB (VBE modes need width x height x 4 bytes).
    pub vram_mb: u32,
    /// Native resolution of the monitor, which UEFI and most systems pick
    /// by themselves; None: [`Resolution::DEFAULT`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<Resolution>,
    /// Older machines keep the plain VGA.
    #[serde(default)]
    pub card: GraphicsCard,
    /// With virtio-gpu: the resolution follows the size of the window.
    #[serde(default = "yes")]
    pub auto_resize: bool,
}

impl Default for DisplayConfig {
    fn default() -> Self {
        DisplayConfig {
            vram_mb: 16,
            resolution: None,
            card: GraphicsCard::Virtio,
            auto_resize: true,
        }
    }
}

/// A device the BIOS can boot from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BootDevice {
    Cdrom,
    Disk,
    Floppy,
}

fn default_boot_order() -> Vec<BootDevice> {
    vec![BootDevice::Cdrom, BootDevice::Disk]
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotInfo {
    pub id: Uuid,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Seconds since the Unix epoch.
    pub created: u64,
    /// Taken while the machine ran: it holds the machine state and
    /// resumes running where it was.
    #[serde(default)]
    pub running: bool,
}

/// Which way copied text may go between host and guest.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClipboardMode {
    #[default]
    Disabled,
    ToGuest,
    ToHost,
    Bidirectional,
}

impl ClipboardMode {
    pub fn to_guest(self) -> bool {
        matches!(self, ClipboardMode::ToGuest | ClipboardMode::Bidirectional)
    }

    pub fn to_host(self) -> bool {
        matches!(self, ClipboardMode::ToHost | ClipboardMode::Bidirectional)
    }
}

/// A folder of the host that the guest can use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedFolder {
    /// What the guest sees.
    pub name: String,
    pub path: PathBuf,
    #[serde(default)]
    pub read_only: bool,
}

impl SharedFolder {
    /// Whether every system accepts `name` as the name of a folder.
    fn valid_name(name: &str) -> bool {
        !name.is_empty()
            && name.len() <= 100
            && name.trim() == name
            && !name.starts_with('.')
            && !name.ends_with('.')
            && !name.contains(|c: char| c.is_control() || "/\\:*?\"<>|".contains(c))
    }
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
    /// UEFI: only boot loaders signed with the keys of Microsoft (which
    /// also sign those of the Linux distributions) or of the user.
    #[serde(default)]
    pub secure_boot: bool,
    /// A TPM 2.0 (not with direct boot).
    #[serde(default)]
    pub tpm: bool,
    #[serde(default)]
    pub storage: StorageController,
    #[serde(default)]
    pub disks: Vec<DiskAttachment>,
    /// ISO image in the CD/DVD drive (secondary IDE master).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdrom: Option<PathBuf>,
    #[serde(default = "default_network")]
    pub network: Vec<NetAdapter>,
    #[serde(default)]
    pub display: DisplayConfig,
    /// USB tablet for an absolute pointer (the PS/2 mouse is always there).
    #[serde(default = "yes")]
    pub usb_tablet: bool,
    /// Sound card (Intel HD Audio); machines made before it have none.
    #[serde(default)]
    pub audio: bool,
    /// The guest may listen to the host's microphone.
    #[serde(default)]
    pub audio_input: bool,
    /// Serial port for the agent in the guest, and a CD drive even with no
    /// disc, for the Guest Additions; older machines have neither.
    #[serde(default)]
    pub guest_agent: bool,
    /// What the clipboard shares with the agent.
    #[serde(default)]
    pub clipboard: ClipboardMode,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_folders: Vec<SharedFolder>,
    /// Time of the hardware clock.
    #[serde(default)]
    pub clock: ClockMode,
    /// BIOS boot order.
    #[serde(default = "default_boot_order")]
    pub boot_order: Vec<BootDevice>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub snapshots: Vec<SnapshotInfo>,
}

fn default_os() -> String {
    "Other".to_string()
}

impl VmConfig {
    pub const MIN_UEFI_MEMORY_MB: u32 = 128;
    pub const MIN_MEMORY_MB: u32 = 1;
    pub const MAX_MEMORY_MB: u32 = 65536;
    pub const MAX_CPUS: u32 = 64;
    pub const MIN_VRAM_MB: u32 = 1;
    pub const MAX_VRAM_MB: u32 = 256;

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
            secure_boot: false,
            tpm: false,
            storage: StorageController::Ide,
            disks: Vec::new(),
            cdrom: None,
            network: default_network(),
            display: DisplayConfig::default(),
            usb_tablet: true,
            audio: true,
            audio_input: false,
            guest_agent: true,
            clipboard: ClipboardMode::Disabled,
            shared_folders: Vec::new(),
            clock: ClockMode::Auto,
            boot_order: default_boot_order(),
            description: String::new(),
            snapshots: Vec::new(),
        }
    }

    /// Whether the machine has a CD/DVD drive, maybe empty.
    pub fn has_cd_drive(&self) -> bool {
        self.cdrom.is_some() || self.guest_agent
    }

    /// Whether the hardware clock shows the local time rather than UTC.
    pub fn local_clock(&self) -> bool {
        match self.clock {
            ClockMode::Local => true,
            ClockMode::Utc => false,
            ClockMode::Auto => {
                let os = self.os_type.to_ascii_lowercase();
                ["windows", "reactos", "dos"].iter().any(|s| os.contains(s))
            }
        }
    }

    /// New MAC addresses (for clones, which must not share them).
    pub fn regenerate_macs(&mut self) {
        for n in &mut self.network {
            n.mac = random_mac();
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
        if self.firmware.is_uefi() && self.memory_mb < Self::MIN_UEFI_MEMORY_MB {
            return Err(crate::Error::Invalid(format!(
                "UEFI needs at least {} MB of memory",
                Self::MIN_UEFI_MEMORY_MB
            )));
        }
        if self.secure_boot && !self.firmware.is_uefi() {
            return Err(crate::Error::Invalid(
                "Secure Boot needs the UEFI firmware".into(),
            ));
        }
        if self.tpm && self.firmware == Firmware::Direct {
            return Err(crate::Error::Invalid(
                "the TPM needs a firmware (BIOS or UEFI)".into(),
            ));
        }
        if self.cpus == 0 || self.cpus > Self::MAX_CPUS {
            return Err(crate::Error::Invalid(format!(
                "cpus must be between 1 and {}",
                Self::MAX_CPUS
            )));
        }
        for (i, f) in self.shared_folders.iter().enumerate() {
            let same = |o: &SharedFolder| o.name.to_lowercase() == f.name.to_lowercase();
            if !SharedFolder::valid_name(&f.name) || self.shared_folders[..i].iter().any(same) {
                return Err(crate::Error::Invalid(format!(
                    "'{}' cannot be the name of a shared folder, or is there twice",
                    f.name
                )));
            }
            if !f.path.is_absolute() {
                return Err(crate::Error::Invalid(format!(
                    "the shared folder '{}' needs an absolute path",
                    f.path.display()
                )));
            }
        }
        let mut slots: Vec<u8> = self.disks.iter().map(|d| d.slot).collect();
        slots.sort_unstable();
        if slots.windows(2).any(|w| w[0] == w[1]) {
            return Err(crate::Error::Invalid("two disks use the same slot".into()));
        }
        if slots.iter().any(|s| !DISK_SLOTS.contains(s)) {
            return Err(crate::Error::Invalid(
                "disk slot must be 0, 1 or 3 (2 is the CD/DVD drive)".into(),
            ));
        }
        if !(Self::MIN_VRAM_MB..=Self::MAX_VRAM_MB).contains(&self.display.vram_mb) {
            return Err(crate::Error::Invalid(format!(
                "video memory must be between {} and {} MB",
                Self::MIN_VRAM_MB,
                Self::MAX_VRAM_MB
            )));
        }
        if let Some(r) = self.display.resolution {
            let needed = r.width as u32 * r.height as u32 * 4;
            if needed > self.display.vram_mb << 20 {
                return Err(crate::Error::Invalid(format!(
                    "a resolution of {r} needs {} MB of video memory",
                    needed.div_ceil(1 << 20).next_power_of_two()
                )));
            }
        }
        if self.network.len() > NetAdapter::MAX {
            return Err(crate::Error::Invalid(format!(
                "at most {} network adapters",
                NetAdapter::MAX
            )));
        }
        for (i, n) in self.network.iter().enumerate() {
            if matches!(
                n.attachment,
                NetAttachment::Internal
                    | NetAttachment::NatNetwork
                    | NetAttachment::HostOnly
                    | NetAttachment::Bridged
            ) && !valid_network_name(&n.internal_network)
            {
                return Err(crate::Error::Invalid(format!(
                    "adapter {}: invalid network name '{}' (letters, digits, '-', '_', '.')",
                    i + 1,
                    n.internal_network
                )));
            }
            if n.mac_bytes().is_none() {
                return Err(crate::Error::Invalid(format!(
                    "adapter {}: invalid MAC address '{}'",
                    i + 1,
                    n.mac
                )));
            }
            let mut ports: Vec<(Protocol, u16)> = n
                .port_forwards
                .iter()
                .map(|f| (f.protocol, f.host_port))
                .collect();
            ports.sort_by_key(|&(p, h)| (p as u8, h));
            if ports.windows(2).any(|w| w[0] == w[1]) {
                return Err(crate::Error::Invalid(format!(
                    "adapter {}: a host port is forwarded twice",
                    i + 1
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_configs_get_defaults_and_round_trip() {
        let old = "uuid = \"277a0114-6db5-46dc-a751-fe4bb5f09ea1\"\nname = \"x\"\nmemory_mb = 64\ncpus = 1\n";
        let cfg: VmConfig = toml::from_str(old).unwrap();
        assert_eq!(cfg.network.len(), 1);
        assert!(cfg.network[0].mac_bytes().is_some());
        assert_eq!(cfg.display.vram_mb, 16);
        assert_eq!(cfg.display.resolution, None);
        assert_eq!(
            "1920x1080".parse::<Resolution>().unwrap().to_string(),
            "1920x1080"
        );
        for bad in ["1920", "1366x768", "100x100", "8000x4000"] {
            assert!(bad.parse::<Resolution>().is_err(), "{bad}");
        }
        assert!(cfg.usb_tablet);
        assert!(!cfg.audio && !cfg.audio_input);
        assert!(!cfg.has_cd_drive() && cfg.clipboard == ClipboardMode::Disabled);
        assert!(!cfg.local_clock());
        let windows = VmConfig {
            os_type: "Windows 11".into(),
            ..cfg.clone()
        };
        assert!(windows.local_clock());
        let utc = VmConfig {
            clock: ClockMode::Utc,
            ..windows
        };
        assert!(!utc.local_clock());
        assert_eq!(cfg.boot_order, vec![BootDevice::Cdrom, BootDevice::Disk]);
        cfg.validate().unwrap();
        let back: VmConfig = toml::from_str(&toml::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(back, cfg);
    }

    #[test]
    fn validation() {
        let mut cfg = VmConfig::new("x");
        cfg.network[0].mac = "01:00:00:00:00:00".into();
        assert!(cfg.validate().is_err(), "multicast MAC");
        cfg.network[0].mac = "52:54:00:aa:bb:cc".into();
        cfg.network[0].port_forwards = vec![
            PortForward {
                protocol: Protocol::Tcp,
                host_port: 2222,
                guest_port: 22,
            },
            PortForward {
                protocol: Protocol::Udp,
                host_port: 2222,
                guest_port: 22,
            },
        ];
        cfg.validate().unwrap();
        cfg.network[0].port_forwards[1].protocol = Protocol::Tcp;
        assert!(cfg.validate().is_err(), "same host port twice");
        cfg.network[0].port_forwards.clear();
        cfg.disks.push(DiskAttachment {
            slot: 2,
            path: "a.img".into(),
        });
        assert!(cfg.validate().is_err(), "slot 2 is the CD");
    }
}
