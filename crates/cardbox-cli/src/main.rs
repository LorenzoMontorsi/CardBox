//! `cardbox`: command-line front end (the CardBox equivalent of VBoxManage).

use anyhow::{Context, Result, bail};
use cardbox_core::config::{parse_mac, random_mac};
use cardbox_core::disk::{self, DiskFormat};
use cardbox_core::{
    Accel, BootDevice, ClipboardMode, ClockMode, DiskAttachment, Firmware, GraphicsCard,
    NetAdapter, NetAttachment, NicModel, PortForward, Protocol, SerialMode, SharedFolder,
    StorageController, VmConfig, VmManager, valid_network_name,
};
use cardbox_vmm::demo::write_demo_disk;
use cardbox_vmm::{
    AfterSave, Machine2, MachineOptions, PausedHook, StopReason, hardware_backend_status,
};
use clap::{Parser, Subcommand};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "cardbox",
    version,
    about = "CardBox: a cross-platform virtual machine manager"
)]
struct Cli {
    /// Folder holding the machines (default: $CARDBOX_HOME or ~/CardBox VMs).
    #[arg(long, global = true, env = "CARDBOX_HOME")]
    home: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List virtual machines.
    List {
        #[arg(short, long)]
        long: bool,
    },
    /// Create a virtual machine.
    Create {
        name: String,
        #[arg(long, default_value_t = 64)]
        memory: u32,
        #[arg(long, default_value_t = 1)]
        cpus: u32,
        #[arg(long, default_value = "Other")]
        os: String,
        #[arg(long, default_value = "auto")]
        accel: Accel,
        /// Also create an empty disk of this many MB in slot 0.
        #[arg(long)]
        disk_size: Option<u64>,
        #[arg(long, default_value = "cbd")]
        disk_format: DiskFormat,
    },
    /// Create a ready-to-boot machine with the built-in demo disk.
    Demo {
        #[arg(default_value = "Demo")]
        name: String,
    },
    /// Show the details of a machine.
    Info { vm: String },
    /// Change machine settings.
    Modify {
        vm: String,
        #[arg(long)]
        memory: Option<u32>,
        #[arg(long)]
        cpus: Option<u32>,
        #[arg(long)]
        os: Option<String>,
        #[arg(long)]
        accel: Option<Accel>,
        /// auto, bios, uefi, uefi32, direct
        #[arg(long)]
        firmware: Option<Firmware>,
        /// Secure Boot (UEFI only): on or off.
        #[arg(long, value_parser = parse_on_off)]
        secure_boot: Option<bool>,
        /// TPM 2.0: on or off.
        #[arg(long, value_parser = parse_on_off)]
        tpm: Option<bool>,
        #[arg(long)]
        description: Option<String>,
        /// console, none, or file:PATH
        #[arg(long)]
        serial: Option<String>,
        /// Video memory in MB (1-256).
        #[arg(long)]
        vram: Option<u32>,
        /// Resolution of the monitor, such as 1920x1080, or auto.
        #[arg(long)]
        resolution: Option<String>,
        /// Video card: vga or virtio (virtio-gpu, still a VGA for old systems).
        #[arg(long, value_parser = ["vga", "virtio"])]
        graphics: Option<String>,
        /// With virtio-gpu, the resolution follows the window: on or off.
        #[arg(long, value_parser = parse_on_off)]
        auto_resize: Option<bool>,
        /// USB tablet (absolute pointer): on or off.
        #[arg(long, value_parser = parse_on_off)]
        usb_tablet: Option<bool>,
        /// Sound card (Intel HD Audio): on or off.
        #[arg(long, value_parser = parse_on_off)]
        audio: Option<bool>,
        /// Let the guest listen to the microphone: on or off.
        #[arg(long, value_parser = parse_on_off)]
        microphone: Option<bool>,
        /// Port for the agent of the Guest Additions: on or off.
        #[arg(long, value_parser = parse_on_off)]
        guest_agent: Option<bool>,
        /// Shared clipboard: off, to-guest, to-host or both.
        #[arg(long)]
        clipboard: Option<String>,
        /// Share a folder with the guest, as "NAME=PATH", or "NAME=PATH,ro"
        /// for reading only. Can be repeated.
        #[arg(long, value_name = "NAME=PATH[,ro]")]
        share: Vec<String>,
        /// Stop sharing the folder with this name.
        #[arg(long, value_name = "NAME")]
        unshare: Vec<String>,
        /// Hardware clock: auto (local time for Windows), utc or local.
        #[arg(long)]
        clock: Option<String>,
        /// Boot order, e.g. "cdrom,disk" or "disk".
        #[arg(long)]
        boot: Option<String>,
        /// Disk controller: ide, sata or virtio.
        #[arg(long)]
        storage: Option<String>,
    },
    /// Configure a network adapter (1-4).
    Nic {
        vm: String,
        #[arg(long, default_value_t = 1)]
        adapter: usize,
        /// nat, natnetwork, hostonly, bridged, internal, none (cable unplugged) or off (adapter disabled).
        #[arg(long)]
        attach: Option<String>,
        /// Card model: e1000 or virtio.
        #[arg(long)]
        model: Option<String>,
        /// Name of the internal network (implies --attach internal).
        #[arg(long)]
        intnet: Option<String>,
        /// Name of the NAT network (implies --attach natnetwork).
        #[arg(long)]
        natnet: Option<String>,
        /// Name of the host-only network (implies --attach hostonly).
        #[arg(long)]
        hostonly: Option<String>,
        /// Name of the bridged network group (implies --attach bridged).
        #[arg(long)]
        bridged: Option<String>,
        /// A MAC address, or "random".
        #[arg(long)]
        mac: Option<String>,
        /// Forward a host port to the guest: tcp:HOST:GUEST or udp:HOST:GUEST.
        #[arg(long)]
        forward: Vec<String>,
        /// Stop forwarding a host port: tcp:HOST or udp:HOST.
        #[arg(long)]
        unforward: Vec<String>,
    },
    /// Delete a machine and the disks stored in its folder.
    Delete { vm: String },
    /// Full clone of a machine (disks are copied).
    Clone { source: String, name: String },
    /// Attach a disk image to a machine.
    Attach {
        vm: String,
        path: PathBuf,
        /// 0 = primary master (boot disk), 1 = primary slave,
        /// 3 = secondary slave (secondary master is the CD/DVD drive).
        #[arg(long, default_value_t = 0)]
        slot: u8,
    },
    /// Insert an ISO image in the CD/DVD drive (or eject with --eject).
    Cdrom {
        vm: String,
        iso: Option<PathBuf>,
        /// The CD with drivers and tools for the guest.
        #[arg(long, conflicts_with_all = ["iso", "eject"])]
        additions: bool,
        #[arg(long)]
        eject: bool,
    },
    /// Detach the disk in a slot (the image file is kept).
    Detach {
        vm: String,
        #[arg(long, default_value_t = 0)]
        slot: u8,
    },
    /// Start a machine in this terminal. Ctrl+C powers it off.
    Start {
        vm: String,
        /// Override the accelerator: auto, hw, interp.
        #[arg(long)]
        accel: Option<Accel>,
        /// Power off after this many seconds.
        #[arg(long)]
        timeout: Option<u64>,
        /// Press the ACPI power button after this many seconds (the guest
        /// OS shuts down by itself).
        #[arg(long, value_name = "SECONDS")]
        power_button: Option<u64>,
        /// Do not forward stdin to the guest's serial port.
        #[arg(long)]
        no_input: bool,
        /// Print the CPU registers when the machine stops.
        #[arg(long)]
        regs: bool,
        /// Override the firmware: auto, bios, uefi, uefi32, direct.
        #[arg(long)]
        firmware: Option<Firmware>,
        /// Write the firmware debug log (port 0x402) to this file ("-" = stderr).
        #[arg(long)]
        firmware_log: Option<PathBuf>,
        /// Print the VGA text screen when the machine stops.
        #[arg(long)]
        screen: bool,
        /// Write the graphics framebuffer to this BMP file when the machine
        /// stops (nothing is written in text mode).
        #[arg(long, value_name = "FILE")]
        screenshot: Option<PathBuf>,
        /// Type on the guest keyboard after a delay: "SECONDS:TEXT", with
        /// keys such as {enter} {tab} {esc} {down} (repeatable).
        #[arg(long = "type", value_name = "SECONDS:TEXT")]
        type_keys: Vec<String>,
        /// Left-click the guest at a pixel after a delay: "SECONDS:X:Y"
        /// (coordinates in the current screen resolution; repeatable).
        #[arg(long, value_name = "SECONDS:X:Y")]
        click: Vec<String>,
        /// Left double-click the guest at a pixel after a delay:
        /// "SECONDS:X:Y" (repeatable).
        #[arg(long, value_name = "SECONDS:X:Y")]
        dclick: Vec<String>,
        /// Drive the running machine from a text file: each line appended to
        /// it is a command ("click X Y", "dclick X Y", "type TEXT",
        /// "shot FILE.bmp"), run as soon as it is read.
        #[arg(long, value_name = "FILE")]
        control: Option<PathBuf>,
        /// Save the machine state and stop after this many seconds (the
        /// next start resumes it).
        #[arg(long, value_name = "SECONDS")]
        save_after: Option<u64>,
        /// Take a snapshot of the running machine after a delay:
        /// "SECONDS:NAME" (repeatable).
        #[arg(long, value_name = "SECONDS:NAME")]
        snapshot_after: Vec<String>,
        /// Ignore the saved state and boot from scratch (it is discarded).
        #[arg(long)]
        discard_state: bool,
    },
    /// Discard the saved state of a machine: it boots from scratch.
    Discard { vm: String },
    /// Manage snapshots.
    Snapshot {
        vm: String,
        #[command(subcommand)]
        action: SnapshotCmd,
    },
    /// Manage disk images.
    Disk {
        #[command(subcommand)]
        action: DiskCmd,
    },
    /// Show which virtualization backends this host supports.
    Hostinfo,
}

#[derive(Subcommand)]
enum SnapshotCmd {
    Take {
        name: String,
        #[arg(long, default_value = "")]
        description: String,
    },
    List,
    Restore {
        name: String,
    },
    Delete {
        name: String,
    },
}

#[derive(Subcommand)]
enum DiskCmd {
    /// Create an empty image (or the demo boot disk with --demo).
    Create {
        path: PathBuf,
        /// Size in MB.
        #[arg(long, default_value_t = 64)]
        size: u64,
        #[arg(long, default_value = "cbd")]
        format: DiskFormat,
        #[arg(long)]
        demo: bool,
    },
    Info {
        path: PathBuf,
    },
    /// Convert between raw and cbd.
    Convert {
        src: PathBuf,
        dst: PathBuf,
        #[arg(long)]
        format: DiskFormat,
    },
}

fn mb(n: u64) -> u64 {
    n * 1024 * 1024
}

fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

fn parse_share(v: &str) -> Result<SharedFolder> {
    let (v, read_only) = match v.strip_suffix(",ro") {
        Some(v) => (v, true),
        None => (v, false),
    };
    let (name, path) = v
        .split_once('=')
        .with_context(|| format!("'{v}' is not NAME=PATH"))?;
    let path = std::path::absolute(path)?;
    if !path.is_dir() {
        bail!("{} is not a folder", path.display());
    }
    Ok(SharedFolder {
        name: name.to_string(),
        path,
        read_only,
    })
}

fn parse_serial(s: &str) -> Result<SerialMode> {
    Ok(match s {
        "console" => SerialMode::Console,
        "none" | "off" => SerialMode::Disconnected,
        _ => match s.strip_prefix("file:") {
            Some(p) if !p.is_empty() => SerialMode::File(PathBuf::from(p)),
            _ => bail!("serial must be console, none or file:PATH"),
        },
    })
}

fn print_info(m: &VmManager, cfg: &VmConfig) {
    println!("Name:          {}", cfg.name);
    println!("UUID:          {}", cfg.uuid);
    println!(
        "State:         {}",
        if m.is_running(&cfg.name) {
            "running"
        } else {
            "powered off"
        }
    );
    println!("OS type:       {}", cfg.os_type);
    println!("Memory:        {} MB", cfg.memory_mb);
    println!("CPUs:          {}", cfg.cpus);
    println!("Accelerator:   {}", cfg.accel);
    println!("Firmware:      {}", cfg.firmware);
    println!(
        "CD/DVD:        {}",
        cfg.cdrom
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "empty".into())
    );
    println!(
        "Serial (COM1): {}",
        match &cfg.serial {
            SerialMode::Console => "console".to_string(),
            SerialMode::File(p) => format!("file {}", p.display()),
            SerialMode::Disconnected => "disconnected".to_string(),
        }
    );
    println!(
        "Storage:       {}",
        match cfg.storage {
            StorageController::Ide => "IDE (PIIX3)",
            StorageController::Sata => "SATA (AHCI)",
            StorageController::Virtio => "virtio-blk",
        }
    );
    let on_off = |v: bool| if v { "on" } else { "off" };
    println!("Secure Boot:   {}", on_off(cfg.secure_boot));
    println!("TPM 2.0:       {}", on_off(cfg.tpm));
    println!("Video memory:  {} MB", cfg.display.vram_mb);
    match cfg.display.resolution {
        Some(r) => println!("Resolution:    {r}"),
        None => println!("Resolution:    auto"),
    }
    match cfg.display.card {
        GraphicsCard::Vga => println!("Graphics:      VGA"),
        GraphicsCard::Virtio => println!(
            "Graphics:      virtio-gpu (follows the window: {})",
            on_off(cfg.display.auto_resize)
        ),
    }
    println!("USB tablet:    {}", on_off(cfg.usb_tablet));
    println!("Audio:         {}", on_off(cfg.audio));
    println!("Microphone:    {}", on_off(cfg.audio && cfg.audio_input));
    println!("Guest agent:   {}", on_off(cfg.guest_agent));
    println!(
        "Clipboard:     {}",
        match cfg.clipboard {
            ClipboardMode::Disabled => "off",
            ClipboardMode::ToGuest => "to-guest",
            ClipboardMode::ToHost => "to-host",
            ClipboardMode::Bidirectional => "both",
        }
    );
    for f in &cfg.shared_folders {
        println!(
            "Shared folder: {} -> {}{}",
            f.name,
            f.path.display(),
            if f.read_only { " (read-only)" } else { "" }
        );
    }
    println!(
        "Clock:         {}{}",
        if cfg.local_clock() {
            "local time"
        } else {
            "UTC"
        },
        if cfg.clock == ClockMode::Auto {
            " (auto)"
        } else {
            ""
        }
    );
    println!(
        "Boot order:    {}",
        cfg.boot_order
            .iter()
            .map(|d| boot_label(*d))
            .collect::<Vec<_>>()
            .join(", ")
    );
    for (i, n) in cfg.network.iter().enumerate() {
        let att = match (n.enabled, n.attachment) {
            (false, _) => "disabled".to_string(),
            (true, NetAttachment::Nat) => "NAT".to_string(),
            (true, NetAttachment::None) => "not connected".to_string(),
            (true, NetAttachment::Internal) => format!("internal network '{}'", n.internal_network),
            (true, NetAttachment::NatNetwork) => {
                format!("NAT network '{}'", n.internal_network)
            }
            (true, NetAttachment::HostOnly) => {
                format!("host-only '{}'", n.internal_network)
            }
            (true, NetAttachment::Bridged) => {
                format!("bridged '{}'", n.internal_network)
            }
        };
        println!(
            "NIC {}:         {}, {att}, MAC {}",
            i + 1,
            match n.model {
                NicModel::E1000 => "Intel PRO/1000 MT",
                NicModel::Virtio => "virtio-net",
            },
            n.mac
        );
        for f in &n.port_forwards {
            println!(
                "               forward {} host {} -> guest {}",
                protocol_label(f.protocol),
                f.host_port,
                f.guest_port
            );
        }
    }
    if !cfg.description.is_empty() {
        println!("Description:   {}", cfg.description);
    }
    println!("Folder:        {}", m.vm_dir(&cfg.name).display());
    if cfg.disks.is_empty() {
        println!("Disks:         none");
    }
    for d in &cfg.disks {
        let path = m.resolve_disk(cfg, &d.path);
        let detail = match disk::open_disk(&path, true) {
            Ok(img) => format!(
                "{}, {} virtual, {} used",
                img.format(),
                human(img.sector_count() * disk::SECTOR_SIZE as u64),
                human(img.allocated_bytes())
            ),
            Err(e) => format!("unavailable: {e}"),
        };
        println!(
            "Disk slot {} ({}): {} ({detail})",
            d.slot,
            match (cfg.storage, d.slot) {
                (StorageController::Sata, s) => format!("SATA port {s}"),
                (StorageController::Virtio, s) => format!("virtio disk {}", s.min(2)),
                (_, 0) => "primary master".into(),
                (_, 1) => "primary slave".into(),
                (_, 2) => "secondary master".into(),
                _ => "secondary slave".into(),
            },
            path.display()
        );
    }
    println!("Snapshots:     {}", cfg.snapshots.len());
    if m.has_saved_state(&cfg.name) {
        println!("State:         saved (the next start resumes it)");
    }
}

fn parse_on_off(s: &str) -> Result<bool, String> {
    match s {
        "on" | "true" | "yes" | "1" => Ok(true),
        "off" | "false" | "no" | "0" => Ok(false),
        _ => Err(format!("expected on or off, got '{s}'")),
    }
}

fn boot_label(d: BootDevice) -> &'static str {
    match d {
        BootDevice::Cdrom => "cdrom",
        BootDevice::Disk => "disk",
        BootDevice::Floppy => "floppy",
    }
}

fn parse_boot(s: &str) -> Result<Vec<BootDevice>> {
    let mut order = Vec::new();
    for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let d = match part {
            "cdrom" | "cd" | "dvd" => BootDevice::Cdrom,
            "disk" | "hdd" => BootDevice::Disk,
            "floppy" => BootDevice::Floppy,
            _ => bail!("unknown boot device '{part}' (cdrom, disk, floppy)"),
        };
        if order.contains(&d) {
            bail!("'{part}' is listed twice");
        }
        order.push(d);
    }
    if order.is_empty() {
        bail!("the boot order needs at least one device");
    }
    Ok(order)
}

fn protocol_label(p: Protocol) -> &'static str {
    match p {
        Protocol::Tcp => "tcp",
        Protocol::Udp => "udp",
    }
}

fn parse_protocol(s: &str) -> Result<Protocol> {
    match s {
        "tcp" => Ok(Protocol::Tcp),
        "udp" => Ok(Protocol::Udp),
        _ => bail!("unknown protocol '{s}' (tcp, udp)"),
    }
}

fn parse_forward(s: &str) -> Result<PortForward> {
    let parts: Vec<&str> = s.split(':').collect();
    let [proto, host, guest] = parts[..] else {
        bail!("expected tcp:HOST:GUEST, got '{s}'");
    };
    Ok(PortForward {
        protocol: parse_protocol(proto)?,
        host_port: host.parse().with_context(|| format!("bad port '{host}'"))?,
        guest_port: guest
            .parse()
            .with_context(|| format!("bad port '{guest}'"))?,
    })
}

fn parse_unforward(s: &str) -> Result<(Protocol, u16)> {
    let Some((proto, host)) = s.split_once(':') else {
        bail!("expected tcp:HOST, got '{s}'");
    };
    Ok((
        parse_protocol(proto)?,
        host.parse().with_context(|| format!("bad port '{host}'"))?,
    ))
}

fn run(cli: Cli) -> Result<i32> {
    let manager = match &cli.home {
        Some(h) => VmManager::new(h),
        None => VmManager::from_env(),
    }
    .context("cannot open the machine folder")?;

    match cli.command {
        Command::List { long } => {
            let vms = manager.list()?;
            if vms.is_empty() {
                println!("No virtual machines in {}", manager.home().display());
            }
            for vm in vms {
                let state = if manager.is_running(&vm.name) {
                    "running"
                } else {
                    "off"
                };
                if long {
                    println!(
                        "\"{}\" {{{}}} {state}, {} MB, {} CPU, {} disk(s)",
                        vm.name,
                        vm.uuid,
                        vm.memory_mb,
                        vm.cpus,
                        vm.disks.len()
                    );
                } else {
                    println!("\"{}\" {{{}}}", vm.name, vm.uuid);
                }
            }
        }
        Command::Create {
            name,
            memory,
            cpus,
            os,
            accel,
            disk_size,
            disk_format,
        } => {
            let mut cfg = VmConfig::new(&name);
            cfg.memory_mb = memory;
            cfg.cpus = cpus;
            cfg.os_type = os;
            cfg.accel = accel;
            let mut cfg = manager.create(cfg)?;
            if let Some(size) = disk_size {
                let ext = if disk_format == DiskFormat::Raw {
                    "img"
                } else {
                    "cbd"
                };
                let file = format!("{name}.{ext}");
                disk::create_disk(&manager.vm_dir(&name).join(&file), mb(size), disk_format)?;
                cfg.disks.push(DiskAttachment {
                    slot: 0,
                    path: file.into(),
                });
                manager.save(&cfg)?;
            }
            println!("Virtual machine '{}' created, UUID {}", cfg.name, cfg.uuid);
        }
        Command::Demo { name } => {
            let mut cfg = VmConfig::new(&name);
            cfg.memory_mb = 4;
            cfg.os_type = "CardBox demo".into();
            cfg.description = "Boot sector demo: serial console + ATA disk read".into();
            let mut cfg = manager.create(cfg)?;
            write_demo_disk(
                &manager.vm_dir(&name).join("demo.cbd"),
                mb(16),
                DiskFormat::Cbd,
            )?;
            cfg.disks.push(DiskAttachment {
                slot: 0,
                path: "demo.cbd".into(),
            });
            manager.save(&cfg)?;
            println!("Demo machine '{name}' created. Start it with: cardbox start \"{name}\"");
        }
        Command::Info { vm } => print_info(&manager, &manager.get(&vm)?),
        Command::Modify {
            vm,
            memory,
            cpus,
            os,
            accel,
            firmware,
            secure_boot,
            tpm,
            description,
            serial,
            vram,
            resolution,
            graphics,
            auto_resize,
            usb_tablet,
            audio,
            microphone,
            guest_agent,
            clipboard,
            share,
            unshare,
            clock,
            boot,
            storage,
        } => {
            let mut cfg = manager.get(&vm)?;
            if manager.is_running(&cfg.name) {
                bail!("'{}' is running; power it off first", cfg.name);
            }
            if let Some(v) = memory {
                cfg.memory_mb = v;
            }
            if let Some(v) = cpus {
                cfg.cpus = v;
            }
            if let Some(v) = os {
                cfg.os_type = v;
            }
            if let Some(v) = accel {
                cfg.accel = v;
            }
            if let Some(v) = firmware {
                cfg.firmware = v;
            }
            if let Some(v) = secure_boot {
                cfg.secure_boot = v;
            }
            if let Some(v) = tpm {
                cfg.tpm = v;
            }
            if let Some(v) = description {
                cfg.description = v;
            }
            if let Some(v) = serial {
                cfg.serial = parse_serial(&v)?;
            }
            if let Some(v) = vram {
                cfg.display.vram_mb = v;
            }
            if let Some(v) = resolution {
                cfg.display.resolution = match v.as_str() {
                    "auto" => None,
                    v => Some(v.parse().map_err(anyhow::Error::msg)?),
                };
            }
            if let Some(v) = graphics {
                cfg.display.card = match v.as_str() {
                    "virtio" => GraphicsCard::Virtio,
                    _ => GraphicsCard::Vga,
                };
            }
            if let Some(v) = auto_resize {
                cfg.display.auto_resize = v;
            }
            if let Some(v) = usb_tablet {
                cfg.usb_tablet = v;
            }
            if let Some(v) = audio {
                cfg.audio = v;
            }
            if let Some(v) = microphone {
                cfg.audio_input = v;
            }
            if let Some(v) = guest_agent {
                cfg.guest_agent = v;
            }
            if let Some(v) = clipboard {
                cfg.clipboard = match v.as_str() {
                    "off" => ClipboardMode::Disabled,
                    "to-guest" => ClipboardMode::ToGuest,
                    "to-host" => ClipboardMode::ToHost,
                    "both" => ClipboardMode::Bidirectional,
                    _ => bail!("unknown clipboard mode '{v}' (off, to-guest, to-host, both)"),
                };
            }
            for name in unshare {
                let n = cfg.shared_folders.len();
                cfg.shared_folders.retain(|f| f.name != name);
                if cfg.shared_folders.len() == n {
                    bail!("no shared folder is called '{name}'");
                }
            }
            for v in share {
                cfg.shared_folders.push(parse_share(&v)?);
            }
            if let Some(v) = clock {
                cfg.clock = match v.to_ascii_lowercase().as_str() {
                    "auto" => ClockMode::Auto,
                    "utc" => ClockMode::Utc,
                    "local" => ClockMode::Local,
                    _ => bail!("unknown clock '{v}' (auto, utc, local)"),
                };
            }
            if let Some(v) = boot {
                cfg.boot_order = parse_boot(&v)?;
            }
            if let Some(v) = storage {
                cfg.storage = match v.to_ascii_lowercase().as_str() {
                    "ide" => StorageController::Ide,
                    "sata" | "ahci" => StorageController::Sata,
                    "virtio" => StorageController::Virtio,
                    _ => bail!("unknown disk controller '{v}' (ide, sata, virtio)"),
                };
            }
            manager.save(&cfg)?;
            println!("Settings of '{}' saved.", cfg.name);
        }
        Command::Nic {
            vm,
            adapter,
            attach,
            model,
            intnet,
            natnet,
            hostonly,
            bridged,
            mac,
            forward,
            unforward,
        } => {
            let mut cfg = manager.get(&vm)?;
            if manager.is_running(&cfg.name) {
                bail!("'{}' is running; power it off first", cfg.name);
            }
            if !(1..=NetAdapter::MAX).contains(&adapter) {
                bail!("adapters are numbered 1 to {}", NetAdapter::MAX);
            }
            while cfg.network.len() < adapter {
                let mut n = NetAdapter::new_nat();
                n.enabled = false;
                cfg.network.push(n);
            }
            let n = &mut cfg.network[adapter - 1];
            match attach.as_deref() {
                None => {}
                Some("nat") => {
                    n.enabled = true;
                    n.attachment = NetAttachment::Nat;
                }
                Some("none") => {
                    n.enabled = true;
                    n.attachment = NetAttachment::None;
                }
                Some("internal") => {
                    n.enabled = true;
                    n.attachment = NetAttachment::Internal;
                }
                Some("natnetwork") | Some("natnet") => {
                    n.enabled = true;
                    n.attachment = NetAttachment::NatNetwork;
                }
                Some("hostonly") | Some("host-only") => {
                    n.enabled = true;
                    n.attachment = NetAttachment::HostOnly;
                }
                Some("bridged") | Some("bridge") => {
                    n.enabled = true;
                    n.attachment = NetAttachment::Bridged;
                }
                Some("off") => n.enabled = false,
                Some(other) => {
                    bail!(
                        "unknown attachment '{other}' \
                         (nat, natnetwork, hostonly, bridged, internal, none, off)"
                    )
                }
            }
            if let Some(m) = model {
                n.model = match m.to_ascii_lowercase().as_str() {
                    "e1000" => NicModel::E1000,
                    "virtio" | "virtio-net" => NicModel::Virtio,
                    _ => bail!("unknown card model '{m}' (e1000, virtio)"),
                };
            }
            if let Some(name) = intnet {
                if !valid_network_name(&name) {
                    bail!("invalid network name '{name}' (letters, digits, '-', '_', '.')");
                }
                n.enabled = true;
                n.attachment = NetAttachment::Internal;
                n.internal_network = name;
            }
            if let Some(name) = natnet {
                if !valid_network_name(&name) {
                    bail!("invalid network name '{name}' (letters, digits, '-', '_', '.')");
                }
                n.enabled = true;
                n.attachment = NetAttachment::NatNetwork;
                n.internal_network = name;
            }
            if let Some(name) = hostonly {
                if !valid_network_name(&name) {
                    bail!("invalid network name '{name}' (letters, digits, '-', '_', '.')");
                }
                n.enabled = true;
                n.attachment = NetAttachment::HostOnly;
                n.internal_network = name;
            }
            if let Some(name) = bridged {
                if !valid_network_name(&name) {
                    bail!("invalid network name '{name}' (letters, digits, '-', '_', '.')");
                }
                n.enabled = true;
                n.attachment = NetAttachment::Bridged;
                n.internal_network = name;
            }
            match mac.as_deref() {
                None => {}
                Some("random") => n.mac = random_mac(),
                Some(m) => {
                    if parse_mac(m).is_none() {
                        bail!("invalid MAC address '{m}'");
                    }
                    n.mac = m.to_ascii_lowercase();
                }
            }
            for f in &unforward {
                let (protocol, host_port) = parse_unforward(f)?;
                let before = n.port_forwards.len();
                n.port_forwards
                    .retain(|p| !(p.protocol == protocol && p.host_port == host_port));
                if n.port_forwards.len() == before {
                    bail!("host port {f} is not forwarded");
                }
            }
            for f in &forward {
                n.port_forwards.push(parse_forward(f)?);
            }
            manager.save(&cfg)?;
            println!("Adapter {adapter} of '{}' saved.", cfg.name);
        }
        Command::Discard { vm } => {
            let cfg = manager.get(&vm)?;
            if !manager.has_saved_state(&cfg.name) {
                println!("'{}' has no saved state.", cfg.name);
            } else {
                manager.discard_saved_state(&cfg.name)?;
                println!("Discarded the saved state of '{}'.", cfg.name);
            }
        }
        Command::Delete { vm } => {
            let cfg = manager.get(&vm)?;
            manager.delete(&vm)?;
            println!("Deleted '{}'.", cfg.name);
        }
        Command::Clone { source, name } => {
            let cfg = manager.clone_vm(&source, &name)?;
            println!("Cloned to '{}', UUID {}", cfg.name, cfg.uuid);
        }
        Command::Attach { vm, path, slot } => {
            let mut cfg = manager.get(&vm)?;
            let abs = std::path::absolute(&path)?;
            disk::open_disk(&abs, true)
                .with_context(|| format!("cannot open {}", abs.display()))?;
            cfg.disks.retain(|d| d.slot != slot);
            cfg.disks.push(DiskAttachment {
                slot,
                path: abs.clone(),
            });
            cfg.disks.sort_by_key(|d| d.slot);
            manager.save(&cfg)?;
            println!(
                "Attached {} to slot {slot} of '{}'.",
                abs.display(),
                cfg.name
            );
        }
        Command::Cdrom {
            vm,
            iso,
            additions,
            eject,
        } => {
            let mut cfg = manager.get(&vm)?;
            let iso = match additions {
                true => Some(cardbox_additions::obtain_image(manager.home())?),
                false => iso,
            };
            match (iso, eject) {
                (_, true) => {
                    cfg.cdrom = None;
                    println!("The CD/DVD drive of '{}' is now empty.", cfg.name);
                }
                (Some(iso), false) => {
                    let abs = std::path::absolute(&iso)?;
                    std::fs::File::open(&abs)
                        .with_context(|| format!("cannot open {}", abs.display()))?;
                    println!(
                        "Inserted {} in the CD/DVD drive of '{}'.",
                        abs.display(),
                        cfg.name
                    );
                    cfg.cdrom = Some(abs);
                }
                (None, false) => bail!("give an ISO path, --additions or --eject"),
            }
            manager.save(&cfg)?;
        }
        Command::Detach { vm, slot } => {
            let mut cfg = manager.get(&vm)?;
            let before = cfg.disks.len();
            cfg.disks.retain(|d| d.slot != slot);
            if cfg.disks.len() == before {
                bail!("no disk in slot {slot}");
            }
            manager.save(&cfg)?;
            println!("Detached slot {slot} of '{}'.", cfg.name);
        }
        Command::Start {
            vm,
            accel,
            timeout,
            power_button,
            no_input,
            regs,
            firmware,
            firmware_log,
            screen,
            screenshot,
            type_keys,
            click,
            dclick,
            control,
            save_after,
            snapshot_after,
            discard_state,
        } => {
            let opts = StartOptions {
                accel,
                timeout,
                power_button,
                no_input,
                regs,
                firmware,
                firmware_log,
                screen,
                screenshot,
                type_keys,
                click,
                dclick,
                control,
                save_after,
                snapshot_after,
                discard_state,
            };
            return start(&manager, &vm, opts);
        }
        Command::Snapshot { vm, action } => match action {
            SnapshotCmd::Take { name, description } => {
                let s = manager.take_snapshot(&vm, &name, &description)?;
                println!("Snapshot '{}' taken, UUID {}", s.name, s.id);
            }
            SnapshotCmd::List => {
                let cfg = manager.get(&vm)?;
                if cfg.snapshots.is_empty() {
                    println!("No snapshots.");
                }
                for s in cfg.snapshots {
                    let kind = if s.running { "running" } else { "powered off" };
                    println!("{}  {{{}}}  [{kind}]  {}", s.name, s.id, s.description);
                }
            }
            SnapshotCmd::Restore { name } => {
                manager.restore_snapshot(&vm, &name)?;
                println!("Restored snapshot '{name}'.");
            }
            SnapshotCmd::Delete { name } => {
                manager.delete_snapshot(&vm, &name)?;
                println!("Deleted snapshot '{name}'.");
            }
        },
        Command::Disk { action } => match action {
            DiskCmd::Create {
                path,
                size,
                format,
                demo,
            } => {
                if demo {
                    write_demo_disk(&path, mb(size), format)?;
                } else {
                    disk::create_disk(&path, mb(size), format)?;
                }
                println!(
                    "Created {} ({format}, {}).",
                    path.display(),
                    human(mb(size))
                );
            }
            DiskCmd::Info { path } => {
                let img = disk::open_disk(&path, true)?;
                println!("Format:       {}", img.format());
                println!(
                    "Virtual size: {} ({} sectors)",
                    human(img.sector_count() * 512),
                    img.sector_count()
                );
                println!("Host usage:   {}", human(img.allocated_bytes()));
                if let Some(parent) = disk::disk_parent(&path)? {
                    println!("Differential: over {}", parent.display());
                }
            }
            DiskCmd::Convert { src, dst, format } => {
                disk::convert_disk(&src, &dst, format)?;
                println!(
                    "Converted {} -> {} ({format}).",
                    src.display(),
                    dst.display()
                );
            }
        },
        Command::Hostinfo => {
            println!(
                "Host:        {}-{}",
                std::env::consts::OS,
                std::env::consts::ARCH
            );
            let (name, status) = hardware_backend_status();
            match status {
                Ok(()) => println!("Hardware:    {name}: available"),
                Err(e) => println!("Hardware:    {name}: {e}"),
            }
            println!("Interpreter: available (x86 real mode)");
            println!("Machines:    {}", manager.home().display());
        }
    }
    Ok(0)
}

struct StartOptions {
    accel: Option<Accel>,
    timeout: Option<u64>,
    power_button: Option<u64>,
    no_input: bool,
    regs: bool,
    firmware: Option<Firmware>,
    firmware_log: Option<PathBuf>,
    screen: bool,
    screenshot: Option<PathBuf>,
    type_keys: Vec<String>,
    click: Vec<String>,
    dclick: Vec<String>,
    control: Option<PathBuf>,
    save_after: Option<u64>,
    snapshot_after: Vec<String>,
    discard_state: bool,
}

/// Writes `rgb` (3 bytes a pixel, top row first) as a 24-bit BMP, which any
/// image viewer opens without extra crates.
fn write_bmp(
    path: &std::path::Path,
    rgb: &[u8],
    width: usize,
    height: usize,
) -> std::io::Result<()> {
    use std::io::Write;
    let row = width.checked_mul(3).unwrap_or(0);
    if width == 0 || height == 0 || rgb.len() < row * height {
        return Err(std::io::Error::other("empty or short framebuffer"));
    }
    let pad = (4 - row % 4) % 4;
    let data_size = (row + pad) * height;
    let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
    // BITMAPFILEHEADER (14 bytes).
    f.write_all(b"BM")?;
    f.write_all(&((54 + data_size) as u32).to_le_bytes())?;
    f.write_all(&0u32.to_le_bytes())?;
    f.write_all(&54u32.to_le_bytes())?;
    // BITMAPINFOHEADER (40 bytes); positive height = bottom-up rows.
    f.write_all(&40u32.to_le_bytes())?;
    f.write_all(&(width as i32).to_le_bytes())?;
    f.write_all(&(height as i32).to_le_bytes())?;
    f.write_all(&1u16.to_le_bytes())?;
    f.write_all(&24u16.to_le_bytes())?;
    f.write_all(&0u32.to_le_bytes())?;
    f.write_all(&(data_size as u32).to_le_bytes())?;
    for _ in 0..4 {
        f.write_all(&0u32.to_le_bytes())?;
    }
    let padding = [0u8; 3];
    for y in (0..height).rev() {
        for px in rgb[y * row..y * row + row].chunks_exact(3) {
            f.write_all(&[px[2], px[1], px[0]])?; // RGB -> BGR
        }
        f.write_all(&padding[..pad])?;
    }
    f.flush()
}

type ControlHandles = std::sync::Arc<
    std::sync::Mutex<
        Option<(
            cardbox_vmm::machine::Display,
            cardbox_vmm::machine::Pointer,
            cardbox_vmm::devices::i8042::I8042,
        )>,
    >,
>;

fn control_click(
    pointer: &cardbox_vmm::machine::Pointer,
    display: &cardbox_vmm::machine::Display,
    px: usize,
    py: usize,
    count: u8,
) {
    let (w, h) = display.size();
    if w == 0 || h == 0 {
        return;
    }
    let (fx, fy) = (px as f64 / w as f64, py as f64 / h as f64);
    pointer.update(fx, fy, 0, 0);
    std::thread::sleep(Duration::from_millis(80));
    for _ in 0..count {
        pointer.update(fx, fy, 1, 0);
        std::thread::sleep(Duration::from_millis(50));
        pointer.update(fx, fy, 0, 0);
        std::thread::sleep(Duration::from_millis(70));
    }
}

/// Follows `path` like `tail -f` and runs each new line as a command on the
/// machine that is current (it is rebuilt on a guest reset).
fn spawn_control(path: PathBuf, handles: ControlHandles) -> Result<()> {
    std::fs::write(&path, b"").with_context(|| path.display().to_string())?;
    std::thread::spawn(move || {
        let mut offset = 0usize;
        let mut pending = String::new();
        loop {
            std::thread::sleep(Duration::from_millis(200));
            let Ok(data) = std::fs::read(&path) else {
                continue;
            };
            if data.len() < offset {
                offset = 0; // truncated: start over
            }
            pending.push_str(&String::from_utf8_lossy(&data[offset..]));
            offset = data.len();
            while let Some(nl) = pending.find('\n') {
                let line: String = pending.drain(..=nl).collect();
                let line = line.trim_end_matches(['\r', '\n']);
                let (cmd, arg) = line
                    .trim_start()
                    .split_once(' ')
                    .unwrap_or((line.trim(), ""));
                let Some((display, pointer, kb)) = handles.lock().unwrap().clone() else {
                    eprintln!("\n[cardbox] control: no machine running, '{line}' skipped");
                    continue;
                };
                let xy = || -> Option<(usize, usize)> {
                    let mut it = arg.split_whitespace();
                    Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
                };
                match cmd {
                    "click" | "dclick" => match xy() {
                        Some((x, y)) => control_click(
                            &pointer,
                            &display,
                            x,
                            y,
                            if cmd == "click" { 1 } else { 2 },
                        ),
                        None => eprintln!("\n[cardbox] control: {cmd} needs X Y"),
                    },
                    "move" => match xy() {
                        Some((x, y)) => {
                            let (w, h) = display.size();
                            if w > 0 && h > 0 {
                                pointer.update(x as f64 / w as f64, y as f64 / h as f64, 0, 0);
                            }
                        }
                        None => eprintln!("\n[cardbox] control: move needs X Y"),
                    },
                    "type" => match cardbox_vmm::devices::keymap::type_text(arg) {
                        Ok(strokes) => {
                            for s in strokes {
                                kb.push_scancodes(&s);
                                std::thread::sleep(Duration::from_millis(40));
                            }
                        }
                        Err(e) => eprintln!("\n[cardbox] control: type: {e}"),
                    },
                    "shot" => {
                        let mut rgb = Vec::new();
                        match display.render_graphics(&mut rgb) {
                            Some(m) => match write_bmp(
                                std::path::Path::new(arg.trim()),
                                &rgb,
                                m.width,
                                m.height,
                            ) {
                                Ok(()) => eprintln!(
                                    "\n[cardbox] control: screenshot {}x{} written to {}",
                                    m.width,
                                    m.height,
                                    arg.trim()
                                ),
                                Err(e) => eprintln!("\n[cardbox] control: screenshot failed: {e}"),
                            },
                            None => match display.text_screen() {
                                Some(t) => eprintln!(
                                    "\n[cardbox] control: text screen:\n{}",
                                    t.to_text().trim_end()
                                ),
                                None => eprintln!("\n[cardbox] control: nothing to capture"),
                            },
                        }
                    }
                    "" => {}
                    _ => eprintln!("\n[cardbox] control: unknown command '{cmd}'"),
                }
            }
        }
    });
    Ok(())
}

type SharedStop = std::sync::Arc<std::sync::Mutex<Option<cardbox_vmm::StopHandle>>>;

fn start(manager: &VmManager, vm: &str, o: StartOptions) -> Result<i32> {
    let mut cfg = manager.get(vm)?;
    let _lock = manager.lock(&cfg.name)?;
    let input: cardbox_vmm::SerialInput = Default::default();
    if !o.no_input {
        let input = input.clone();
        std::thread::spawn(move || {
            let mut stdin = std::io::stdin();
            let mut buf = [0u8; 256];
            while let Ok(n) = stdin.read(&mut buf) {
                if n == 0 {
                    break;
                }
                input.lock().unwrap().extend(&buf[..n]);
            }
        });
    }
    // The machine is rebuilt on a guest reset, so Ctrl+C and the timeout
    // act on whichever instance is current.
    let mut scripted = Vec::new();
    for t in &o.type_keys {
        let (secs, text) = t
            .split_once(':')
            .with_context(|| format!("--type {t:?}: expected SECONDS:TEXT"))?;
        let secs: f64 = secs
            .trim()
            .parse()
            .with_context(|| format!("--type {t:?}: bad delay"))?;
        let strokes = cardbox_vmm::devices::keymap::type_text(text).map_err(anyhow::Error::msg)?;
        scripted.push((Duration::from_secs_f64(secs), strokes));
    }
    // Scripted pointer clicks: "SECONDS:X:Y" in screen pixels. --dclick is the
    // same, done twice in quick succession (a double-click).
    let mut clicks: Vec<(Duration, usize, usize, u8)> = Vec::new();
    for (spec, count) in o
        .click
        .iter()
        .map(|s| (s, 1u8))
        .chain(o.dclick.iter().map(|s| (s, 2u8)))
    {
        let mut it = spec.splitn(3, ':');
        let (secs, x, y) = match (it.next(), it.next(), it.next()) {
            (Some(s), Some(x), Some(y)) => (s, x, y),
            _ => bail!("--click/--dclick {spec:?}: expected SECONDS:X:Y"),
        };
        let secs: f64 = secs
            .trim()
            .parse()
            .with_context(|| format!("--click {spec:?}: bad delay"))?;
        let x: usize = x
            .trim()
            .parse()
            .with_context(|| format!("--click {spec:?}: bad X"))?;
        let y: usize = y
            .trim()
            .parse()
            .with_context(|| format!("--click {spec:?}: bad Y"))?;
        clicks.push((Duration::from_secs_f64(secs), x, y, count));
    }
    let current: SharedStop = Default::default();
    let control: ControlHandles = Default::default();
    if let Some(path) = o.control.clone() {
        spawn_control(path, control.clone())?;
    }
    // Without a window of its own the machine can still be shown: the
    // manager's "Visualizza" opens one connected here.
    let font = cardbox_vmm::firmware::vga_font()
        .map(<[u8]>::to_vec)
        .unwrap_or_else(|| vec![0; 4096]);
    let _viewer = cardbox_vmm::remote::ViewerServer::start(
        &manager.vm_dir(&cfg.name),
        control.clone(),
        font,
    )
    .map_err(|e| eprintln!("[cardbox] the machine cannot be shown in a window: {e}"))
    .ok();
    let quit = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let power_off = {
        let current = current.clone();
        let quit = quit.clone();
        move || {
            quit.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(s) = current.lock().unwrap().as_ref() {
                s.power_off();
            }
        }
    };
    {
        let p = power_off.clone();
        ctrlc::set_handler(move || {
            eprintln!("\n[cardbox] powering off...");
            p();
        })
        .context("cannot install the Ctrl+C handler")?;
    }
    if let Some(secs) = o.power_button {
        let current = current.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(secs));
            let pressed = current
                .lock()
                .unwrap()
                .as_ref()
                .map(|s| s.acpi_power_button());
            match pressed {
                Some(true) => eprintln!("\n[cardbox] ACPI power button pressed"),
                _ => eprintln!(
                    "\n[cardbox] ACPI power button pressed, but the guest is not listening"
                ),
            }
        });
    }
    if let Some(secs) = o.save_after {
        let current = current.clone();
        let path = manager.saved_state_path(&cfg.name);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(secs));
            let Some(stop) = current.lock().unwrap().clone() else {
                return;
            };
            eprintln!("\n[cardbox] saving the machine state...");
            let r = stop.save_state(path, AfterSave::Stop, None).recv();
            if let Ok(Err(e)) = r {
                eprintln!("\n[cardbox] cannot save the state: {e}");
            }
        });
    }
    for spec in &o.snapshot_after {
        let (secs, name) = spec
            .split_once(':')
            .with_context(|| format!("--snapshot-after {spec:?}: expected SECONDS:NAME"))?;
        let secs: u64 = secs
            .trim()
            .parse()
            .with_context(|| format!("--snapshot-after {spec:?}: bad delay"))?;
        let (current, name, vm) = (current.clone(), name.to_string(), cfg.name.clone());
        let home = manager.home().to_path_buf();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(secs));
            let Some(stop) = current.lock().unwrap().clone() else {
                return;
            };
            match live_snapshot(&stop, &home, &vm, &name) {
                Ok(()) => eprintln!("\n[cardbox] snapshot '{name}' taken"),
                Err(e) => eprintln!("\n[cardbox] snapshot '{name}' failed: {e:#}"),
            }
        });
    }
    if o.discard_state {
        manager.discard_saved_state(&cfg.name)?;
    }
    if let Some(secs) = o.timeout {
        let p = power_off.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(secs));
            eprintln!("\n[cardbox] timeout reached, powering off");
            p();
        });
    }
    loop {
        let serial_out: Box<dyn Write + Send> = match &cfg.serial {
            SerialMode::Console => Box::new(std::io::stdout()),
            SerialMode::Disconnected => Box::new(std::io::sink()),
            SerialMode::File(p) => {
                let p = if p.is_absolute() {
                    p.clone()
                } else {
                    manager.vm_dir(&cfg.name).join(p)
                };
                Box::new(
                    std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&p)
                        .with_context(|| p.display().to_string())?,
                )
            }
        };
        let mut opts = MachineOptions::new(serial_out);
        opts.accel = o.accel;
        opts.firmware = o.firmware;
        opts.serial_in = input.clone();
        opts.firmware_log = match &o.firmware_log {
            Some(p) if p.as_os_str() == "-" => Some(Box::new(std::io::stderr())),
            Some(p) => Some(Box::new(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)
                    .with_context(|| p.display().to_string())?,
            )),
            None => None,
        };
        let mut machine = Machine2::from_config(manager, &cfg, opts)?;
        let saved = manager.saved_state_path(&cfg.name);
        let resumed = saved.is_file();
        if resumed {
            machine.restore_state(&saved).with_context(|| {
                format!(
                    "cannot resume '{}' (`cardbox discard {}` boots it from scratch)",
                    cfg.name, cfg.name
                )
            })?;
            // The disks move on from here: the state is used once.
            std::fs::remove_file(&saved)?;
        }
        eprintln!(
            "[cardbox] {} '{}' (backend {}, firmware {})",
            if resumed { "resuming" } else { "starting" },
            cfg.name,
            machine.backend_name(),
            machine.firmware()
        );
        *current.lock().unwrap() = Some(machine.stop_handle());
        if quit.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(0);
        }
        let display = machine.display();
        *control.lock().unwrap() = Some((machine.display(), machine.pointer(), machine.keyboard()));
        // Scripted typing (first boot only).
        for (delay, strokes) in std::mem::take(&mut scripted) {
            let kb = machine.keyboard();
            std::thread::spawn(move || {
                std::thread::sleep(delay);
                for s in strokes {
                    kb.push_scancodes(&s);
                    std::thread::sleep(Duration::from_millis(40));
                }
            });
        }
        // Scripted pointer clicks (first boot only). The USB tablet uses
        // absolute coordinates, so a pixel maps straight onto the guest screen.
        for (delay, px, py, count) in std::mem::take(&mut clicks) {
            let pointer = machine.pointer();
            let display = machine.display();
            std::thread::spawn(move || {
                std::thread::sleep(delay);
                let (w, h) = display.size();
                if w == 0 || h == 0 {
                    return;
                }
                let fx = px as f64 / w as f64;
                let fy = py as f64 / h as f64;
                // Move there first so the position registers, then click.
                pointer.update(fx, fy, 0, 0);
                std::thread::sleep(Duration::from_millis(80));
                for _ in 0..count {
                    pointer.update(fx, fy, 1, 0); // left button down
                    std::thread::sleep(Duration::from_millis(50));
                    pointer.update(fx, fy, 0, 0); // left button up
                    std::thread::sleep(Duration::from_millis(70));
                }
            });
        }
        let result = machine.run();
        *current.lock().unwrap() = None;
        *control.lock().unwrap() = None;
        std::io::stdout().flush().ok();
        if o.screen {
            match display.text_screen() {
                Some(t) => eprintln!(
                    "[cardbox] screen ({}x{}):\n{}",
                    t.cols,
                    t.rows,
                    t.to_text().trim_end()
                ),
                None => eprintln!("[cardbox] screen: graphics mode"),
            }
        }
        if let Some(path) = &o.screenshot {
            let mut rgb = Vec::new();
            match display.render_graphics(&mut rgb) {
                Some(m) => match write_bmp(path, &rgb, m.width, m.height) {
                    Ok(()) => eprintln!(
                        "[cardbox] screenshot {}x{} written to {}",
                        m.width,
                        m.height,
                        path.display()
                    ),
                    Err(e) => eprintln!("[cardbox] screenshot failed: {e}"),
                },
                None => eprintln!("[cardbox] screenshot: text mode, nothing to capture"),
            }
        }
        let report = result?;
        eprintln!(
            "[cardbox] '{}' stopped: {} after {:.2?}",
            cfg.name, report.reason, report.elapsed
        );
        if o.regs {
            if let Some(r) = report.registers {
                eprintln!("{r}");
            }
        }
        return Ok(match report.reason {
            StopReason::Reset if !quit.load(std::sync::atomic::Ordering::SeqCst) => {
                eprintln!("[cardbox] restarting '{}'", cfg.name);
                // A snapshot may have changed the disk images.
                cfg = manager.get(&cfg.name)?;
                continue;
            }
            StopReason::GuestExit(c) => c as i32,
            StopReason::TripleFault => 3,
            _ => 0,
        });
    }
}

/// Snapshot of the running machine: its state is written while it is
/// paused, then it goes on with new differential disks.
fn live_snapshot(
    stop: &cardbox_vmm::StopHandle,
    home: &std::path::Path,
    vm: &str,
    name: &str,
) -> Result<()> {
    let manager = VmManager::new(home)?;
    let (mut info, state) = manager.begin_snapshot(vm, name, "")?;
    info.running = true;
    let (home, vm_name, done) = (home.to_path_buf(), vm.to_string(), info.clone());
    let hook: PausedHook = Box::new(move |disks| {
        let m = VmManager::new(home).map_err(|e| e.to_string())?;
        m.finish_snapshot(&vm_name, &done, Some(disks))
            .map_err(|e| e.to_string())
    });
    let r = stop
        .save_state(state, AfterSave::Resume, Some(hook))
        .recv()
        .context("the machine stopped")?;
    if r.is_err() {
        manager.abandon_snapshot(vm, &info);
    }
    Ok(r?)
}

/// Whoever reads the output may stop early (`cardbox list | head -1`):
/// then the program ends, without the message of a panic.
fn end_with_the_pipe() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let text = info.payload().downcast_ref::<String>();
        if text.is_some_and(|t| t.starts_with("failed printing to stdout")) {
            std::process::exit(0);
        }
        default(info);
    }));
}

fn main() {
    end_with_the_pipe();
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let cli = Cli::parse();
    match run(cli) {
        // Exit right away: the stdin thread may still be blocked in read().
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("error: {e:#}");
            std::process::exit(1);
        }
    }
}
