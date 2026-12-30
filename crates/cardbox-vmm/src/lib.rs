//! CardBox virtual machine monitor.
//!
//! A [`Machine`] owns guest RAM, an I/O port bus with emulated devices
//! (16550 UART, ATA PIO disk controller, debug exit port) and one virtual
//! CPU provided by a backend:
//!
//! | host                | backend                                   |
//! |---------------------|-------------------------------------------|
//! | Windows             | WHP (Windows Hypervisor Platform)         |
//! | Linux               | KVM                                       |
//! | every platform      | portable x86 real-mode interpreter        |
//!
//! With hardware acceleration the machine boots like a PC: SeaBIOS starts
//! from the reset vector and boots from disk or CD-ROM.

pub mod acpi;
pub mod agent;
pub mod audio;
pub mod backend;
pub mod cpu;
pub mod demo;
pub mod devices;
pub mod error;
pub mod firmware;
pub mod host;
pub mod machine;
pub mod machine2;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod machine_arm;
#[cfg(target_os = "macos")]
pub mod machine_macos;
pub mod memory;
pub mod net;
pub mod remote;
mod share;
pub mod smbios;
pub mod state;
mod varstore;

pub use agent::AgentLink;
pub use backend::{Kicker, hardware_backend_status};
pub use cpu::{BootState, Registers};
pub use devices::virtio::{AgentHandle, GpuHandle};
pub use error::{Result, VmmError};
pub use machine::{
    AfterSave, CdDrive, Display, Machine, MachineOptions, PausedHook, Pointer, RunReport,
    SerialInput, StopHandle, StopReason,
};
pub use machine2::Machine2;
pub use memory::GuestMemory;
