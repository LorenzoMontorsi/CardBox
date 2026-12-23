//! A running virtual machine: RAM + I/O bus + one vCPU.

use crate::backend::{CpuExit, IoHandler, Kicker, Vcpu, create_vcpu};
use crate::cpu::{BootState, Registers};
use crate::devices::IoBus;
use crate::devices::ata::{AtaController, CMD_BASE, CTRL_PORT};
use crate::devices::debug_exit::{self, DebugExit};
use crate::devices::serial::{COM1, Serial};
use crate::memory::GuestMemory;
use crate::{Result, VmmError};
use cardbox_core::disk::{BlockDevice, SECTOR_SIZE, open_disk};
use cardbox_core::{Accel, VmConfig, VmManager};
use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Bytes waiting to be received by the guest on COM1.
pub type SerialInput = Arc<Mutex<VecDeque<u8>>>;

/// Where a boot sector is loaded and started, as a PC BIOS does.
pub const BOOT_ADDR: u16 = 0x7C00;

pub struct MachineOptions {
    /// Overrides the accelerator chosen in the machine's configuration.
    pub accel: Option<Accel>,
    pub serial_out: Box<dyn Write + Send>,
    pub serial_in: SerialInput,
}

impl MachineOptions {
    pub fn new(serial_out: Box<dyn Write + Send>) -> Self {
        MachineOptions {
            accel: None,
            serial_out,
            serial_in: Default::default(),
        }
    }

    pub fn with_accel(mut self, accel: Accel) -> Self {
        self.accel = Some(accel);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    /// The CPU executed HLT and nothing can wake it.
    Halted,
    /// The guest wrote this code to the debug exit port.
    GuestExit(u8),
    /// Stopped from the host ([`StopHandle::power_off`]).
    PoweredOff,
    /// Triple fault: the CPU shut down.
    TripleFault,
}

impl std::fmt::Display for StopReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StopReason::Halted => f.write_str("halted"),
            StopReason::GuestExit(c) => write!(f, "guest powered off (exit code {c})"),
            StopReason::PoweredOff => f.write_str("powered off by the host"),
            StopReason::TripleFault => f.write_str("triple fault"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RunReport {
    pub reason: StopReason,
    pub registers: Option<Registers>,
    pub backend: &'static str,
    pub elapsed: Duration,
}

/// Cloneable handle that powers the machine off from any thread.
#[derive(Clone)]
pub struct StopHandle {
    power_off: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    kicker: Kicker,
}

impl StopHandle {
    pub fn power_off(&self) {
        self.power_off.store(true, Ordering::SeqCst);
        // A kick can be lost if it lands just before the vCPU enters the
        // guest, so repeat until the vCPU has returned.
        for _ in 0..400 {
            if !self.running.load(Ordering::SeqCst) {
                break;
            }
            (self.kicker)();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }
}

struct Monitor {
    bus: IoBus,
    exit_code: Arc<AtomicI32>,
    power_off: Arc<AtomicBool>,
}

impl IoHandler for Monitor {
    fn io_in(&mut self, port: u16, size: u8) -> u32 {
        self.bus.read(port, size)
    }

    fn io_out(&mut self, port: u16, size: u8, value: u32) {
        self.bus.write(port, size, value)
    }

    fn should_stop(&self) -> bool {
        self.power_off.load(Ordering::SeqCst) || self.exit_code.load(Ordering::SeqCst) >= 0
    }
}

pub struct Machine {
    _mem: Arc<GuestMemory>,
    vcpu: Box<dyn Vcpu>,
    monitor: Monitor,
    running: Arc<AtomicBool>,
}

/// Opens the disks attached to a machine (by slot).
pub fn open_disks(manager: &VmManager, cfg: &VmConfig) -> Result<Vec<(u8, Box<dyn BlockDevice>)>> {
    cfg.disks
        .iter()
        .map(|d| {
            let path = manager.resolve_disk(cfg, &d.path);
            open_disk(&path, false)
                .map(|disk| (d.slot, disk))
                .map_err(|e| match e {
                    cardbox_core::Error::Io(io) => {
                        VmmError::NotBootable(format!("{}: {io}", path.display()))
                    }
                    e => e.into(),
                })
        })
        .collect()
}

impl Machine {
    /// Builds the machine and loads the boot sector of the disk in slot 0.
    pub fn new(
        cfg: &VmConfig,
        disks: Vec<(u8, Box<dyn BlockDevice>)>,
        opts: MachineOptions,
    ) -> Result<Self> {
        cfg.validate()?;
        if cfg.cpus > 1 {
            log::warn!("{} vCPUs requested; this version runs 1", cfg.cpus);
        }
        let accel = opts.accel.unwrap_or(cfg.accel);
        let mem = Arc::new(GuestMemory::new(cfg.memory_mb)?);

        let mut master = None;
        let mut slave = None;
        for (slot, disk) in disks {
            match slot {
                0 => master = Some(disk),
                _ => slave = Some(disk),
            }
        }
        let boot = master.as_mut().ok_or_else(|| {
            VmmError::NotBootable("no disk attached to slot 0 (primary master)".into())
        })?;
        let mut sector = [0u8; SECTOR_SIZE];
        boot.read_sectors(0, &mut sector)?;
        if sector[510..512] != [0x55, 0xAA] {
            return Err(VmmError::NotBootable(
                "the disk in slot 0 has no boot signature (55 AA)".into(),
            ));
        }
        mem.write(BOOT_ADDR as u64, &sector);

        let exit_code = Arc::new(AtomicI32::new(-1));
        let mut bus = IoBus::new();
        let serial = bus.add(Box::new(Serial::new(opts.serial_out, opts.serial_in)));
        bus.map(serial, COM1, 8);
        let ata = bus.add(Box::new(AtaController::new(master, slave)));
        bus.map(ata, CMD_BASE, 8);
        bus.map_at(ata, CTRL_PORT, 1, 8);
        let exit = bus.add(Box::new(DebugExit::new(exit_code.clone())));
        bus.map(exit, debug_exit::PORT, 1);

        let mut vcpu = create_vcpu(accel, mem.clone())?;
        vcpu.set_boot_state(&BootState {
            cs: 0,
            ip: BOOT_ADDR,
            ss: 0,
            sp: BOOT_ADDR,
            ds: 0,
            es: 0,
            dx: 0x0080,
        })?;
        log::info!(
            "machine '{}' ready: {} MB RAM, backend {}",
            cfg.name,
            cfg.memory_mb,
            vcpu.backend_name()
        );

        Ok(Machine {
            _mem: mem,
            vcpu,
            monitor: Monitor {
                bus,
                exit_code,
                power_off: Arc::new(AtomicBool::new(false)),
            },
            running: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Convenience: opens the disks of a registered machine and builds it.
    pub fn from_config(manager: &VmManager, cfg: &VmConfig, opts: MachineOptions) -> Result<Self> {
        let disks = open_disks(manager, cfg)?;
        Self::new(cfg, disks, opts)
    }

    pub fn backend_name(&self) -> &'static str {
        self.vcpu.backend_name()
    }

    pub fn stop_handle(&self) -> StopHandle {
        StopHandle {
            power_off: self.monitor.power_off.clone(),
            running: self.running.clone(),
            kicker: self.vcpu.kicker(),
        }
    }

    /// Runs the guest until it stops. Blocks the calling thread.
    pub fn run(&mut self) -> Result<RunReport> {
        let start = Instant::now();
        self.running.store(true, Ordering::SeqCst);
        let result = self.vcpu.run(&mut self.monitor);
        self.running.store(false, Ordering::SeqCst);
        let exit = result?;
        let code = self.monitor.exit_code.load(Ordering::SeqCst);
        let reason = if code >= 0 {
            StopReason::GuestExit(code as u8)
        } else {
            match exit {
                CpuExit::Halted => StopReason::Halted,
                CpuExit::StopRequested => StopReason::PoweredOff,
                CpuExit::Shutdown => StopReason::TripleFault,
            }
        };
        Ok(RunReport {
            reason,
            registers: self.vcpu.registers().ok(),
            backend: self.vcpu.backend_name(),
            elapsed: start.elapsed(),
        })
    }
}
