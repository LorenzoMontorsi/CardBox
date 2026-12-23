//! CardBox core: virtual machine definitions, the machine registry,
//! snapshots and virtual disk images.

pub mod config;
pub mod disk;
pub mod error;
pub mod manager;

pub use config::{Accel, DiskAttachment, SerialMode, SnapshotInfo, VmConfig};
pub use error::{Error, Result};
pub use manager::{VmLock, VmManager};
