//! Linux has the virtio drivers already: only the clipboard agent is
//! missing, which comes from the packages of the distribution, and a place
//! for the shared folders.

use crate::Task;
use std::path::{Path, PathBuf};
use std::process::Command;

fn install(script: &Path) -> Result<bool, String> {
    // pkexec asks for the password in a window.
    let out = Command::new("pkexec")
        .arg("sh")
        .arg(script)
        .output()
        .map_err(|e| format!("pkexec: {e}"))?;
    if out.status.success() {
        return Ok(false);
    }
    let text = String::from_utf8_lossy(&out.stderr);
    let last = text.lines().rfind(|l| !l.trim().is_empty());
    Err(last.unwrap_or("Installazione non riuscita.").to_string())
}

pub fn tasks(cd: &Path) -> Result<Vec<Task>, String> {
    let script: PathBuf = cd.join("linux/installa.sh");
    if !script.is_file() {
        return Err("Mancano i file di installazione: avvia il Setup dal CD.".into());
    }
    Ok(vec![Task {
        title: "Appunti e cartelle condivise",
        detail: "Copia e incolla (spice-vdagent) e cartelle in /media/cardbox",
        run: Box::new(move || install(&script)),
    }])
}

pub fn restart() {
    Command::new("systemctl").arg("reboot").status().ok();
}
