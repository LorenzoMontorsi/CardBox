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

    #[test]
    fn written_once() {
        let home = tempfile::tempdir().unwrap();
        let path = write_image(home.path()).unwrap();
        assert!(is_additions(&path));
        let first = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(write_image(home.path()).unwrap(), path);
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), first);
    }
}
