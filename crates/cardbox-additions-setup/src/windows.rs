//! Windows 7 through 11: the VirtIO drivers, the service of the video driver
//! (Windows 10 and 11) and the clipboard agent. On Windows 7, 8 and 8.1 the
//! drivers are the virtio-win 0.1.173 build, the last one with a SHA-1 signed
//! catalog that those systems validate without the SHA-2 servicing update.

use crate::Task;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The service of virtio-win for the shared folders.
const FOLDERS: &str = "VirtioFsSvc";
/// Our own, of `CardBoxClock.cs`.
const CLOCK: &str = "CardBoxClock";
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

/// The folder of the drivers and the architecture of the agent. Windows 7, 8
/// and 8.1 get the virtio-win 0.1.173 drivers (SHA-1 catalog); Windows 10 and
/// 11 the newer Microsoft-signed build.
fn variant(build: u32, arch: &str) -> Result<(&'static str, &'static str), String> {
    let is64 = match arch.to_ascii_uppercase().as_str() {
        "AMD64" => true,
        "X86" => false,
        other => return Err(format!("Processore non supportato: {other}.")),
    };
    let folder = if build >= 22000 {
        if is64 {
            "w11-amd64"
        } else {
            return Err("Windows 11 a 32-bit non esiste.".into());
        }
    } else if build >= 10240 {
        if is64 { "w10-amd64" } else { "w10-x86" }
    } else if build >= 9600 {
        if is64 { "w8.1-amd64" } else { "w8.1-x86" }
    } else if build >= 9200 {
        if is64 { "w8-amd64" } else { "w8-x86" }
    } else if build >= 7600 {
        if is64 { "w7-amd64" } else { "w7-x86" }
    } else {
        return Err("Serve Windows 7 o successivo.".into());
    };
    Ok((folder, if is64 { "x64" } else { "x86" }))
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

/// Installs the VirtIO drivers in `dir` and stages viostor for the boot.
///
/// Windows 10 and 11 take the whole folder at once with `pnputil /add-driver`.
/// Windows 7, 8 and 8.1 lack that switch, so there each INF goes in with the
/// old `pnputil -i -a`; and first the Red Hat signing certificate is put in the
/// Trusted Publishers store, so the SHA-1 signed drivers install with no prompt,
/// the way VirtualBox does it. Without that step they still install, only with
/// the benign "do you want to install this device software?" click.
fn drivers(dir: &Path, legacy: bool) -> Result<bool, String> {
    if !legacy {
        let mut cmd = Command::new(system_program("pnputil.exe"));
        cmd.arg("/add-driver")
            .arg(dir.join("*.inf"))
            .args(["/subdirs", "/install"]);
        let restart = outcome("pnputil", run(&mut cmd)?)?;
        preload_viostor(dir)?;
        return Ok(restart);
    }
    trust_publisher(dir)?;
    let mut restart = false;
    for inf in infs(dir)? {
        let mut cmd = Command::new(system_program("pnputil.exe"));
        cmd.args(["-i", "-a"]).arg(&inf);
        if outcome("pnputil", run(&mut cmd)?)? {
            restart = true;
        }
    }
    preload_viostor(dir)?;
    Ok(restart)
}

/// Pre-trusts the Red Hat publisher so the SHA-1 signed Windows 7/8 drivers
/// install silently. The certificates ride on the CD next to the driver
/// folders: the drivers were signed with more than one.
fn trust_publisher(dir: &Path) -> Result<(), String> {
    let windows = dir.parent().ok_or("Manca la cartella dei driver.")?;
    for name in ["redhat-virtio-2018.cer", "redhat-virtio-2019.cer"] {
        let mut cmd = Command::new(system_program("certutil.exe"));
        cmd.args(["-addstore", "-f", "TrustedPublisher"])
            .arg(windows.join(name));
        match run(&mut cmd)? {
            0 => {}
            e => return Err(format!("certutil: errore {e}")),
        }
    }
    Ok(())
}

/// Every `.inf` in `dir` and one folder below (enough for our driver layout).
fn infs(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let read = |d: &Path| std::fs::read_dir(d).map_err(|e| format!("{}: {e}", d.display()));
    let is_inf = |p: &Path| {
        p.extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("inf"))
    };
    let mut found = Vec::new();
    for entry in read(dir)? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.is_dir() {
            for sub in read(&path)? {
                let p = sub.map_err(|e| e.to_string())?.path();
                if is_inf(&p) {
                    found.push(p);
                }
            }
        } else if is_inf(&path) {
            found.push(path);
        }
    }
    Ok(found)
}

/// The real System32 for this (32-bit) process: Sysnative on 64-bit Windows.
fn system32() -> PathBuf {
    let windows = PathBuf::from(env("SystemRoot").unwrap_or_else(|| r"C:\Windows".into()));
    let native = windows.join("Sysnative");
    if native.is_dir() {
        native
    } else {
        windows.join("System32")
    }
}

/// A `reg add` (or other) command; errors on a non-zero exit.
fn reg(args: &[&str]) -> Result<(), String> {
    match run(Command::new(system_program("reg.exe")).args(args))? {
        0 => Ok(()),
        e => Err(format!("reg: errore {e}")),
    }
}

/// Stages the VirtIO disk driver so a Windows now on IDE/SATA keeps booting
/// after its disk controller is switched to virtio-blk. `pnputil` alone only
/// installs for hardware already present, so here we also: put `viostor.sys`
/// in `System32\drivers`, register it as a boot-start service, and map the
/// virtio-blk PCI IDs to it in the Critical Device Database, which the boot
/// loader reads to load the driver before the boot volume is mounted.
///
/// Harmless on a Windows already on virtio (the driver is there and the device
/// present): the file copy is skipped and the registry writes are idempotent.
fn preload_viostor(dir: &Path) -> Result<(), String> {
    // Don't overwrite a viostor.sys that is in use (we are already on virtio).
    let target = system32().join("drivers").join("viostor.sys");
    if !target.exists() {
        copy(&dir.join("viostor").join("viostor.sys"), &target)?;
    }
    // The boot-start kernel service (matches viostor.inf).
    let svc = r"HKLM\SYSTEM\CurrentControlSet\Services\viostor";
    reg(&["add", svc, "/v", "Type", "/t", "REG_DWORD", "/d", "1", "/f"])?;
    reg(&["add", svc, "/v", "Start", "/t", "REG_DWORD", "/d", "0", "/f"])?;
    reg(&["add", svc, "/v", "ErrorControl", "/t", "REG_DWORD", "/d", "1", "/f"])?;
    reg(&[
        "add", svc, "/v", "ImagePath", "/t", "REG_EXPAND_SZ", "/d",
        r"System32\drivers\viostor.sys", "/f",
    ])?;
    reg(&["add", svc, "/v", "Group", "/t", "REG_SZ", "/d", "SCSI miniport", "/f"])?;
    // Critical Device Database: the virtio-blk PCI IDs CardBox presents, mapped
    // to the viostor service and the SCSIAdapter class.
    const CLASS: &str = "{4D36E97B-E325-11CE-BFC1-08002BE10318}";
    let cddb = r"HKLM\SYSTEM\CurrentControlSet\Control\CriticalDeviceDatabase";
    for id in [
        "pci#ven_1af4&dev_1001&subsys_00021af4&rev_00",
        "pci#ven_1af4&dev_1001",
        "pci#ven_1af4&dev_1042&subsys_11001af4&rev_01",
        "pci#ven_1af4&dev_1042",
    ] {
        let key = format!(r"{cddb}\{id}");
        reg(&["add", &key, "/v", "Service", "/t", "REG_SZ", "/d", "viostor", "/f"])?;
        reg(&["add", &key, "/v", "ClassGUID", "/t", "REG_SZ", "/d", CLASS, "/f"])?;
    }
    Ok(())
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

/// The service that sets the clock after a pause of the machine. It is
/// compiled here, by the compiler of the .NET Framework that comes with
/// Windows: 3.5 with Windows 7, 4 with the later ones.
fn clock(source: &Path) -> Result<bool, String> {
    let sc = |args: &[&str]| run(Command::new(system_program("sc.exe")).args(args));
    let windows = PathBuf::from(env("SystemRoot").unwrap_or_else(|| r"C:\Windows".into()));
    let compiler = ["v4.0.30319", "v3.5", "v2.0.50727"]
        .iter()
        .map(|v| windows.join(r"Microsoft.NET\Framework").join(v).join("csc.exe"))
        .find(|p| p.is_file())
        .ok_or("Manca .NET Framework: dopo una sospensione l'ora va regolata a mano.")?;
    // A name of its own first: the service in use holds its file.
    let to = programs()?;
    let (service, new) = (to.join("CardBoxClock.exe"), to.join("CardBoxClock.new"));
    let mut csc = Command::new(compiler);
    csc.args(["/nologo", "/target:winexe", "/optimize"])
        .arg(format!("/out:{}", new.display()))
        .arg(source);
    outcome("csc", run(&mut csc)?)?;
    sc(&["stop", CLOCK]).ok();
    copy(&new, &service)?;
    std::fs::remove_file(&new).ok();
    let path = format!("\"{}\"", service.display());
    match sc(&[
        "create",
        CLOCK,
        "binPath=",
        &path,
        "start=",
        "auto",
        "DisplayName=",
        "CardBox - Orologio",
    ])? {
        0 | 1073 => {} // 1073: there already
        e => return Err(format!("sc: errore {e}.")),
    }
    match sc(&["start", CLOCK])? {
        0 | 1056 => Ok(false), // 1056: running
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
    let build = build();
    let (folder, msi) = variant(build, &arch)?;
    let windows = cd.join("windows");
    let dir = windows.join(folder);
    // The 64-bit agent is the nefarius build 0.13.0, which can receive dropped
    // files; for 32-bit there is only the older 0.10.0 (clipboard, no files).
    // The newer one needs the Universal CRT, which comes with Windows 10.
    let legacy = build < 10240;
    let msi = windows.join(match msi {
        "x64" if legacy => r"before-10\spice-vdagent-x64-0.10.0.msi",
        "x64" => "spice-vdagent-x64-0.13.0.msi",
        _ => "spice-vdagent-x86-0.10.0.msi",
    });
    if !dir.is_dir() || !msi.is_file() {
        return Err("Mancano i file di installazione: avvia il Setup dal CD.".into());
    }
    // Windows 7/8/8.1 take the older, SHA-1 signed drivers and the old pnputil.
    let drv = dir.clone();
    let mut tasks = vec![Task {
        title: "Driver",
        detail: if legacy {
            "Rete, disco e porta seriale VirtIO (firmati); pre-carica il disco VirtIO per il boot"
        } else {
            "Rete, disco, schermo e cartelle VirtIO (firmati); pre-carica il disco VirtIO per il boot"
        },
        run: Box::new(move || drivers(&drv, legacy)),
    }];
    // The video service and the shared folders exist only where their drivers
    // ship (Windows 10 and 11); on 7/8/8.1 there is no viogpudo or viofs.
    if dir.join("viogpudo").is_dir() {
        let gpu = dir.clone();
        tasks.push(Task {
            title: "Schermo",
            detail: "La risoluzione segue la finestra della macchina",
            run: Box::new(move || screen(&gpu)),
        });
    }
    tasks.push(Task {
        title: "Appunti condivisi",
        detail: "Copia e incolla fra il computer e la macchina",
        run: Box::new(move || install(&msi)),
    });
    let source = windows.join("CardBoxClock.cs");
    if !source.is_file() {
        return Err("Mancano i file di installazione: avvia il Setup dal CD.".into());
    }
    tasks.push(Task {
        title: "Orologio",
        detail: "L'ora torna giusta dopo una sospensione della macchina",
        run: Box::new(move || clock(&source)),
    });
    if dir.join("viofs").is_dir() {
        let winfsp = windows.join("winfsp-2.2.26323.msi");
        if !winfsp.is_file() {
            return Err("Mancano i file di installazione: avvia il Setup dal CD.".into());
        }
        let fs = dir.clone();
        tasks.push(Task {
            title: "Cartelle condivise",
            detail: "Le cartelle scelte nelle impostazioni, nell'unità Z:",
            run: Box::new(move || folders(&fs, &winfsp)),
        });
    }
    Ok(tasks)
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
        assert_eq!(variant(9600, "AMD64"), Ok(("w8.1-amd64", "x64")));
        assert_eq!(variant(9200, "x86"), Ok(("w8-x86", "x86")));
        assert_eq!(variant(7601, "AMD64"), Ok(("w7-amd64", "x64")));
        assert_eq!(variant(7600, "x86"), Ok(("w7-x86", "x86")));
        assert!(variant(26100, "ARM64").is_err());
        assert!(variant(7599, "AMD64").is_err()); // older than Windows 7
        assert!(variant(26100, "X86").is_err()); // no 32-bit Windows 11
        assert!(build() >= 10240); // the test host is Windows 10 or 11
        // The driver files are on the CD. On this (Windows 10/11) host, the
        // four tasks of the modern path are built.
        let cd = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../guest-additions");
        assert_eq!(tasks(&cd).unwrap().len(), 4);
        // The legacy driver folders and the signing certificate are shipped too.
        for folder in ["w7-amd64", "w7-x86", "w8-amd64", "w8-x86", "w8.1-amd64", "w8.1-x86"] {
            let dir = cd.join("windows").join(folder);
            assert!(dir.join("viostor").join("viostor.inf").is_file(), "{folder}");
            assert!(infs(&dir).unwrap().len() >= 3, "{folder}");
        }
        assert!(cd.join("windows").join("redhat-virtio-2019.cer").is_file());
    }

    #[test]
    fn exit_codes() {
        assert_eq!(outcome("x", 0), Ok(false));
        assert_eq!(outcome("x", 259), Ok(false));
        assert_eq!(outcome("x", 3010), Ok(true));
        assert!(outcome("x", 1603).is_err());
    }
}
