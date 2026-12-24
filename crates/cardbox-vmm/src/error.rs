#[derive(Debug, thiserror::Error)]
pub enum VmmError {
    #[error(transparent)]
    Core(#[from] cardbox_core::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("hardware acceleration unavailable: {0}")]
    HwUnavailable(String),
    #[error("hypervisor error: {0}")]
    Backend(String),
    #[error("unsupported instruction {bytes} at {cs:04x}:{ip:04x}")]
    Unsupported { cs: u16, ip: u16, bytes: String },
    #[error("cannot allocate {0} MB of guest memory")]
    OutOfMemory(u32),
    #[error("no bootable disk: {0}")]
    NotBootable(String),
    #[error("saved state: {0}")]
    State(String),
}

pub type Result<T> = std::result::Result<T, VmmError>;
