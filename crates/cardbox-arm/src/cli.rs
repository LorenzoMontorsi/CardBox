//! The commands.

use crate::boot::{BootConfig, DEFAULT_CMDLINE};
use crate::terminal::{ESCAPE, RawMode};
use anyhow::{Context, Result, bail};
use cardbox_core::disk::{self, DiskFormat};
use cardbox_core::{DiskAttachment, Firmware, NetAttachment, Resolution, VmConfig, VmManager};
use cardbox_vmm::machine_arm::viewer::{ArmScreens, ArmViewer};
use cardbox_vmm::machine_arm::{
    ArmAudio, ArmBoot, ArmConfig, ArmDevices, ArmDisk, ArmMachine, ArmSerialInput, ArmStop,
    ArmStopHandle, MAX_CPUS,
};
use clap::{Parser, Subcommand};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Asks the process that runs a machine to power it off.
const STOP_REQUEST: &str = ".arm-stop";
/// The kind of system of the machines created with --windows.
const WINDOWS: &str = "Windows ARM64";
const POLL: Duration = Duration::from_millis(200);

#[derive(Parser)]
#[command(
    name = "cardbox-arm",
    version,
    about = "CardBox: ARM64 virtual machines on Apple Silicon"
)]
struct Cli {
    /// Folder holding the machines (default: ~/CardBox ARM VMs). Not the one
    /// of the x86 machines, whose manager cannot run these.
    #[arg(long, global = true, env = "CARDBOX_ARM_HOME")]
    home: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List the machines.
    List,
    /// Create a machine. It boots from its disks through UEFI, or directly a
    /// Linux kernel with --kernel.
    Create {
        name: String,
        /// Memory in MB.
        #[arg(long, default_value_t = 2048)]
        memory: u32,
        #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u8).range(1..=MAX_CPUS as i64))]
        cpus: u8,
        /// Also create an empty disk of this many MB.
        #[arg(long)]
        disk_size: Option<u64>,
        /// ISO image to insert, as with the cdrom command.
        #[arg(long)]
        iso: Option<PathBuf>,
        /// The machine is for Windows: its disks and its screen are of kinds
        /// that Windows has drivers for, and it has Secure Boot and a TPM.
        #[arg(long, conflicts_with = "kernel")]
        windows: bool,
        /// Folder with other UEFI firmware than the included one:
        /// AAVMF_CODE.fd and AAVMF_VARS.fd, as in Debian's package
        /// qemu-efi-aarch64. They are copied.
        #[arg(long, env = "CARDBOX_ARM_FIRMWARE", conflicts_with = "kernel")]
        firmware: Option<PathBuf>,
        /// An uncompressed ARM64 Linux Image; it is copied.
        #[arg(long)]
        kernel: Option<PathBuf>,
        #[arg(long, requires = "kernel")]
        initrd: Option<PathBuf>,
        #[arg(long, requires = "kernel", default_value = DEFAULT_CMDLINE)]
        cmdline: String,
    },
    /// Change the kernel a machine boots (not through UEFI).
    Boot {
        vm: String,
        /// New kernel; without --initrd it has none.
        #[arg(long)]
        kernel: Option<PathBuf>,
        #[arg(long, requires = "kernel")]
        initrd: Option<PathBuf>,
        #[arg(long)]
        cmdline: Option<String>,
    },
    /// Insert or eject an ISO image, which the guest sees as a read-only disk.
    Cdrom {
        vm: String,
        #[arg(required_unless_present = "eject")]
        iso: Option<PathBuf>,
        #[arg(long, conflicts_with = "iso")]
        eject: bool,
    },
    /// Run a machine with its serial console on this terminal (Ctrl-] powers
    /// it off).
    Start {
        vm: String,
        /// Boot the inserted ISO even if a disk has a system (once: when the
        /// machine restarts, the disks come first again).
        #[arg(long)]
        from_cdrom: bool,
    },
    /// Open a window with the screen of a running machine.
    View { vm: String },
    /// Power a running machine off at once, as by pulling the plug.
    Stop { vm: String },
    /// Delete a machine and the disks in its folder.
    Delete { vm: String },
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    let home = match cli.home {
        Some(home) => home,
        None => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?)
            .join("CardBox ARM VMs"),
    };
    let m = VmManager::new(home)?;
    match cli.command {
        Command::List => {
            for vm in m.list()? {
                let state = if m.is_running(&vm.name) {
                    "running"
                } else {
                    "off"
                };
                println!(
                    "{:<24} {:>6} MB  {} CPU  {state}",
                    vm.name, vm.memory_mb, vm.cpus
                );
            }
            Ok(())
        }
        Command::Create {
            name,
            memory,
            cpus,
            disk_size,
            iso,
            windows,
            firmware,
            kernel,
            initrd,
            cmdline,
        } => {
            let mut vm = VmConfig::new(name);
            let os = if windows { WINDOWS } else { "Linux ARM64" };
            vm.os_type = os.into();
            vm.tpm = windows;
            vm.secure_boot = windows;
            vm.firmware = Firmware::Uefi;
            vm.memory_mb = memory;
            vm.cpus = cpus as u32;
            vm.cdrom = iso.as_deref().map(find_iso).transpose()?;
            let mut vm = m.create(vm)?;
            let dir = m.vm_dir(&vm.name);
            let filled = (|| {
                let mut boot = BootConfig::default();
                if let Some(kernel) = kernel {
                    boot.cmdline = cmdline;
                    boot.install(&dir, &kernel, initrd.as_deref())?;
                } else {
                    boot.install_uefi(&dir, firmware.as_deref(), windows)?;
                }
                boot.save(&dir)?;
                if let Some(mb) = disk_size {
                    let size = mb.checked_mul(1 << 20).context("the disk is too large")?;
                    disk::create_disk(&dir.join("disk0.cbd"), size, DiskFormat::Cbd)?;
                    vm.disks.push(DiskAttachment {
                        slot: 0,
                        path: "disk0.cbd".into(),
                    });
                    m.save(&vm)?;
                }
                anyhow::Ok(())
            })();
            if let Err(e) = filled {
                // Nothing in it but what was just made.
                let _ = m.delete(&vm.name);
                return Err(e);
            }
            println!(
                "Machine '{0}' created. Start it with: cardbox-arm start \"{0}\"",
                vm.name
            );
            Ok(())
        }
        Command::Boot {
            vm,
            kernel,
            initrd,
            cmdline,
        } => {
            let (vm, mut boot) = find(&m, &vm)?;
            if boot.uefi {
                bail!("'{}' boots through UEFI, from its disks", vm.name);
            }
            let _lock = m.lock(&vm.name)?;
            let dir = m.vm_dir(&vm.name);
            if let Some(kernel) = kernel {
                boot.install(&dir, &kernel, initrd.as_deref())?;
            }
            if let Some(cmdline) = cmdline {
                boot.cmdline = cmdline;
            }
            boot.save(&dir)
        }
        Command::Cdrom { vm, iso, .. } => {
            let (mut vm, _) = find(&m, &vm)?;
            let _lock = m.lock(&vm.name)?;
            vm.cdrom = iso.as_deref().map(find_iso).transpose()?;
            Ok(m.save(&vm)?)
        }
        Command::Start { vm, from_cdrom } => start(&m, &vm, from_cdrom),
        Command::View { vm } => {
            let (vm, _) = find(&m, &vm)?;
            if !m.is_running(&vm.name) {
                bail!("'{}' is not running", vm.name);
            }
            let program = std::env::current_exe()?.with_file_name("cardbox-vm");
            std::process::Command::new(&program)
                .arg("--home")
                .arg(m.home())
                .args(["--attach", &vm.name])
                .spawn()
                .with_context(|| format!("cannot open {}", program.display()))?;
            Ok(())
        }
        Command::Stop { vm } => {
            let (vm, _) = find(&m, &vm)?;
            if !m.is_running(&vm.name) {
                bail!("'{}' is not running", vm.name);
            }
            fs::write(m.vm_dir(&vm.name).join(STOP_REQUEST), "")?;
            let start = Instant::now();
            while m.is_running(&vm.name) {
                if start.elapsed() > Duration::from_secs(10) {
                    bail!("'{}' does not stop", vm.name);
                }
                std::thread::sleep(POLL / 4);
            }
            Ok(())
        }
        Command::Delete { vm } => {
            let (vm, _) = find(&m, &vm)?;
            Ok(m.delete(&vm.name)?)
        }
    }
}

fn find_iso(path: &Path) -> Result<PathBuf> {
    fs::canonicalize(path).with_context(|| format!("cannot open {}", path.display()))
}

fn find(m: &VmManager, name: &str) -> Result<(VmConfig, BootConfig)> {
    let vm = m.get(name)?;
    let boot = BootConfig::load(&m.vm_dir(&vm.name))?
        .with_context(|| format!("'{}' is not an ARM machine", vm.name))?;
    Ok((vm, boot))
}

fn arm_config(m: &VmManager, vm: &VmConfig, boot: &BootConfig) -> Result<ArmConfig> {
    let mut disks: Vec<_> = vm
        .disks
        .iter()
        .map(|d| ArmDisk {
            path: m.resolve_disk(vm, &d.path),
            read_only: false,
        })
        .collect();
    disks.extend(vm.cdrom.iter().map(|path| ArmDisk {
        path: path.clone(),
        read_only: true,
    }));
    let card = vm
        .network
        .iter()
        .find(|n| n.enabled && n.attachment == NetAttachment::Nat);
    let devices = if vm.os_type == WINDOWS {
        ArmDevices::Standard
    } else {
        ArmDevices::Virtio
    };
    Ok(ArmConfig {
        devices,
        ram_mb: vm.memory_mb,
        cpus: vm.cpus.try_into().context("too many processors")?,
        boot: boot.load_images(&m.vm_dir(&vm.name), (0..disks.len()).collect())?,
        disks,
        nat: card.and_then(|n| n.mac_bytes()),
        tpm: vm.tpm.then(|| m.tpm_path(&vm.name)),
        audio: vm.audio.then(|| ArmAudio {
            pipes: crate::host_audio::start(),
            microphone: vm.audio_input,
        }),
        local_clock: vm.local_clock(),
        screen: Some(vm.display.resolution.unwrap_or(Resolution::DEFAULT)),
    })
}

/// The machine now running; another one takes its place at each reset.
type Current = Arc<Mutex<Option<(ArmSerialInput, ArmStopHandle)>>>;

fn start(m: &VmManager, name: &str, from_cdrom: bool) -> Result<()> {
    let (vm, boot) = find(m, name)?;
    if from_cdrom && !(boot.uefi && vm.cdrom.is_some()) {
        bail!("'{}' has no ISO to boot through UEFI", vm.name);
    }
    let _lock = m.lock(&vm.name)?;
    let request = m.vm_dir(&vm.name).join(STOP_REQUEST);
    // Left by a request that came too late.
    let _ = fs::remove_file(&request);
    let mut config = arm_config(m, &vm, &boot)?;
    let screens = ArmScreens::default();
    let _viewer = ArmViewer::start(&m.vm_dir(&vm.name), screens.clone())
        .context("cannot publish the screen")?;
    if from_cdrom && let ArmBoot::Uefi { order, .. } = &mut config.boot {
        order.rotate_right(1);
    }

    let current: Current = Arc::default();
    let stop = {
        let current = current.clone();
        move || {
            if let Some((_, handle)) = &*current.lock().unwrap() {
                handle.stop();
            }
        }
    };
    let mut raw = None;
    let result = loop {
        let machine = match ArmMachine::new(&config, Box::new(std::io::stdout())) {
            Ok(machine) => machine,
            Err(e) => break Err(e),
        };
        *screens.lock().unwrap() = machine.screen();
        let first = current
            .lock()
            .unwrap()
            .replace((machine.serial_input(), machine.stop_handle()))
            .is_none();
        if first {
            eprintln!(
                "[cardbox-arm] '{}' is running; Ctrl-] powers it off",
                vm.name
            );
            raw = RawMode::enter();
            spawn_keyboard(current.clone(), stop.clone());
            let (request, stop) = (request.clone(), stop.clone());
            std::thread::spawn(move || {
                loop {
                    std::thread::sleep(POLL);
                    if fs::remove_file(&request).is_ok() {
                        stop();
                    }
                }
            });
        }
        match machine.run() {
            Ok(ArmStop::Reset) => {
                if let ArmBoot::Uefi { order, .. } = &mut config.boot {
                    order.sort();
                }
            }
            r => break r,
        }
    };
    drop(raw);
    let how = match result? {
        ArmStop::PowerOff => "powered off by the guest",
        _ => "powered off",
    };
    eprintln!("\n[cardbox-arm] '{}' {how}", vm.name);
    Ok(())
}

fn spawn_keyboard(current: Current, stop: impl Fn() + Send + 'static) {
    std::thread::spawn(move || {
        let terminal = std::io::IsTerminal::is_terminal(&std::io::stdin());
        let mut keys = [0; 256];
        while let Ok(n @ 1..) = std::io::stdin().read(&mut keys) {
            // Only a key: piped input may contain any byte.
            if terminal && keys[..n].contains(&ESCAPE) {
                stop();
            } else if let Some((input, _)) = &*current.lock().unwrap() {
                input.send(&keys[..n]);
            }
        }
    });
}
