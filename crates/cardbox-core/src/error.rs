use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid configuration file {path}: {source}")]
    ConfigParse {
        path: PathBuf,
        source: toml::de::Error,
    },
    #[error("cannot serialize configuration: {0}")]
    ConfigSerialize(#[from] toml::ser::Error),
    #[error("virtual machine '{0}' not found")]
    VmNotFound(String),
    #[error("virtual machine '{0}' already exists")]
    VmExists(String),
    #[error("snapshot '{0}' not found")]
    SnapshotNotFound(String),
    #[error("invalid name '{0}': use letters, digits, '-', '_', '.' or spaces")]
    InvalidName(String),
    #[error("invalid disk image: {0}")]
    InvalidDisk(String),
    #[error("access beyond end of disk (lba {lba}, {count} sectors, disk has {total})")]
    OutOfRange { lba: u64, count: u64, total: u64 },
    #[error("{0}")]
    Invalid(String),
}

pub type Result<T> = std::result::Result<T, Error>;
