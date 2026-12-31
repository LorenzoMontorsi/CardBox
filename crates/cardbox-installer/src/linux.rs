//! On Linux CardBox is shipped as native packages (.deb/.rpm) and an AppImage,
//! so this graphical installer is not used there. This stub keeps the crate
//! building on Linux (the CI builds every crate on three systems).

use crate::Task;
use std::path::{Path, PathBuf};

pub fn default_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(home).join(".local")
}

pub fn browse() -> Option<String> {
    None
}

pub fn wait_closed(_dir: &Path) {}

pub fn open(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

pub fn uninstall() -> i32 {
    0
}

pub fn tasks(
    _dir: PathBuf,
    _payload: &'static [(&'static str, &'static [u8])],
) -> Vec<Task> {
    vec![Task {
        title: "Pacchetto nativo",
        detail: "Su Linux usa il pacchetto .deb/.rpm o l'AppImage",
        run: Box::new(|| {
            Err("Su Linux installa CardBox dal pacchetto .deb/.rpm o dall'AppImage.".into())
        }),
    }]
}
