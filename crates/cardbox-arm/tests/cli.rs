//! The commands that need no hypervisor.
#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use std::path::Path;
use std::process::{Command, Output};

fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cardbox-arm"))
        .arg("--home")
        .arg(home)
        .args(args)
        .output()
        .unwrap()
}

fn ok(home: &Path, args: &[&str]) -> String {
    let out = run(home, args);
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn fails(home: &Path, args: &[&str], message: &str) {
    let out = run(home, args);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && err.contains(message),
        "{args:?}: {err}"
    );
}

#[test]
fn life_of_a_machine() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("vms");
    let file = |name: &str| {
        let path = tmp.path().join(name);
        std::fs::write(&path, name).unwrap();
        path.to_str().unwrap().to_owned()
    };
    let (kernel, initrd, iso) = (file("Image"), file("initrd.gz"), file("cd.iso"));

    let create = [
        "create",
        "Deb",
        "--kernel",
        &kernel,
        "--initrd",
        &initrd,
        "--disk-size",
        "16",
    ];
    ok(&home, &create);
    let dir = home.join("Deb");
    assert_eq!(std::fs::read(dir.join("kernel")).unwrap(), b"Image");
    assert!(dir.join("initrd").is_file() && dir.join("disk0.cbd").is_file());
    let list = ok(&home, &["list"]);
    assert!(list.contains("Deb") && list.contains("off"), "{list}");
    fails(&home, &create, "already exists");

    ok(&home, &["boot", "Deb", "--cmdline", "root=/dev/vda2"]);
    let arm = || std::fs::read_to_string(dir.join("arm.toml")).unwrap();
    assert!(arm().contains("root=/dev/vda2") && arm().contains("initrd = true"));
    ok(&home, &["boot", "Deb", "--kernel", &kernel]);
    assert!(arm().contains("root=/dev/vda2") && arm().contains("initrd = false"));

    let definition = || std::fs::read_to_string(dir.join("Deb.cbox")).unwrap();
    ok(&home, &["cdrom", "Deb", &iso]);
    assert!(definition().contains("cd.iso"));
    ok(&home, &["cdrom", "Deb", "--eject"]);
    assert!(!definition().contains("cd.iso"));

    fails(&home, &["stop", "Deb"], "not running");
    fails(&home, &["start", "Deb"], "not an ARM64 Linux Image");
    ok(&home, &["delete", "Deb"]);
    assert!(!dir.exists());
}

#[test]
fn a_failed_creation_leaves_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    fails(
        tmp.path(),
        &["create", "X", "--kernel", "/nonexistent"],
        "cannot copy",
    );
    assert!(!tmp.path().join("X").exists());
}
