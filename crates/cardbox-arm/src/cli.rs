//! The commands.

use crate::boot::{BootConfig, DEFAULT_CMDLINE};
use crate::terminal::{ESCAPE, RawMode};
use anyhow::{Context, Result, bail};
use cardbox_core::disk::{self, DiskFormat};
use cardbox_core::{DiskAttachment, NetAttachment, VmConfig, VmManager};
use cardbox_vmm::machine_arm::{
    ArmConfig, ArmDisk, ArmMachine, ArmSerialInput, ArmStop, ArmStopHandle, MAX_CPUS,
};
use clap::{Parser, Subcommand};
use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Asks the process that runs a machine to power it off.
const STOP_REQUEST: &str = ".arm-stop";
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
    /// Create a machine that boots a Linux kernel.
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
        /// An uncompressed ARM64 Linux Image; it is copied.
        #[arg(long)]
        kernel: PathBuf,
        #[arg(long)]
        initrd: Option<PathBuf>,
        #[arg(long, default_value = DEFAULT_CMDLINE)]
        cmdline: String,
    },
    /// Change what a machine boots.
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
    Start { vm: String },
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
            kernel,
            initrd,
            cmdline,
        } => {
            let mut vm = VmConfig::new(name);
            vm.os_type = "Linux ARM64".into();
            vm.memory_mb = memory;
            vm.cpus = cpus as u32;
            let mut vm = m.create(vm)?;
            let dir = m.vm_dir(&vm.name);
            let filled = (|| {
                let mut boot = BootConfig {
                    cmdline,
                    initrd: false,
                };
                boot.install(&dir, &kernel, initrd.as_deref())?;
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
            vm.cdrom = iso
                .map(|p| {
                    fs::canonicalize(&p).with_context(|| format!("cannot open {}", p.display()))
                })
                .transpose()?;
            Ok(m.save(&vm)?)
        }
        Command::Start { vm } => start(&m, &vm),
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

fn find(m: &VmManager, name: &str) -> Result<(VmConfig, BootConfig)> {
    let vm = m.get(name)?;
    let boot = BootConfig::load(&m.vm_dir(&vm.name))?
        .with_context(|| format!("'{}' is not an ARM machine", vm.name))?;
    Ok((vm, boot))
}

fn arm_config(m: &VmManager, vm: &VmConfig, boot: &BootConfig) -> Result<ArmConfig> {
    let (kernel, initrd) = boot.read_images(&m.vm_dir(&vm.name))?;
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
    Ok(ArmConfig {
        ram_mb: vm.memory_mb,
        cpus: vm.cpus.try_into().context("too many processors")?,
        kernel,
        initrd,
        cmdline: boot.cmdline.clone(),
        disks,
        nat: card.and_then(|n| n.mac_bytes()),
    })
}

/// The machine now running; another one takes its place at each reset.
type Current = Arc<Mutex<Option<(ArmSerialInput, ArmStopHandle)>>>;

fn start(m: &VmManager, name: &str) -> Result<()> {
    let (vm, boot) = find(m, name)?;
    let _lock = m.lock(&vm.name)?;
    let request = m.vm_dir(&vm.name).join(STOP_REQUEST);
    // Left by a request that came too late.
    let _ = fs::remove_file(&request);
    let config = arm_config(m, &vm, &boot)?;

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
            Ok(ArmStop::Reset) => {}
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
