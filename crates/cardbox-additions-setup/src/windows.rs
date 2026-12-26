//! Windows 10 and 11: drivers signed by Microsoft, the service of the video
//! driver and the clipboard agent.

use crate::Task;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The service of virtio-win for the shared folders.
const FOLDERS: &str = "VirtioFsSvc";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// The number of the Windows build.
fn build() -> u32 {
    #[repr(C)]
    struct VersionInfo {
        size: u32,
        major: u32,
        minor: u32,
        build: u32,
        platform: u32,
        service_pack: [u16; 128],
    }
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlGetVersion(info: *mut VersionInfo) -> i32;
    }
    let mut v = VersionInfo {
        size: size_of::<VersionInfo>() as u32,
        major: 0,
        minor: 0,
        build: 0,
        platform: 0,
        service_pack: [0; 128],
    };
    // SAFETY: `v` is a writable OSVERSIONINFOW with its size set.
    unsafe { RtlGetVersion(&mut v) };
    v.build
}

/// The folder of the drivers and the architecture of the agent.
fn variant(build: u32, arch: &str) -> Result<(&'static str, &'static str), String> {
    if build < 10240 {
        return Err("Serve Windows 10 o successivo.".into());
    }
    match (arch.to_ascii_uppercase().as_str(), build >= 22000) {
        ("AMD64", true) => Ok(("w11-amd64", "x64")),
        ("AMD64", false) => Ok(("w10-amd64", "x64")),
        ("X86", _) => Ok(("w10-x86", "x86")),
        (other, _) => Err(format!("Processore non supportato: {other}.")),
    }
}

/// A program of Windows. This one is 32-bit: on a 64-bit system the real
/// System32 is called Sysnative.
fn system_program(name: &str) -> PathBuf {
    let windows = PathBuf::from(env("SystemRoot").unwrap_or_else(|| r"C:\Windows".into()));
    let native = windows.join("Sysnative").join(name);
    if native.is_file() {
        native
    } else {
        windows.join("System32").join(name)
    }
}

fn run(cmd: &mut Command) -> Result<i32, String> {
    let out = cmd
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("{}: {e}", cmd.get_program().to_string_lossy()))?;
    Ok(out.status.code().unwrap_or(-1))
}

/// Success, with whether a restart is needed.
fn outcome(what: &str, code: i32) -> Result<bool, String> {
    match code {
        0 | 259 => Ok(false), // 259: nothing to do
        3010 | 1641 => Ok(true),
        _ => Err(format!("{what}: errore {code}.")),
    }
}

fn drivers(dir: &Path) -> Result<bool, String> {
    let mut cmd = Command::new(system_program("pnputil.exe"));
    cmd.arg("/add-driver")
        .arg(dir.join("*.inf"))
        .args(["/subdirs", "/install"]);
    outcome("pnputil", run(&mut cmd)?)
}

/// Where the services go.
fn programs() -> Result<PathBuf, String> {
    let files = env("ProgramW6432")
        .or_else(|| env("ProgramFiles"))
        .ok_or("Manca la cartella Programmi.")?;
    let to = Path::new(&files).join("CardBox");
    std::fs::create_dir_all(&to).map_err(|e| format!("{}: {e}", to.display()))?;
    Ok(to)
}

/// The INF of the video driver leaves its service out.
fn screen(dir: &Path) -> Result<bool, String> {
    let to = programs()?;
    let service = to.join("vgpusrv.exe");
    if service.is_file() {
        run(Command::new(&service).arg("-u")).ok();
    }
    run(Command::new(system_program("taskkill.exe")).args(["/f", "/im", "viogpuap.exe"])).ok();
    for name in ["vgpusrv.exe", "viogpuap.exe"] {
        copy(&dir.join("viogpudo").join(name), &to.join(name))?;
    }
    outcome("vgpusrv", run(Command::new(&service).arg("-i"))?)
}

/// Writes the contents only: files of a CD are read-only. A program that
/// has just been stopped may hold its file for a moment.
fn copy(from: &Path, to: &Path) -> Result<(), String> {
    let data = std::fs::read(from).map_err(|e| format!("{}: {e}", from.display()))?;
    // A copy made by hand from the CD is read-only as well.
    if let Ok(m) = std::fs::metadata(to) {
        let mut p = m.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        p.set_readonly(false);
        std::fs::set_permissions(to, p).ok();
    }
    let mut tries = 0;
    loop {
        match std::fs::write(to, &data) {
            Ok(()) => return Ok(()),
            Err(e) if tries == 20 => return Err(format!("{}: {e}", to.display())),
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(250)),
        }
        tries += 1;
    }
}

/// The service that shows the shared folders as a disk, on WinFsp. With no
/// folder to show it waits.
fn folders(dir: &Path, winfsp: &Path) -> Result<bool, String> {
    let sc = |args: &[&str]| run(Command::new(system_program("sc.exe")).args(args));
    let service = programs()?.join("virtiofs.exe");
    sc(&["stop", FOLDERS]).ok();
    let restart = install(winfsp)?;
    copy(&dir.join("viofs").join("virtiofs.exe"), &service)?;
    // Names of Windows programs come in any case.
    let mut reg = Command::new(system_program("reg.exe"));
    reg.args(["add", r"HKLM\SOFTWARE\VirtIO-FS", "/v", "CaseInsensitive"])
        .args(["/t", "REG_DWORD", "/d", "1", "/f"]);
    outcome("reg", run(&mut reg)?)?;
    let path = format!("\"{}\"", service.display());
    match sc(&[
        "create",
        FOLDERS,
        "binPath=",
        &path,
        "start=",
        "auto",
        "depend=",
        "WinFsp.Launcher",
        "DisplayName=",
        "CardBox - Cartelle condivise",
    ])? {
        0 | 1073 => {} // 1073: there already
        e => return Err(format!("sc: errore {e}.")),
    }
    match sc(&["start", FOLDERS])? {
        0 | 1056 => Ok(restart), // 1056: running
        _ if restart => Ok(true),
        e => Err(format!("Il servizio non parte: errore {e}.")),
    }
}

fn install(msi: &Path) -> Result<bool, String> {
    let mut cmd = Command::new(system_program("msiexec.exe"));
    cmd.arg("/i").arg(msi).args(["/qn", "/norestart"]);
    outcome("msiexec", run(&mut cmd)?)
}

pub fn tasks(cd: &Path) -> Result<Vec<Task>, String> {
    let arch = env("PROCESSOR_ARCHITEW6432")
        .or_else(|| env("PROCESSOR_ARCHITECTURE"))
        .unwrap_or_default();
    let (folder, msi) = variant(build(), &arch)?;
    let windows = cd.join("windows");
    let dir = windows.join(folder);
    // The 64-bit agent is the nefarius build 0.13.0, which can receive dropped
    // files; for 32-bit there is only the older 0.10.0 (clipboard, no files).
    let version = if msi == "x64" { "0.13.0" } else { "0.10.0" };
    let msi = windows.join(format!("spice-vdagent-{msi}-{version}.msi"));
    let winfsp = windows.join("winfsp-2.2.26323.msi");
    if !dir.is_dir() || !msi.is_file() || !winfsp.is_file() {
        return Err("Mancano i file di installazione: avvia il Setup dal CD.".into());
    }
    let (gpu, fs) = (dir.clone(), dir.clone());
    Ok(vec![
        Task {
            title: "Driver",
            detail: "Rete, disco, schermo e cartelle VirtIO, firmati da Microsoft",
            run: Box::new(move || drivers(&dir)),
        },
        Task {
            title: "Schermo",
            detail: "La risoluzione segue la finestra della macchina",
            run: Box::new(move || screen(&gpu)),
        },
        Task {
            title: "Appunti condivisi",
            detail: "Copia e incolla fra il computer e la macchina",
            run: Box::new(move || install(&msi)),
        },
        Task {
            title: "Cartelle condivise",
            detail: "Le cartelle scelte nelle impostazioni, nell'unità Z:",
            run: Box::new(move || folders(&fs, &winfsp)),
        },
    ])
}

pub fn restart() {
    run(Command::new(system_program("shutdown.exe")).args(["/r", "/t", "0"])).ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_for_each_windows() {
        assert_eq!(variant(26100, "AMD64"), Ok(("w11-amd64", "x64")));
        assert_eq!(variant(19045, "amd64"), Ok(("w10-amd64", "x64")));
        assert_eq!(variant(19045, "x86"), Ok(("w10-x86", "x86")));
        assert!(variant(26100, "ARM64").is_err());
        assert!(variant(7601, "AMD64").is_err());
        assert!(build() >= 10240);
        // They are on the CD.
        let cd = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../guest-additions");
        assert_eq!(tasks(&cd).unwrap().len(), 4);
    }

    #[test]
    fn exit_codes() {
        assert_eq!(outcome("x", 0), Ok(false));
        assert_eq!(outcome("x", 259), Ok(false));
        assert_eq!(outcome("x", 3010), Ok(true));
        assert!(outcome("x", 1603).is_err());
    }
}
