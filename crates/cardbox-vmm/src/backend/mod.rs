//! vCPU backends.

pub mod interp;
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
mod hvf;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod hvf_arm;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod kvm;
#[cfg(all(windows, target_arch = "x86_64"))]
mod whp;

use crate::cpu::{BootState, Registers};
pub use crate::devices::ioapic::{ApicMessage, ApicSink, LocalApic};
use crate::memory::GuestMemory;
use crate::{Result, VmmError};
use cardbox_core::Accel;
use std::sync::Arc;

/// Why a vCPU stopped running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CpuExit {
    /// HLT with nothing that could wake the CPU up.
    Halted,
    /// The I/O handler asked to stop (power off or guest exit).
    StopRequested,
    /// Triple fault / shutdown.
    Shutdown,
}

/// Callbacks from the vCPU into the monitor (devices and interrupts).
pub trait IoHandler {
    fn io_in(&mut self, port: u16, size: u8) -> u32;
    fn io_out(&mut self, port: u16, size: u8, value: u32);
    /// `rep ins`: `out.len() / size` reads of the same port.
    fn io_in_bulk(&mut self, port: u16, size: u8, out: &mut [u8]) {
        for c in out.chunks_mut(size as usize) {
            let v = self.io_in(port, size).to_le_bytes();
            let n = c.len();
            c.copy_from_slice(&v[..n]);
        }
    }
    /// `rep outs`: writes of consecutive elements of `data`.
    fn io_out_bulk(&mut self, port: u16, size: u8, data: &[u8]) {
        for c in data.chunks(size as usize) {
            let mut v = [0u8; 4];
            v[..c.len()].copy_from_slice(c);
            self.io_out(port, size, u32::from_le_bytes(v));
        }
    }
    /// Access to guest-physical addresses not backed by RAM/ROM.
    fn mmio_read(&mut self, addr: u64, data: &mut [u8]);
    fn mmio_write(&mut self, addr: u64, data: &[u8]);
    /// Polled after each exit; true ends [`Vcpu::run`] with `StopRequested`.
    fn should_stop(&self) -> bool;
    /// An external interrupt (PIC) is waiting to be delivered.
    fn interrupt_pending(&mut self) -> bool;
    /// INTA: returns the vector and marks the interrupt in service.
    fn acknowledge_interrupt(&mut self) -> Option<u8>;
    /// The CPU executed HLT with interrupts enabled: block until an
    /// interrupt is pending or a stop is requested.
    fn wait_for_interrupt(&mut self);
    /// The local APIC signalled EOI for a level-triggered vector.
    fn apic_eoi(&mut self, _vector: u8) {}
}

/// Interrupts a running vCPU from another thread so that it returns to the
/// monitor and checks [`IoHandler::should_stop`].
pub type Kicker = Arc<dyn Fn() + Send + Sync>;

pub trait Vcpu: Send {
    fn backend_name(&self) -> &'static str;
    fn set_boot_state(&mut self, state: &BootState) -> Result<()>;
    fn run(&mut self, io: &mut dyn IoHandler) -> Result<CpuExit>;
    fn registers(&mut self) -> Result<Registers>;
    fn kicker(&self) -> Kicker;
    /// Stops the time the guest sees (time stamp counter) until
    /// [`resume_clock`](Self::resume_clock). Called for every vCPU, none
    /// running, before saving or loading their state: writing the memory of
    /// the guest can take minutes.
    fn pause_clock(&mut self) {}
    /// Goes on from the time of the pause, or of the state loaded since.
    fn resume_clock(&mut self) {}
    /// The processor state for a saved machine (registers, local APIC,
    /// FPU). Only called while the vCPU is not running.
    fn save_state(&mut self) -> Result<Vec<u8>> {
        Err(VmmError::State(format!(
            "the {} backend cannot save the machine state",
            self.backend_name()
        )))
    }
    /// Restores what [`save_state`](Self::save_state) returned.
    fn load_state(&mut self, _data: &[u8]) -> Result<()> {
        Err(VmmError::State(format!(
            "the {} backend cannot restore a saved state",
            self.backend_name()
        )))
    }
    /// When the backend emulates the local APIC: where I/O APIC messages go.
    fn apic_sink(&self) -> Option<ApicSink> {
        None
    }
}

/// Creates the vCPUs of a machine for the requested accelerator: up to
/// `count`, fewer if the backend cannot run that many (the interpreter and
/// machines without a local APIC run one). The first is the bootstrap
/// processor.
pub fn create_vcpus(accel: Accel, mem: Arc<GuestMemory>, count: u32) -> Result<Vec<Box<dyn Vcpu>>> {
    let interp = |mem| -> Result<Vec<Box<dyn Vcpu>>> {
        if count > 1 {
            log::warn!("the interpreter runs 1 vCPU instead of {count}");
        }
        Ok(vec![Box::new(interp::Interpreter::new(mem))])
    };
    match accel {
        Accel::Interp => interp(mem),
        Accel::Hw => create_hw(mem, count),
        Accel::Auto => match create_hw(mem.clone(), count) {
            Ok(v) => Ok(v),
            Err(e) => {
                log::info!("{e}; falling back to the interpreter");
                interp(mem)
            }
        },
    }
}

#[allow(unused_variables)]
fn create_hw(mem: Arc<GuestMemory>, count: u32) -> Result<Vec<Box<dyn Vcpu>>> {
    #[cfg(all(windows, target_arch = "x86_64"))]
    return Ok(whp::WhpVcpu::create(mem, count)?
        .into_iter()
        .map(|v| Box::new(v) as Box<dyn Vcpu>)
        .collect());
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    return Ok(kvm::KvmVcpu::create(mem, count)?
        .into_iter()
        .map(|v| Box::new(v) as Box<dyn Vcpu>)
        .collect());
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    return Ok(hvf::HvfVcpu::create(mem, count)?
        .into_iter()
        .map(|v| Box::new(v) as Box<dyn Vcpu>)
        .collect());
    #[allow(unreachable_code)]
    Err(VmmError::HwUnavailable(format!(
        "no x86 hardware virtualization backend for {}-{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    )))
}

/// Name of the hardware backend for this host and whether it can be used.
pub fn hardware_backend_status() -> (&'static str, std::result::Result<(), String>) {
    #[cfg(all(windows, target_arch = "x86_64"))]
    return ("WHP (Windows Hypervisor Platform)", whp::probe());
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    return ("KVM", kvm::probe());
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    return ("HVF (Hypervisor.framework)", hvf::probe());
    #[allow(unreachable_code)]
    (
        "none",
        Err(format!(
            "not available on {}-{}",
            std::env::consts::OS,
            std::env::consts::ARCH
        )),
    )
}
