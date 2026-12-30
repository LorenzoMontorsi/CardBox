//! The settings page: a draft copy of the selected machine's configuration
//! that the page edits and "Salva" writes back.

use crate::lang::{tr, ts};
use crate::{AppWindow, BootItem, DiskSlot, FolderItem, NetItem, Settings, VmManager};
use anyhow::{bail, Context, Result};
use cardbox_core::config::{slot_name, DISK_SLOTS};
use cardbox_core::disk::{self, DiskFormat};
use cardbox_core::{
    Accel, BootDevice, ClipboardMode, ClockMode, DiskAttachment, Firmware, GraphicsCard,
    NetAdapter, NetAttachment, NicModel, PortForward, Protocol, Resolution, SerialMode,
    SharedFolder, StorageController, VmConfig,
};
use slint::{ComponentHandle, Model, ModelRc, SharedString, StandardListViewItem, VecModel};
use std::path::{Path, PathBuf};

/// Video memory choices of the page, in MB.
const VRAM_CHOICES: [u32; 7] = [4, 8, 16, 32, 64, 128, 256];
/// Resolutions offered (the first entry of the list is "automatic").
const RESOLUTIONS: [(u16, u16); 10] = [
    (1024, 768),
    (1280, 720),
    (1280, 800),
    (1440, 900),
    (1600, 900),
    (1680, 1050),
    (1920, 1080),
    (1920, 1200),
    (2560, 1440),
    (3840, 2160),
];
/// Devices the BIOS can boot from (no floppy controller).
/// As listed in the settings page.
const CLIPBOARD_MODES: [ClipboardMode; 4] = [
    ClipboardMode::Disabled,
    ClipboardMode::ToGuest,
    ClipboardMode::ToHost,
    ClipboardMode::Bidirectional,
];
const BOOT_DEVICES: [BootDevice; 2] = [BootDevice::Cdrom, BootDevice::Disk];

pub struct Draft {
    pub cfg: VmConfig,
    /// Every boot device in order, with whether it is enabled.
    boot: Vec<(BootDevice, bool)>,
    /// Disks made with "Nuovo…" and not saved yet: deleted if the draft
    /// is dropped unsaved, so that cancelling leaves no stray files.
    created: Vec<PathBuf>,
}

impl Draft {
    /// The draft was saved as `saved`: keep the new disks it uses.
    pub fn commit(&mut self, m: &VmManager, saved: &VmConfig) {
        let used: Vec<PathBuf> = saved
            .disks
            .iter()
            .map(|a| m.resolve_disk(saved, &a.path))
            .collect();
        self.created.retain(|p| !used.contains(p));
        self.discard_created();
    }

    fn discard_created(&mut self) {
        for p in self.created.drain(..) {
            if let Err(e) = std::fs::remove_file(&p) {
                log::warn!("cannot remove {}: {e}", p.display());
            }
        }
    }
}

impl Drop for Draft {
    fn drop(&mut self) {
        self.discard_created();
    }
}

impl Draft {
    pub fn new(cfg: &VmConfig) -> Self {
        let mut cfg = cfg.clone();
        while cfg.network.len() < NetAdapter::MAX {
            let mut n = NetAdapter::new_nat();
            n.enabled = false;
            cfg.network.push(n);
        }
        let mut boot: Vec<(BootDevice, bool)> = cfg.boot_order.iter().map(|&d| (d, true)).collect();
        for d in BOOT_DEVICES {
            if !boot.iter().any(|(b, _)| *b == d) {
                boot.push((d, false));
            }
        }
        boot.retain(|(d, _)| BOOT_DEVICES.contains(d));
        Draft {
            cfg,
            boot,
            created: Vec::new(),
        }
    }
}

fn boot_name(d: BootDevice) -> &'static str {
    match d {
        BootDevice::Cdrom => "CD/DVD",
        BootDevice::Disk => ts!("Disco fisso", "Hard disk"),
        BootDevice::Floppy => "Floppy",
    }
}

fn human(bytes: u64) -> String {
    let mb = bytes as f64 / (1024.0 * 1024.0);
    if mb >= 1024.0 {
        format!("{:.1} GB", mb / 1024.0)
    } else {
        format!("{mb:.0} MB")
    }
}

/// Fills the whole page from a draft (after selecting a machine).
pub fn load(ui: &AppWindow, m: &VmManager, d: &Draft, locked: bool) {
    let s = ui.global::<Settings>();
    let c = &d.cfg;
    s.set_name(c.name.as_str().into());
    s.set_os(c.os_type.as_str().into());
    s.set_description(c.description.as_str().into());
    s.set_host_memory(cardbox_vmm::host::memory_mb().unwrap_or(8192) as i32);
    s.set_host_cpus(cardbox_vmm::host::cpus() as i32);
    s.set_memory(c.memory_mb as i32);
    s.set_cpus(c.cpus as i32);
    s.set_accel(match c.accel {
        Accel::Auto => 0,
        Accel::Hw => 1,
        Accel::Interp => 2,
    });
    s.set_firmware(match c.firmware {
        Firmware::Auto => 0,
        Firmware::Bios => 1,
        Firmware::Direct => 2,
        Firmware::Uefi => 3,
        Firmware::Uefi32 => 4,
    });
    s.set_secure_boot(c.secure_boot);
    s.set_tpm(c.tpm);
    s.set_clock(match c.clock {
        ClockMode::Auto => 0,
        ClockMode::Utc => 1,
        ClockMode::Local => 2,
    });
    let vram = VRAM_CHOICES
        .iter()
        .position(|&v| v >= c.display.vram_mb)
        .unwrap_or(VRAM_CHOICES.len() - 1);
    s.set_vram_index(vram as i32);
    let mut resolutions = vec![tr!(
        "Automatica ({})",
        "Automatic ({})",
        Resolution::DEFAULT
    )];
    resolutions.extend(RESOLUTIONS.iter().map(|(w, h)| format!("{w}x{h}")));
    let chosen = c.display.resolution.map(|r| r.to_string());
    let index = chosen.map_or(0, |r| {
        resolutions.iter().position(|x| *x == r).unwrap_or_else(|| {
            resolutions.push(r); // set from the command line
            resolutions.len() - 1
        })
    });
    let list: Vec<slint::SharedString> = resolutions.iter().map(Into::into).collect();
    s.set_resolutions(slint::ModelRc::new(slint::VecModel::from(list)));
    s.set_resolution_index(index as i32);
    s.set_graphics((c.display.card == GraphicsCard::Virtio) as i32);
    s.set_auto_resize(c.display.auto_resize);
    s.set_usb_tablet(c.usb_tablet);
    s.set_audio(c.audio);
    s.set_audio_input(c.audio_input);
    s.set_guest_agent(c.guest_agent);
    let mode = CLIPBOARD_MODES.iter().position(|m| *m == c.clipboard);
    s.set_clipboard(mode.unwrap_or(0) as i32);
    s.set_storage_controller(match c.storage {
        StorageController::Ide => 0,
        StorageController::Sata => 1,
        StorageController::Virtio => 2,
    });
    let (mode, path) = match &c.serial {
        SerialMode::Console => (0, String::new()),
        SerialMode::File(p) => (1, p.display().to_string()),
        SerialMode::Disconnected => (2, String::new()),
    };
    s.set_serial_mode(mode);
    s.set_serial_path(path.into());
    s.set_locked(locked);
    s.set_dirty(false);
    refresh(ui, m, d);
}

/// Refreshes the lists (storage, boot order, adapters) after an edit.
pub fn refresh(ui: &AppWindow, m: &VmManager, d: &Draft) {
    let s = ui.global::<Settings>();
    let c = &d.cfg;
    let mut slots = Vec::new();
    for slot in [0u8, 1, 2, 3] {
        let cdrom = slot == 2;
        let path = if cdrom {
            c.cdrom.clone()
        } else {
            c.disks
                .iter()
                .find(|a| a.slot == slot)
                .map(|a| a.path.clone())
        };
        let (image, detail) = match &path {
            None => (String::new(), String::new()),
            Some(p) if cdrom => (
                file_name(p),
                std::fs::metadata(p)
                    .map(|md| format!("{} · {}", human(md.len()), p.display()))
                    .unwrap_or_else(|_| {
                        tr!("file non trovato: {}", "file not found: {}", p.display())
                    }),
            ),
            Some(p) => {
                let full = m.resolve_disk(c, p);
                let detail = match disk::open_disk(&full, true) {
                    Ok(img) => tr!(
                        "{} · {} virtuali, {} usati · {}",
                        "{} · {} virtual, {} used · {}",
                        img.format(),
                        human(img.sector_count() * disk::SECTOR_SIZE as u64),
                        human(img.allocated_bytes()),
                        full.display()
                    ),
                    Err(e) => tr!("non disponibile: {e}", "not available: {e}"),
                };
                (file_name(p), detail)
            }
        };
        slots.push(DiskSlot {
            slot: slot as i32,
            position: crate::lang::place(slot_name(slot)).into(),
            empty: path.is_none(),
            image: image.into(),
            detail: detail.into(),
            cdrom,
        });
    }
    s.set_slots(ModelRc::new(VecModel::from(slots)));

    show_folders(ui, d);

    let boot: Vec<BootItem> = d
        .boot
        .iter()
        .map(|&(dev, on)| BootItem {
            name: boot_name(dev).into(),
            enabled: on,
        })
        .collect();
    s.set_boot(ModelRc::new(VecModel::from(boot)));

    let adapters: Vec<NetItem> = c
        .network
        .iter()
        .map(|n| {
            let fwd: Vec<StandardListViewItem> = n
                .port_forwards
                .iter()
                .map(|f| {
                    let p = match f.protocol {
                        Protocol::Tcp => "TCP",
                        Protocol::Udp => "UDP",
                    };
                    StandardListViewItem::from(SharedString::from(format!(
                        "{p}   host {}  →  guest {}",
                        f.host_port, f.guest_port
                    )))
                })
                .collect();
            NetItem {
                enabled: n.enabled,
                attachment: match n.attachment {
                    NetAttachment::Nat => 0,
                    NetAttachment::None => 1,
                    NetAttachment::Internal => 2,
                    NetAttachment::NatNetwork => 3,
                    NetAttachment::HostOnly => 4,
                    NetAttachment::Bridged => 5,
                },
                model: match n.model {
                    NicModel::E1000 => 0,
                    NicModel::Virtio => 1,
                },
                mac: n.mac.as_str().into(),
                intnet: n.internal_network.as_str().into(),
                forwards: ModelRc::new(VecModel::from(fwd)),
            }
        })
        .collect();
    s.set_adapters(ModelRc::new(VecModel::from(adapters)));
}

fn show_folders(ui: &AppWindow, d: &Draft) {
    let folders: Vec<FolderItem> = d
        .cfg
        .shared_folders
        .iter()
        .map(|f| FolderItem {
            name: f.name.as_str().into(),
            path: f.path.display().to_string().into(),
            read_only: f.read_only,
            missing: !f.path.is_dir(),
        })
        .collect();
    let model = ModelRc::new(VecModel::from(folders));
    ui.global::<Settings>().set_folders(model);
}

/// "Aggiungi cartella…", through the system's dialog.
pub fn folder_add(d: &mut Draft) -> Result<bool> {
    let Some(path) = rfd::FileDialog::new()
        .set_title(ts!(
            "Scegli la cartella da condividere",
            "Choose the folder to share"
        ))
        .pick_folder()
    else {
        return Ok(false);
    };
    let name = folder_name(&path, &d.cfg.shared_folders);
    d.cfg.shared_folders.push(SharedFolder {
        name,
        path,
        read_only: false,
    });
    Ok(true)
}

/// A free name for a folder: its own, if it has one (a whole disk does not).
fn folder_name(path: &Path, others: &[SharedFolder]) -> String {
    let own = path
        .file_name()
        .map(|n| n.to_string_lossy().trim_matches(['.', ' ']).to_string())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| ts!("Disco", "Disk").into());
    let taken = |n: &str| {
        let n = n.to_lowercase();
        others.iter().any(|f| f.name.to_lowercase() == n)
    };
    let numbered = (2..).map(|i| format!("{own} {i}"));
    std::iter::once(own.clone())
        .chain(numbered)
        .find(|n| !taken(n))
        .unwrap_or(own)
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

pub fn mark_dirty(ui: &AppWindow) {
    ui.global::<Settings>().set_dirty(true);
}

pub fn boot_move(d: &mut Draft, i: usize, delta: i32) {
    let j = i as i32 + delta;
    if j >= 0 && (j as usize) < d.boot.len() && i < d.boot.len() {
        d.boot.swap(i, j as usize);
    }
}

pub fn boot_toggle(d: &mut Draft, i: usize, on: bool) {
    if let Some(b) = d.boot.get_mut(i) {
        b.1 = on;
    }
}

/// "Scegli…": an existing disk image or ISO through the system's dialog.
pub fn storage_choose(d: &mut Draft, m: &VmManager, slot: u8) -> Result<bool> {
    let dir = m.vm_dir(&d.cfg.name);
    if slot == 2 {
        let Some(iso) = rfd::FileDialog::new()
            .set_title(ts!("Scegli un'immagine ISO", "Choose an ISO image"))
            .add_filter(ts!("Immagini CD/DVD", "CD/DVD images"), &["iso"])
            .add_filter(ts!("Tutti i file", "All files"), &["*"])
            .pick_file()
        else {
            return Ok(false);
        };
        d.cfg.cdrom = Some(iso);
        return Ok(true);
    }
    let Some(path) = rfd::FileDialog::new()
        .set_title(ts!("Scegli un disco virtuale", "Choose a virtual disk"))
        .set_directory(&dir)
        .add_filter(
            ts!("Dischi virtuali", "Virtual disks"),
            &["cbd", "img", "raw"],
        )
        .add_filter(ts!("Tutti i file", "All files"), &["*"])
        .pick_file()
    else {
        return Ok(false);
    };
    disk::open_disk(&path, true).with_context(|| {
        tr!(
            "{} non è un disco valido",
            "{} is not a valid disk",
            path.display()
        )
    })?;
    if d.cfg
        .disks
        .iter()
        .any(|a| a.slot != slot && m.resolve_disk(&d.cfg, &a.path) == path)
    {
        bail!(tr!(
            "questo disco è già collegato a un'altra posizione",
            "this disk is already attached in another position"
        ));
    }
    attach(d, slot, relative_to(&path, &dir));
    Ok(true)
}

/// "Nuovo…": a new dynamic disk in the machine folder.
pub fn storage_new(d: &mut Draft, m: &VmManager, slot: u8, size_mb: u64) -> Result<String> {
    if !DISK_SLOTS.contains(&slot) {
        bail!(tr!("posizione non valida", "not a valid position"));
    }
    let dir = m.vm_dir(&d.cfg.name);
    let mut n = 1;
    let file = loop {
        let name = if n == 1 {
            format!("{}.cbd", d.cfg.name)
        } else {
            format!("{}-{n}.cbd", d.cfg.name)
        };
        if !dir.join(&name).exists() {
            break name;
        }
        n += 1;
    };
    disk::create_disk(&dir.join(&file), size_mb * 1024 * 1024, DiskFormat::Cbd)?;
    d.created.push(dir.join(&file));
    attach(d, slot, PathBuf::from(&file));
    Ok(file)
}

pub fn storage_remove(d: &mut Draft, slot: u8) {
    if slot == 2 {
        d.cfg.cdrom = None;
    } else {
        d.cfg.disks.retain(|a| a.slot != slot);
    }
}

fn attach(d: &mut Draft, slot: u8, path: PathBuf) {
    d.cfg.disks.retain(|a| a.slot != slot);
    d.cfg.disks.push(DiskAttachment { slot, path });
    d.cfg.disks.sort_by_key(|a| a.slot);
}

/// Paths inside the machine folder are stored relative to it, so that the
/// folder can be moved.
fn relative_to(path: &Path, dir: &Path) -> PathBuf {
    path.strip_prefix(dir)
        .map(Path::to_path_buf)
        .unwrap_or_else(|_| path.to_path_buf())
}

pub fn net_forward(d: &mut Draft, i: usize, proto: i32, host: i32, guest: i32) -> Result<()> {
    let n = d
        .cfg
        .network
        .get_mut(i)
        .context(ts!("scheda non valida", "not a valid adapter"))?;
    let protocol = if proto == 1 {
        Protocol::Udp
    } else {
        Protocol::Tcp
    };
    let host_port = u16::try_from(host).context(ts!("porta non valida", "not a valid port"))?;
    if n.port_forwards
        .iter()
        .any(|f| f.protocol == protocol && f.host_port == host_port)
    {
        bail!(tr!(
            "la porta {host_port} dell'host è già inoltrata",
            "port {host_port} of the host is already forwarded"
        ));
    }
    n.port_forwards.push(PortForward {
        protocol,
        host_port,
        guest_port: u16::try_from(guest).context(ts!("porta non valida", "not a valid port"))?,
    });
    Ok(())
}

/// Reads the page into the draft and returns the configuration to save.
pub fn collect(ui: &AppWindow, d: &Draft) -> Result<VmConfig> {
    let s = ui.global::<Settings>();
    let mut c = d.cfg.clone();
    c.os_type = s.get_os().trim().to_string();
    c.description = s.get_description().trim().to_string();
    c.memory_mb = s.get_memory().max(1) as u32;
    c.cpus = s.get_cpus().max(1) as u32;
    c.accel = match s.get_accel() {
        1 => Accel::Hw,
        2 => Accel::Interp,
        _ => Accel::Auto,
    };
    c.firmware = match s.get_firmware() {
        1 => Firmware::Bios,
        2 => Firmware::Direct,
        3 => Firmware::Uefi,
        4 => Firmware::Uefi32,
        _ => Firmware::Auto,
    };
    // Shown disabled where they do not apply.
    c.secure_boot = s.get_secure_boot() && c.firmware.is_uefi();
    c.tpm = s.get_tpm() && c.firmware != Firmware::Direct;
    c.clock = match s.get_clock() {
        1 => ClockMode::Utc,
        2 => ClockMode::Local,
        _ => ClockMode::Auto,
    };
    c.display.vram_mb =
        VRAM_CHOICES[(s.get_vram_index().max(0) as usize).min(VRAM_CHOICES.len() - 1)];
    let index = s.get_resolution_index().max(0) as usize;
    c.display.resolution = s
        .get_resolutions()
        .row_data(index)
        .and_then(|r| r.parse().ok());
    c.display.card = if s.get_graphics() == 1 {
        GraphicsCard::Virtio
    } else {
        GraphicsCard::Vga
    };
    c.display.auto_resize = s.get_auto_resize();
    c.usb_tablet = s.get_usb_tablet();
    c.audio = s.get_audio();
    c.audio_input = s.get_audio_input();
    c.guest_agent = s.get_guest_agent();
    c.clipboard = CLIPBOARD_MODES
        .get(s.get_clipboard() as usize)
        .copied()
        .unwrap_or_default();
    c.storage = match s.get_storage_controller() {
        1 => StorageController::Sata,
        2 => StorageController::Virtio,
        _ => StorageController::Ide,
    };
    c.serial = match s.get_serial_mode() {
        1 => {
            let p = s.get_serial_path().trim().trim_matches('"').to_string();
            if p.is_empty() {
                bail!(tr!(
                    "indica il file per la porta seriale",
                    "give the file for the serial port"
                ));
            }
            SerialMode::File(p.into())
        }
        2 => SerialMode::Disconnected,
        _ => SerialMode::Console,
    };
    c.boot_order = d
        .boot
        .iter()
        .filter(|(_, on)| *on)
        .map(|(dev, _)| *dev)
        .collect();
    if c.boot_order.is_empty() {
        bail!(tr!(
            "abilita almeno un dispositivo di avvio",
            "enable at least one boot device"
        ));
    }
    for f in &mut c.shared_folders {
        f.name = f.name.trim().to_string();
    }
    // Trailing disabled adapters are not worth storing.
    while c
        .network
        .last()
        .is_some_and(|n| !n.enabled && n.port_forwards.is_empty())
        && c.network.len() > 1
    {
        c.network.pop();
    }
    for n in &mut c.network {
        n.mac = n.mac.trim().to_ascii_lowercase();
    }
    if let Some(iso) = &c.cdrom {
        if !iso.is_file() {
            bail!(tr!(
                "file ISO non trovato: {}",
                "ISO file not found: {}",
                iso.display()
            ));
        }
    }
    c.validate().map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_of_shared_folders() {
        let mut list = Vec::new();
        for (path, want) in [
            ("/home/a/Foto", "Foto"),
            ("/tmp/foto", "foto 2"),
            ("/tmp/.config", "config"),
            ("/", "Disco"),
        ] {
            let name = folder_name(Path::new(path), &list);
            assert_eq!(name, want);
            list.push(SharedFolder {
                name,
                path: std::env::temp_dir(),
                read_only: false,
            });
        }
        let mut c = VmConfig::new("x");
        c.shared_folders = list;
        c.validate().unwrap();
        c.shared_folders[0].name = "a/b".into();
        assert!(c.validate().is_err());
    }
}
