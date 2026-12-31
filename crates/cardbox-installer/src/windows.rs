//! Windows install: a per-user install (no administrator needed). The CardBox
//! binaries go in `%LOCALAPPDATA%\Programs\CardBox`, with a Start Menu and
//! desktop shortcut, the folder on the user PATH, and an entry in
//! "App & features" whose Uninstall runs this program again with `--uninstall`.

use crate::Task;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const APP: &str = "CardBox";
const UNINSTALL_KEY: &str =
    r"HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\CardBox";

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Default install folder: per-user, so no elevation is needed.
pub fn default_dir() -> PathBuf {
    let base = env("LOCALAPPDATA").unwrap_or_else(|| {
        format!(
            r"{}\AppData\Local",
            env("USERPROFILE").unwrap_or_else(|| r"C:\Users\Default".into())
        )
    });
    PathBuf::from(base).join("Programs").join(APP)
}

/// Escapes a value for a single-quoted PowerShell string.
fn q(s: &str) -> String {
    s.replace('\'', "''")
}

/// Runs a PowerShell script with no console window; errors on failure.
fn ps(script: &str) -> Result<(), String> {
    let out = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("powershell: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr)
            .lines()
            .next()
            .unwrap_or("errore")
            .to_string())
    }
}

/// Writes a file, clearing a read-only flag and retrying briefly if it is held.
fn write_file(to: &Path, data: &[u8]) -> Result<(), String> {
    if let Ok(m) = std::fs::metadata(to) {
        let mut p = m.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        p.set_readonly(false);
        std::fs::set_permissions(to, p).ok();
    }
    let mut tries = 0;
    loop {
        match std::fs::write(to, data) {
            Ok(()) => return Ok(()),
            Err(e) if tries == 20 => return Err(format!("{}: {e}", to.display())),
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
        tries += 1;
    }
}

/// Waits until the manager in `dir` has ended: Windows lets nobody write a
/// program that runs. Whoever comes after says what went wrong.
pub fn wait_closed(dir: &Path) {
    let manager = dir.join("cardbox-gui.exe");
    for _ in 0..100 {
        if !manager.exists() || std::fs::OpenOptions::new().append(true).open(&manager).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Opens the manager in `dir`.
pub fn open(dir: &Path) -> std::io::Result<()> {
    Command::new(dir.join("cardbox-gui.exe"))
        .current_dir(dir)
        .spawn()
        .map(drop)
}

/// Copies the baked-in binaries into `dir`, plus this program as the uninstaller.
fn copy_payload(
    dir: &Path,
    payload: &'static [(&'static str, &'static [u8])],
) -> Result<(), String> {
    if payload.is_empty() {
        return Err("Installer incompleto: nessun programma incorporato.".into());
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for (name, bytes) in payload {
        write_file(&dir.join(name), bytes)?;
    }
    // The uninstaller is this very program, copied next to the binaries.
    if let Ok(me) = std::env::current_exe() {
        if let Ok(bytes) = std::fs::read(&me) {
            write_file(&dir.join("uninstall.exe"), &bytes)?;
        }
    }
    Ok(())
}

/// A `.lnk` to `target`, made through the Windows shell.
fn shortcut(lnk: &Path, target: &Path, workdir: &Path) -> Result<(), String> {
    if let Some(parent) = lnk.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let script = format!(
        "$w = New-Object -ComObject WScript.Shell; \
         $s = $w.CreateShortcut('{lnk}'); \
         $s.TargetPath = '{target}'; \
         $s.WorkingDirectory = '{work}'; \
         $s.IconLocation = '{target},0'; \
         $s.Description = 'CardBox'; \
         $s.Save()",
        lnk = q(&lnk.to_string_lossy()),
        target = q(&target.to_string_lossy()),
        work = q(&workdir.to_string_lossy()),
    );
    ps(&script)
}

fn shortcuts(dir: &Path) -> Result<(), String> {
    let exe = dir.join("cardbox-gui.exe");
    let start = PathBuf::from(env("APPDATA").ok_or("Manca %APPDATA%.")?)
        .join(r"Microsoft\Windows\Start Menu\Programs")
        .join("CardBox.lnk");
    shortcut(&start, &exe, dir)?;
    if let Some(profile) = env("USERPROFILE") {
        let desktop = PathBuf::from(profile).join("Desktop").join("CardBox.lnk");
        shortcut(&desktop, &exe, dir).ok(); // the desktop is optional
    }
    Ok(())
}

/// Adds `dir` to the user PATH if it is not there; the broadcast that
/// `SetEnvironmentVariable` does lets new consoles see it.
fn path_add(dir: &Path) -> Result<(), String> {
    let d = q(&dir.to_string_lossy());
    let script = format!(
        "$p = [Environment]::GetEnvironmentVariable('Path','User'); \
         if (-not $p) {{ $p = '' }} \
         $parts = $p.Split(';') | Where-Object {{ $_ -ne '' }}; \
         if ($parts -notcontains '{d}') {{ \
            $parts += '{d}'; \
            [Environment]::SetEnvironmentVariable('Path', ($parts -join ';'), 'User') \
         }}"
    );
    ps(&script)
}

/// Writes the "App & features" entry; its Uninstall runs us with `--uninstall`.
fn register_uninstall(dir: &Path) -> Result<(), String> {
    let loc = q(&dir.to_string_lossy());
    let icon = q(&dir.join("cardbox-gui.exe").to_string_lossy());
    let uninst = q(&format!(
        "\"{}\" --uninstall",
        dir.join("uninstall.exe").to_string_lossy()
    ));
    let version = env!("CARGO_PKG_VERSION");
    let script = format!(
        "New-Item -Path '{key}' -Force | Out-Null; \
         Set-ItemProperty -Path '{key}' -Name 'DisplayName' -Value 'CardBox'; \
         Set-ItemProperty -Path '{key}' -Name 'DisplayVersion' -Value '{version}'; \
         Set-ItemProperty -Path '{key}' -Name 'Publisher' -Value 'CardBox'; \
         Set-ItemProperty -Path '{key}' -Name 'InstallLocation' -Value '{loc}'; \
         Set-ItemProperty -Path '{key}' -Name 'DisplayIcon' -Value '{icon}'; \
         Set-ItemProperty -Path '{key}' -Name 'UninstallString' -Value '{uninst}'; \
         Set-ItemProperty -Path '{key}' -Name 'NoModify' -Type DWord -Value 1; \
         Set-ItemProperty -Path '{key}' -Name 'NoRepair' -Type DWord -Value 1",
        key = UNINSTALL_KEY,
    );
    ps(&script)
}

pub fn tasks(
    dir: PathBuf,
    payload: &'static [(&'static str, &'static [u8])],
) -> Vec<Task> {
    vec![
        Task {
            title: "File del programma",
            detail: "Copia il gestore, la finestra della macchina e il comando «cardbox»",
            run: {
                let d = dir.clone();
                Box::new(move || copy_payload(&d, payload))
            },
        },
        Task {
            title: "Collegamenti",
            detail: "Menu Start e desktop",
            run: {
                let d = dir.clone();
                Box::new(move || shortcuts(&d))
            },
        },
        Task {
            title: "Comando «cardbox»",
            detail: "Aggiunge la cartella al PATH dell'utente",
            run: {
                let d = dir.clone();
                Box::new(move || path_add(&d))
            },
        },
        Task {
            title: "Disinstallazione",
            detail: "Voce in «App e funzionalità»",
            run: Box::new(move || register_uninstall(&dir)),
        },
    ]
}

/// Removes a previous install: shortcuts, PATH entry, registry entry and files.
/// The uninstaller runs from the install folder, so it cannot delete itself; a
/// short detached command removes the folder once we have exited.
pub fn uninstall() -> i32 {
    let dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(default_dir);
    let mut code = 0;
    let mut warn = |r: Result<(), String>| {
        if let Err(e) = r {
            eprintln!("{e}");
            code = 1;
        }
    };

    // Shortcuts.
    if let Some(appdata) = env("APPDATA") {
        std::fs::remove_file(
            PathBuf::from(appdata).join(r"Microsoft\Windows\Start Menu\Programs\CardBox.lnk"),
        )
        .ok();
    }
    if let Some(profile) = env("USERPROFILE") {
        std::fs::remove_file(PathBuf::from(profile).join(r"Desktop\CardBox.lnk")).ok();
    }

    // PATH entry.
    let d = q(&dir.to_string_lossy());
    warn(ps(&format!(
        "$p = [Environment]::GetEnvironmentVariable('Path','User'); \
         if ($p) {{ \
            $parts = $p.Split(';') | Where-Object {{ $_ -ne '' -and $_ -ne '{d}' }}; \
            [Environment]::SetEnvironmentVariable('Path', ($parts -join ';'), 'User') \
         }}"
    )));

    // Registry entry.
    warn(ps(&format!(
        "Remove-Item -Path '{UNINSTALL_KEY}' -Recurse -Force -ErrorAction SilentlyContinue"
    )));

    // Files, except this running uninstaller; then the folder, after we exit.
    for name in ["cardbox.exe", "cardbox-gui.exe", "cardbox-vm.exe"] {
        std::fs::remove_file(dir.join(name)).ok();
    }
    let dirs = q(&dir.to_string_lossy());
    Command::new("cmd.exe")
        .args(["/c", "ping 127.0.0.1 -n 2 >nul & rmdir /s /q"])
        .arg(&*dir.to_string_lossy())
        .creation_flags(CREATE_NO_WINDOW | 0x0000_0008) // DETACHED_PROCESS
        .spawn()
        .ok();
    let _ = dirs;
    code
}

/// A folder picker; returns the chosen path, or None if cancelled.
pub fn browse() -> Option<String> {
    let script = "Add-Type -AssemblyName System.Windows.Forms; \
         $d = New-Object System.Windows.Forms.FolderBrowserDialog; \
         if ($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { \
            [Console]::Out.Write($d.SelectedPath) }";
    let out = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-STA", "-Command", script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!path.is_empty()).then_some(path)
}
