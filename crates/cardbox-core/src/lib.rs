//! CardBox core: virtual machine definitions, the machine registry,
//! snapshots and virtual disk images.

pub mod config;
pub mod disk;
pub mod error;
pub mod manager;

pub use config::{
    Accel, BootDevice, ClipboardMode, ClockMode, DiskAttachment, DisplayConfig, Firmware,
    GraphicsCard, NetAdapter, NetAttachment, NicModel, PortForward, Protocol, Resolution,
    SerialMode, SharedFolder, SnapshotInfo, StorageController, VmConfig, valid_network_name,
};
pub use error::{Error, Result};
pub use manager::{VmLock, VmManager};
