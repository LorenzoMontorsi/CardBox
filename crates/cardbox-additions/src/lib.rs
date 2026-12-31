//! The Guest Additions CD: signed virtio drivers and the clipboard agent
//! for Windows, from the `guest-additions` folder of the repository.

mod iso;

use std::path::{Path, PathBuf};

include!(concat!(env!("OUT_DIR"), "/files.rs"));

/// The image of the CD, as ISO 9660 with Joliet names.
pub fn image() -> Vec<u8> {
    iso::build("CARDBOX_ADD", FILES)
}

/// Writes the CD in the folder `home` of the machines, unless it is there
/// already, and returns its path. Each version has its own name: another
/// one may be in the drive of a running machine.
pub fn write_image(home: &Path) -> std::io::Result<PathBuf> {
    let image = image();
    // FNV-1a.
    let hash = image.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
        (h ^ b as u64).wrapping_mul(0x100_0000_01b3)
    });
    let dir = home.join(".additions");
    let name = format!(
        "CardBox-Guest-Additions-{}-{:08x}.iso",
        env!("CARGO_PKG_VERSION"),
        hash as u32
    );
    let path = dir.join(name);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() == image.len() as u64) {
        return Ok(path);
    }
    std::fs::create_dir_all(&dir)?;
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, &image)?;
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

/// Whether `path` is a CD made by [`write_image`].
pub fn is_additions(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("CardBox-Guest-Additions-"))
}

/// SHA-256 of the Guest Additions CD published for this version on GitHub.
/// Update it whenever the `guest-additions/` folder changes and a new CD is
/// uploaded to the release. Only the download fallback checks it; a normal
/// build uses its own embedded image and never looks here.
pub const EXPECTED_SHA256: &str =
    "0e80fc01e80dc6b8d21008f34f2eee10dece6230ca016cd128dfeabb46245724";

/// The version of the additions, i.e. of this crate.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Where the CD for this version is published, for the download fallback.
pub fn download_url() -> String {
    format!(
        "https://github.com/LorenzoMontorsi/CardBox/releases/download/\
         v{v}/CardBox-Guest-Additions-{v}.iso",
        v = version()
    )
}

/// Whether the embedded image really holds the additions. A proper build
/// always does (the build script needs the folder); this guards against a
/// build that somehow shipped without them.
fn image_is_complete() -> bool {
    let has = |n: &str| FILES.iter().any(|f| f.0 == n && !f.1.is_empty());
    let total: usize = FILES.iter().map(|f| f.1.len()).sum();
    total > (1 << 20) && has("Setup.exe") && has("Setup-Linux")
}

/// The CD for the machines. Normally the embedded image, written with
/// [`write_image`]. Only if this build somehow has no additions does it fall
/// back to the CD published for this version on GitHub, downloading it and
/// refusing it unless its SHA-256 matches [`EXPECTED_SHA256`].
pub fn obtain_image(home: &Path) -> std::io::Result<PathBuf> {
    if image_is_complete() {
        return write_image(home);
    }
    download_image(home)
}

fn download_image(home: &Path) -> std::io::Result<PathBuf> {
    let dir = home.join(".additions");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("CardBox-Guest-Additions-{}.iso", version()));
    // Reuse a good copy from a past download.
    if path.is_file() && sha256_hex(&path)? == EXPECTED_SHA256 {
        return Ok(path);
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    fetch_url(&download_url(), &tmp)?;
    let got = sha256_hex(&tmp)?;
    if got != EXPECTED_SHA256 {
        let _ = std::fs::remove_file(&tmp);
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Guest Additions scaricate non valide: SHA-256 {got}, atteso {EXPECTED_SHA256}"),
        ));
    }
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

/// SHA-256 of a file, as lowercase hex.
pub fn sha256_hex(path: &Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 1 << 16];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let mut hex = String::with_capacity(64);
    for byte in hasher.finalize() {
        use std::fmt::Write;
        write!(hex, "{byte:02x}").unwrap();
    }
    Ok(hex)
}

/// Downloads `url` to `dest` with whatever the host offers: curl (Windows 10+,
/// most Linux, macOS), then PowerShell on Windows or wget elsewhere.
pub fn fetch_url(url: &str, dest: &Path) -> std::io::Result<()> {
    use std::process::{Command, Stdio};

    let ran = |mut cmd: Command| -> bool {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let ok = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        ok && std::fs::metadata(dest).is_ok_and(|m| m.len() > 0)
    };

    let mut curl = Command::new("curl");
    curl.args(["-fsSL", "--proto", "=https", "--proto-redir", "=https"])
        .args(["--tlsv1.2", "--connect-timeout", "20", "-o"])
        .arg(dest)
        .arg(url);
    if ran(curl) {
        return Ok(());
    }

    #[cfg(windows)]
    {
        // The URL and path go through the environment, never into the script
        // text, so nothing in them can be read as a command.
        let script = "$ProgressPreference='SilentlyContinue'; \
             [Net.ServicePointManager]::SecurityProtocol=[Net.SecurityProtocolType]::Tls12; \
             Invoke-WebRequest -UseBasicParsing -Uri $env:CB_ADD_URL -OutFile $env:CB_ADD_OUT";
        let mut ps = Command::new("powershell");
        ps.args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("CB_ADD_URL", url)
            .env("CB_ADD_OUT", dest);
        if ran(ps) {
            return Ok(());
        }
    }
    #[cfg(not(windows))]
    {
        let mut wget = Command::new("wget");
        wget.args(["-q", "-O"]).arg(dest).arg(url);
        if ran(wget) {
            return Ok(());
        }
    }

    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "nessun downloader disponibile (curl, wget o PowerShell)",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cd_has_what_the_installers_need() {
        let find = |name: &str| FILES.iter().find(|f| f.0 == name).expect(name).1;
        assert!(find("Setup.exe").starts_with(b"MZ"));
        assert!(find("Setup-Linux").starts_with(b"\x7fELF"));
        find("windows/winfsp-2.2.26323.msi");
        find("licenze/winfsp-GPL-3.txt");
        assert!(!find("linux/installa.sh").contains(&b'\r'));
        // The 64-bit agent is the newer nefarius build (file transfer);
        // 32-bit keeps the older one (clipboard only).
        find("windows/spice-vdagent-x64-0.13.0.msi");
        find("windows/spice-vdagent-x86-0.10.0.msi");
        // Windows 7 to 8.1: a script, because Setup.exe does not start on 7,
        // and the agent that does without the Universal CRT.
        let script = find("Installa.cmd");
        assert!(script.windows(2).filter(|w| w == b"\r\n").count() > 100);
        find("windows/before-10/spice-vdagent-x64-0.10.0.msi");
        find("windows/redhat-virtio-2018.cer");
        for system in ["w10-x86", "w10-amd64", "w11-amd64"] {
            for driver in [
                "NetKVM/netkvm",
                "viostor/viostor",
                "vioserial/vioser",
                "viogpudo/viogpudo",
                "viofs/viofs",
            ] {
                for part in ["inf", "cat", "sys"] {
                    find(&format!("windows/{system}/{driver}.{part}"));
                }
            }
        }
        // The GPL asks for the source next to the program.
        find("licenze/spice-vdagent-GPL-2.txt");
        find("licenze/vdagent-win-0.10.0.tar.xz");
        find("licenze/vdagent-win-0.13.0.tar.xz");
        find("licenze/virtio-win.txt");
    }

    /// Setup.exe is built by hand (scripts/build-additions-setup.sh): one
    /// older than its source looks for packages that are no longer here, as
    /// in 0.1.0, which could not install anything on 64-bit Windows.
    #[test]
    fn the_setup_knows_the_packages_of_the_cd() {
        let setup = FILES.iter().find(|f| f.0 == "Setup.exe").unwrap().1;
        let knows = |text: &str| setup.windows(text.len()).any(|w| w == text.as_bytes());
        for (name, _) in FILES.iter().filter(|f| f.0.ends_with(".msi")) {
            let version = name.trim_end_matches(".msi").rsplit('-').next().unwrap();
            assert!(knows(version), "Setup.exe is older than {name}: build it again");
        }
        assert!(knows("CardBoxClock.cs"));
        assert!(FILES.iter().any(|f| f.0 == "windows/CardBoxClock.cs"));
        assert!(FILES.iter().any(|f| f.0 == "linux/cardbox-clock"));
        for folder in ["w7-x86", "w8-amd64", "w8.1-x86", "w10-amd64", "w11-amd64"] {
            assert!(knows(folder), "{folder}");
        }
    }

    #[test]
    fn written_once() {
        let home = tempfile::tempdir().unwrap();
        let path = write_image(home.path()).unwrap();
        assert!(is_additions(&path));
        let first = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(write_image(home.path()).unwrap(), path);
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), first);
    }

    #[test]
    fn embedded_is_complete_and_download_is_wired() {
        // A normal build has the additions, so obtain_image stays on the
        // embedded path and never downloads.
        assert!(image_is_complete());
        assert_eq!(EXPECTED_SHA256.len(), 64);
        assert!(EXPECTED_SHA256.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(download_url().ends_with("/v2.1.0/CardBox-Guest-Additions-2.1.0.iso"));
        assert!(download_url().starts_with("https://github.com/"));
    }
}
