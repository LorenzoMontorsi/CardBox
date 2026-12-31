//! New versions of the program: asks GitHub for the latest release, and on
//! request downloads its package for this computer, checks it against the
//! SHA-256 that GitHub gives for it and installs it the way this copy was.

use crate::AppWindow;
use crate::lang::tr;
use cardbox_additions::{fetch_url, sha256_hex};
use slint::{ComponentHandle, Weak};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The project whose releases these are.
const REPO: &str = "LorenzoMontorsi/CardBox";

fn package_name(installed: &Installed, version: &str) -> Option<String> {
    Some(match installed {
        Installed::Setup(_) => format!("CardBox-{version}-Setup.exe"),
        Installed::Msi => format!("CardBox-{version}.msi"),
        Installed::Deb => format!("cardbox_{version}_amd64.deb"),
        Installed::Rpm => format!("cardbox-{version}-1.x86_64.rpm"),
        Installed::AppImage(_) => format!("CardBox-{version}-x86_64.AppImage"),
        Installed::MacApp(_) => {
            format!("CardBox-{version}-macOS-{}.dmg", std::env::consts::ARCH)
        }
        Installed::Unknown => return None,
    })
}

fn installed() -> Installed {
    let Ok(exe) = std::env::current_exe() else {
        return Installed::Unknown;
    };
    #[cfg(windows)]
    if let Some(dir) = exe.parent() {
        if dir.join("uninstall.exe").is_file() {
            return Installed::Setup(dir.into());
        }
        if std::env::var_os("ProgramFiles").is_some_and(|p| dir.starts_with(p)) {
            return Installed::Msi;
        }
    }
    #[cfg(target_os = "linux")]
    {
        // Another AppImage may have started this one: it leaves its variables.
        let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
        if let (Some(image), Some(dir)) = (var("APPIMAGE"), var("APPDIR")) {
            if exe.starts_with(dir) {
                return Installed::AppImage(image);
            }
        }
        if exe == Path::new("/usr/bin/cardbox-gui") {
            if run(Command::new("dpkg-query").args(["-W", "cardbox"])).is_ok() {
                return Installed::Deb;
            }
            if run(Command::new("rpm").args(["-q", "cardbox"])).is_ok() {
                return Installed::Rpm;
            }
        }
    }
    #[cfg(target_os = "macos")]
    if let Some(app) = exe.ancestors().nth(3).filter(|p| {
        // Not from the disk image, nor where macOS hides what was just
        // downloaded: those cannot be written.
        p.extension().is_some_and(|e| e == "app")
            && !p.starts_with("/Volumes")
            && !p.starts_with("/private/var/folders")
    }) {
        return Installed::MacApp(app.into());
    }
    Installed::Unknown
}

/// Windows keeps the files of running programs: a machine started elsewhere
/// would leave the update half done.
fn in_use(installed: &Installed) -> bool {
    let Installed::Setup(dir) = installed else {
        return false;
    };
    ["cardbox-vm.exe", "cardbox.exe"].iter().any(|name| {
        let file = dir.join(name);
        file.is_file() && std::fs::OpenOptions::new().append(true).open(file).is_err()
    })
}

/// What the window shows.
mod stage {
    pub const IDLE: i32 = 0;
    pub const CHECKING: i32 = 1;
    pub const NEWEST: i32 = 2;
    pub const FOUND: i32 = 3;
    pub const WORKING: i32 = 4;
    pub const FAILED: i32 = 5;
}

/// How this copy was installed. Not all exist on every system.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq)]
enum Installed {
    /// By `Setup.exe`, for this user, in this folder.
    Setup(PathBuf),
    Msi,
    Deb,
    Rpm,
    AppImage(PathBuf),
    MacApp(PathBuf),
    /// Unpacked or built by hand: only the page of the release helps.
    Unknown,
}

#[derive(Clone, Debug, PartialEq)]
struct Package {
    url: String,
    size: u64,
    sha256: String,
}

#[derive(Clone, Debug, PartialEq)]
struct Release {
    version: String,
    page: String,
    package: Option<Package>,
}

fn numbers(version: &str) -> Option<Vec<u32>> {
    let v = version.strip_prefix('v').unwrap_or(version);
    v.split('.').map(|n| n.parse().ok()).collect()
}

fn is_newer(version: &str, than: &str) -> bool {
    match (numbers(version), numbers(than)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

/// Reads the answer of GitHub about a release.
fn parse(json: &str, installed: &Installed) -> Option<Release> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let tag = v["tag_name"].as_str()?;
    numbers(tag)?;
    let version = tag.trim_start_matches('v').to_string();
    let here = format!("https://github.com/{REPO}/");
    let page = v["html_url"].as_str().filter(|p| p.starts_with(&here))?;
    let name = package_name(installed, &version);
    let package = v["assets"].as_array().and_then(|all| {
        let a = all.iter().find(|a| a["name"].as_str() == name.as_deref())?;
        let sha256 = a["digest"].as_str()?.strip_prefix("sha256:")?;
        let url = a["browser_download_url"].as_str()?;
        let good = sha256.len() == 64 && url.starts_with(&here);
        good.then(|| Package {
            url: url.into(),
            size: a["size"].as_u64().unwrap_or(0),
            sha256: sha256.to_ascii_lowercase(),
        })
    });
    Some(Release {
        version,
        page: page.into(),
        package,
    })
}

fn ask(home: &Path, installed: &Installed) -> Result<Release, String> {
    let dir = folder(home).map_err(|e| e.to_string())?;
    let file = dir.join("latest.json");
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    fetch_url(&url, &file).map_err(|_| {
        tr!(
            "GitHub non risponde: controlla la connessione.",
            "GitHub does not answer: check the connection."
        )
    })?;
    std::fs::read_to_string(&file)
        .ok()
        .and_then(|json| parse(&json, installed))
        .ok_or_else(|| {
            tr!(
                "La risposta di GitHub non si capisce.",
                "The answer of GitHub makes no sense."
            )
        })
}

/// Where the downloads go, emptied at every start.
fn folder(home: &Path) -> std::io::Result<PathBuf> {
    let dir = home.join(".update");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn auto_file(home: &Path) -> PathBuf {
    home.join(".no-update-check")
}

fn download(home: &Path, package: &Package) -> Result<PathBuf, String> {
    let dir = folder(home).map_err(|e| e.to_string())?;
    let name = package.url.rsplit('/').next().unwrap_or("package");
    let file = dir.join(name);
    fetch_url(&package.url, &file).map_err(|_| {
        tr!(
            "Il download si è interrotto: riprova.",
            "The download stopped: try again."
        )
    })?;
    let got = sha256_hex(&file).map_err(|e| e.to_string())?;
    if got != package.sha256 {
        let _ = std::fs::remove_file(&file);
        return Err(tr!(
            "Il file scaricato non è quello pubblicato: non lo installo.",
            "The downloaded file is not the published one: it is not installed."
        ));
    }
    Ok(file)
}

#[allow(dead_code)]
fn run(cmd: &mut Command) -> Result<(), String> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{name}: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&out.stderr);
    let last = text.lines().rfind(|l| !l.trim().is_empty());
    Err(last.map_or_else(|| format!("{name}: {}", out.status), str::to_string))
}

/// Installs a package. The program is to end soon after, and what it returns
/// to be started then.
fn install(file: &Path, installed: &Installed) -> Result<Option<Command>, String> {
    match installed {
        // These two wait for this program to end by themselves.
        Installed::Setup(dir) => {
            let mut setup = Command::new(file);
            setup.arg("--update").arg(dir);
            Ok(Some(setup))
        }
        Installed::Msi => {
            let mut msi = Command::new("msiexec.exe");
            msi.arg("/i").arg(file).arg("/passive");
            Ok(Some(msi))
        }
        Installed::Deb => {
            run(Command::new("pkexec")
                .args(["apt-get", "install", "-y"])
                .arg(file))?;
            Ok(Some(Command::new("/usr/bin/cardbox-gui")))
        }
        Installed::Rpm => {
            let has = |p: &str| Path::new("/usr/bin").join(p).exists();
            let mut cmd = Command::new("pkexec");
            if has("dnf") {
                cmd.args(["dnf", "install", "-y"]);
            } else if has("zypper") {
                // The package is not signed; its SHA-256 has been checked.
                cmd.args(["zypper", "--non-interactive", "install"]);
                cmd.arg("--allow-unsigned-rpm");
            } else {
                cmd.args(["rpm", "-U"]);
            }
            run(cmd.arg(file))?;
            Ok(Some(Command::new("/usr/bin/cardbox-gui")))
        }
        Installed::AppImage(image) => {
            replace_file(file, image).map_err(|e| format!("{}: {e}", image.display()))?;
            Ok(Some(Command::new(image)))
        }
        Installed::MacApp(app) => {
            replace_app(file, app)?;
            // Once this one has ended, or macOS would bring it to the front.
            let mut open = Command::new("/bin/sh");
            open.args([
                "-c",
                r#"while kill -0 "$1" 2>/dev/null; do sleep 0.2; done; exec open "$2""#,
                "sh",
            ])
            .arg(std::process::id().to_string())
            .arg(app);
            Ok(Some(open))
        }
        Installed::Unknown => Ok(None),
    }
}

/// Puts `new` in the place of `old`, whole or not at all.
fn replace_file(new: &Path, old: &Path) -> std::io::Result<()> {
    let mut name = old.file_name().unwrap_or_default().to_os_string();
    name.push(".new");
    let beside = old.with_file_name(name);
    let done = std::fs::copy(new, &beside).and_then(|_| {
        std::fs::set_permissions(&beside, std::fs::metadata(old)?.permissions())?;
        std::fs::rename(&beside, old)
    });
    if done.is_err() {
        let _ = std::fs::remove_file(&beside);
    }
    done
}

/// Puts the app of a disk image in the place of `app`, which stays if
/// anything goes wrong.
fn replace_app(image: &Path, app: &Path) -> Result<(), String> {
    let place = image.with_extension("mount");
    std::fs::create_dir_all(&place).map_err(|e| e.to_string())?;
    run(Command::new("hdiutil")
        .args(["attach", "-quiet", "-nobrowse", "-readonly", "-mountpoint"])
        .arg(&place)
        .arg(image))?;
    let done = replace_app_with(&place, app);
    let _ = run(Command::new("hdiutil")
        .args(["detach", "-quiet", "-force"])
        .arg(&place));
    done
}

fn replace_app_with(from: &Path, app: &Path) -> Result<(), String> {
    let name = app.file_name().unwrap_or_default();
    // Whoever uses this copy may have given it another name.
    let packed = std::fs::read_dir(from)
        .map_err(|e| e.to_string())?
        .filter_map(|e| Some(e.ok()?.path()))
        .find(|p| p.extension().is_some_and(|e| e == "app"))
        .ok_or("no app in the disk image")?;
    let hidden = |what: &str| {
        let mut n = std::ffi::OsString::from(".");
        n.push(name);
        n.push(what);
        app.with_file_name(n)
    };
    let (new, old) = (hidden(".new"), hidden(".old"));
    let _ = std::fs::remove_dir_all(&new);
    let _ = std::fs::remove_dir_all(&old);
    let copied = run(Command::new("ditto").arg(&packed).arg(&new)).and_then(|()| {
        run(Command::new("codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(&new))
    });
    let text = |e: std::io::Error| format!("{}: {e}", app.display());
    let done = copied.and_then(|()| {
        std::fs::rename(app, &old).map_err(text)?;
        std::fs::rename(&new, app).map_err(|e| {
            let _ = std::fs::rename(&old, app);
            text(e)
        })
    });
    let _ = std::fs::remove_dir_all(if done.is_ok() { &old } else { &new });
    done
}

/// Starts the check and connects the window. `busy` tells whether machines
/// are on: they use the files to be replaced.
pub fn init(ui: &AppWindow, home: PathBuf, busy: impl Fn() -> bool + 'static) {
    let _ = std::fs::remove_dir_all(home.join(".update"));
    let installed = installed();
    let found: Arc<Mutex<Option<Release>>> = Arc::default();
    ui.set_version(VERSION.into());
    let auto = !auto_file(&home).exists();
    ui.set_update_auto(auto);

    let check = {
        let (weak, home, installed, found) =
            (ui.as_weak(), home.clone(), installed.clone(), found.clone());
        move |asked: bool| {
            let (weak, home, installed, found) =
                (weak.clone(), home.clone(), installed.clone(), found.clone());
            std::thread::spawn(move || {
                let r = ask(&home, &installed);
                let (stage, version, direct, message) = match r {
                    Ok(r) if is_newer(&r.version, VERSION) => {
                        let (version, direct) = (r.version.clone(), r.package.is_some());
                        *found.lock().unwrap() = Some(r);
                        (stage::FOUND, version, direct, String::new())
                    }
                    Ok(_) => (stage::NEWEST, String::new(), false, String::new()),
                    // Nobody asked: being offline is not worth a message.
                    Err(e) if !asked => {
                        log::debug!("update: {e}");
                        (stage::IDLE, String::new(), false, String::new())
                    }
                    Err(e) => (stage::FAILED, String::new(), false, e),
                };
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    ui.set_update_version(version.into());
                    ui.set_update_direct(direct);
                    ui.set_update_message(message.into());
                    ui.set_update_stage(stage);
                });
            });
        }
    };
    if auto {
        check(false);
    }

    let weak = ui.as_weak();
    ui.on_check_updates(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_update_message("".into());
            ui.set_update_stage(stage::CHECKING);
            check(true);
        }
    });

    let auto = auto_file(&home);
    ui.on_choose_update_auto(move |on| {
        let file = &auto;
        let _ = if on {
            std::fs::remove_file(file)
        } else {
            std::fs::write(file, "")
        };
    });

    let page = found.clone();
    ui.on_open_release(move || {
        if let Some(r) = page.lock().unwrap().as_ref() {
            open_page(&r.page);
        }
    });

    let weak = ui.as_weak();
    ui.on_install_update(move || {
        let (Some(ui), Some(r)) = (weak.upgrade(), found.lock().unwrap().clone()) else {
            return;
        };
        let Some(package) = r.package else {
            return open_page(&r.page);
        };
        if busy() || in_use(&installed) {
            ui.set_update_message(
                tr!(
                    "Prima spegni o sospendi le macchine accese.",
                    "Power off or suspend the running machines first."
                )
                .into(),
            );
            return;
        }
        ui.set_update_message("".into());
        ui.set_update_progress(0.0);
        ui.set_update_stage(stage::WORKING);
        let (weak, home, installed) = (weak.clone(), home.clone(), installed.clone());
        std::thread::spawn(move || {
            let r = work(&weak, &home, &package, &installed);
            let _ = weak.upgrade_in_event_loop(move |ui| {
                match r.and_then(|next| match next {
                    Some(mut next) => start(&mut next),
                    None => Ok(()),
                }) {
                    Ok(()) => {
                        let _ = slint::quit_event_loop();
                    }
                    Err(e) => {
                        ui.set_update_message(e.into());
                        ui.set_update_stage(stage::FAILED);
                    }
                }
            });
        });
    });
}

fn start(next: &mut Command) -> Result<(), String> {
    next.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(drop)
        .map_err(|e| format!("{}: {e}", next.get_program().to_string_lossy()))
}

fn work(
    weak: &Weak<AppWindow>,
    home: &Path,
    package: &Package,
    installed: &Installed,
) -> Result<Option<Command>, String> {
    let done = Arc::new(AtomicBool::new(false));
    if let (Some(name), true) = (package.url.rsplit('/').next(), package.size > 0) {
        // The file grows as it comes.
        let (file, size) = (home.join(".update").join(name), package.size as f32);
        let (weak, done) = (weak.clone(), done.clone());
        std::thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(200));
                let part = std::fs::metadata(&file).map_or(0.0, |m| m.len() as f32 / size);
                let _ = weak.upgrade_in_event_loop(move |ui| ui.set_update_progress(part));
            }
        });
    }
    let file = download(home, package);
    done.store(true, Ordering::Relaxed);
    install(&file?, installed)
}

fn open_page(url: &str) {
    let mut cmd = if cfg!(windows) {
        // Not through a shell, which would read the address.
        let mut c = Command::new("rundll32.exe");
        c.arg("url.dll,FileProtocolHandler");
        c
    } else if cfg!(target_os = "macos") {
        Command::new("open")
    } else {
        Command::new("xdg-open")
    };
    if let Err(e) = start(cmd.arg(url)) {
        log::warn!("{e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_later_version_is_new() {
        assert!(is_newer("2.0.1", "2.0.0") && is_newer("v2.10.0", "2.9.9"));
        for (a, b) in [("2.0.0", "2.0.0"), ("1.9.9", "2.0.0"), ("3.0-rc1", "2.0.0"), ("", "1.0.0")] {
            assert!(!is_newer(a, b), "{a}");
        }
    }

    fn answer(name: &str, digest: &str, host: &str) -> String {
        format!(
            r#"{{"tag_name": "v9.8.7", "html_url": "https://github.com/{REPO}/releases/tag/v9.8.7",
            "assets": [{{"name": "SHA256.txt", "digest": null, "size": 1, "browser_download_url": "x"}},
            {{"name": "{name}", "size": 42, "digest": {digest},
            "browser_download_url": "https://{host}/{REPO}/releases/download/v9.8.7/{name}"}}]}}"#
        )
    }

    #[test]
    fn the_package_is_the_one_for_this_copy() {
        let me = Installed::MacApp("/Applications/X.app".into());
        let name = package_name(&me, "9.8.7").unwrap();
        let digest = format!("\"sha256:{}\"", "aB".repeat(32));
        let r = parse(&answer(&name, &digest, "github.com"), &me).unwrap();
        assert_eq!(r.version, "9.8.7");
        let p = r.package.unwrap();
        assert_eq!((p.size, p.sha256), (42, "ab".repeat(32)));
        // Without a SHA-256, from elsewhere, or for others: only the page.
        for bad in [
            answer(&name, "null", "github.com"),
            answer(&name, &digest, "example.com"),
            answer("other.zip", &digest, "github.com"),
        ] {
            assert_eq!(parse(&bad, &me).unwrap().package, None);
        }
        let r = parse(&answer(&name, &digest, "github.com"), &Installed::Unknown);
        assert_eq!(r.unwrap().package, None);
        assert_eq!(parse("{}", &me), None);
        assert_eq!(parse("<html>", &me), None);
    }

    #[test]
    fn a_file_is_replaced_whole() {
        let dir = tempfile::tempdir().unwrap();
        let (new, old) = (dir.path().join("new"), dir.path().join("program"));
        std::fs::write(&new, "2").unwrap();
        std::fs::write(&old, "1").unwrap();
        replace_file(&new, &old).unwrap();
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "2");
        assert!(replace_file(&dir.path().join("missing"), &old).is_err());
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "2");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_app_is_replaced_from_a_disk_image() {
        let dir = tempfile::tempdir().unwrap();
        let make = |place: &Path, text: &str| {
            let app = place.join("CardBox.app");
            std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
            std::fs::write(app.join("Contents/MacOS/x"), format!("#!/bin/sh\n#{text}")).unwrap();
            let plist = "<plist><dict><key>CFBundleExecutable</key><string>x</string><key>CFBundleIdentifier</key><string>x.y</string></dict></plist>";
            std::fs::write(app.join("Contents/Info.plist"), plist).unwrap();
            app
        };
        let (from, mine) = (dir.path().join("from"), dir.path().join("mine"));
        let packed = make(&from, "new");
        // A name of its own, as whoever uses it may like.
        let app = mine.join("Mine.app");
        std::fs::rename(make(&mine, "old"), &app).unwrap();
        let text = || std::fs::read_to_string(app.join("Contents/MacOS/x")).unwrap();
        // Not signed: refused, and the old one stays.
        assert!(replace_app_with(&from, &app).is_err());
        assert!(text().ends_with("old"));
        run(Command::new("codesign").args(["--force", "--sign", "-"]).arg(&packed)).unwrap();
        let image = dir.path().join("a.dmg");
        run(Command::new("hdiutil")
            .args(["create", "-quiet", "-fs", "HFS+", "-srcfolder"])
            .arg(&from)
            .arg(&image))
        .unwrap();
        replace_app(&image, &app).unwrap();
        assert!(text().ends_with("new"));
        assert_eq!(std::fs::read_dir(&mine).unwrap().count(), 1);
    }
}
