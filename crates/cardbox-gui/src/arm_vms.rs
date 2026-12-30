//! The ARM64 machines in the manager, on Apple Silicon Macs only.
//!
//! They live in a folder of their own and run in `cardbox-arm`. This
//! `VmManager` takes the place of the one of cardbox-core: it lists both
//! kinds and sends each request to the folder of the machine it names. ARM
//! machines are listed as "Name (ARM)", which no real name can be, so that
//! the two kinds never mix up.

use crate::lang::tr;
use anyhow::{bail, Context, Result};
use cardbox_core::{SnapshotInfo, VmConfig, VmManager as Store};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const SUFFIX: &str = " (ARM)";
/// What `cardbox-arm` keeps next to the definition of a machine.
const ARM_CONFIG: &str = "arm.toml";
/// Files of ARM machines that the clones of cardbox-core do not include.
const ARM_FILES: [&str; 4] = [ARM_CONFIG, "uefi-code.fd", "kernel", "initrd"];

pub struct VmManager {
    x86: Store,
    arm: Store,
}

fn listed(mut cfg: VmConfig) -> VmConfig {
    cfg.name.push_str(SUFFIX);
    cfg
}

impl VmManager {
    pub fn from_env() -> Result<Self> {
        let arm = match std::env::var_os("CARDBOX_ARM_HOME") {
            Some(home) => PathBuf::from(home),
            None => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?)
                .join("CardBox ARM VMs"),
        };
        Ok(VmManager {
            x86: Store::from_env()?,
            arm: Store::new(arm)?,
        })
    }

    /// The folder that has the machine, and its name there.
    fn find<'a>(&self, name: &'a str) -> (&Store, &'a str) {
        match name.strip_suffix(SUFFIX) {
            Some(name) => (&self.arm, name),
            None => (&self.x86, name),
        }
    }

    /// The same for a definition as `list` returned it.
    fn find_config(&self, cfg: &VmConfig) -> (&Store, VmConfig) {
        let (store, name) = self.find(&cfg.name);
        let mut cfg = cfg.clone();
        cfg.name = name.to_string();
        (store, cfg)
    }

    /// The folder of the x86 machines, where new ones go.
    pub fn home(&self) -> &Path {
        self.x86.home()
    }

    pub fn list(&self) -> Result<Vec<VmConfig>> {
        let mut all = self.x86.list()?;
        match self.arm.list() {
            Ok(arm) => all.extend(
                arm.into_iter()
                    .filter(|c| self.arm.vm_dir(&c.name).join(ARM_CONFIG).is_file())
                    .map(listed),
            ),
            // The x86 machines stay usable.
            Err(e) => log::warn!("cannot list the ARM machines: {e}"),
        }
        all.sort_by_key(|c| c.name.to_lowercase());
        Ok(all)
    }

    pub fn create(&self, cfg: VmConfig) -> Result<VmConfig> {
        Ok(self.x86.create(cfg)?)
    }

    pub fn vm_dir(&self, name: &str) -> PathBuf {
        let (store, name) = self.find(name);
        store.vm_dir(name)
    }

    pub fn show_request_path(&self, name: &str) -> PathBuf {
        let (store, name) = self.find(name);
        store.show_request_path(name)
    }

    pub fn resolve_disk(&self, cfg: &VmConfig, path: &Path) -> PathBuf {
        let (store, cfg) = self.find_config(cfg);
        store.resolve_disk(&cfg, path)
    }

    pub fn is_running(&self, name: &str) -> bool {
        let (store, name) = self.find(name);
        store.is_running(name)
    }

    pub fn has_saved_state(&self, name: &str) -> bool {
        let (store, name) = self.find(name);
        store.has_saved_state(name)
    }

    pub fn discard_saved_state(&self, name: &str) -> Result<()> {
        let (store, name) = self.find(name);
        Ok(store.discard_saved_state(name)?)
    }

    pub fn save(&self, cfg: &VmConfig) -> Result<()> {
        let (store, new) = self.find_config(cfg);
        // The devices of an ARM machine depend on it: Windows would not
        // start any more.
        if cfg.name.ends_with(SUFFIX) && store.get(&new.name)?.os_type != new.os_type {
            bail!(tr!(
                "il sistema operativo di una macchina ARM non si può cambiare",
                "the operating system of an ARM machine cannot be changed"
            ));
        }
        Ok(store.save(&new)?)
    }

    pub fn delete(&self, name: &str) -> Result<()> {
        let (store, name) = self.find(name);
        Ok(store.delete(name)?)
    }

    pub fn clone_vm(&self, source: &str, new_name: &str) -> Result<VmConfig> {
        let (store, name) = self.find(source);
        if !source.ends_with(SUFFIX) {
            return Ok(store.clone_vm(name, new_name)?);
        }
        // The name proposed is "Name (ARM) copia".
        let clone = store.clone_vm(name, &new_name.replace(SUFFIX, ""))?;
        let (from, to) = (store.vm_dir(name), store.vm_dir(&clone.name));
        for file in ARM_FILES.iter().filter(|f| from.join(f).is_file()) {
            if let Err(e) = std::fs::copy(from.join(file), to.join(file)) {
                // Nothing in it but what was just copied.
                let _ = store.delete(&clone.name);
                return Err(e).with_context(|| format!("cannot copy {file}"));
            }
        }
        Ok(listed(clone))
    }

    pub fn take_snapshot(&self, vm: &str, name: &str, description: &str) -> Result<SnapshotInfo> {
        let (store, vm) = self.find(vm);
        Ok(store.take_snapshot(vm, name, description)?)
    }

    pub fn restore_snapshot(&self, vm: &str, snapshot: &str) -> Result<VmConfig> {
        let (store, vm) = self.find(vm);
        Ok(store.restore_snapshot(vm, snapshot)?)
    }

    pub fn delete_snapshot(&self, vm: &str, snapshot: &str) -> Result<()> {
        let (store, vm) = self.find(vm);
        Ok(store.delete_snapshot(vm, snapshot)?)
    }

    /// The real name of an ARM machine and the folder of these machines, as
    /// other programs need them; None for an x86 one.
    pub fn arm_place(&self, name: &str) -> Option<(String, PathBuf)> {
        let name = name.strip_suffix(SUFFIX)?;
        Some((name.to_string(), self.arm.home().to_path_buf()))
    }

    /// The program that runs an ARM machine; None for an x86 one. As it has
    /// no window, `window` (cardbox-vm) opens one as soon as it runs.
    pub fn arm_command(&self, name: &str, window: PathBuf) -> Result<Option<Command>> {
        let Some((name, home)) = self.arm_place(name) else {
            return Ok(None);
        };
        let program = window.with_file_name("cardbox-arm");
        if !program.is_file() {
            bail!(
                "{} not found: build it with `cargo build -p cardbox-arm`",
                program.display()
            );
        }
        let screen = self
            .arm
            .vm_dir(&name)
            .join(cardbox_vmm::remote::VIEWER_FILE);
        // Left by a machine that was killed.
        let _ = std::fs::remove_file(&screen);
        let mut cmd = Command::new(program);
        cmd.arg("--home").arg(&home).args(["start", &name]);
        std::thread::spawn(move || {
            let start = Instant::now();
            while !screen.is_file() {
                if start.elapsed() > Duration::from_secs(15) {
                    return; // The console tab says why it does not run.
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            let opened = Command::new(window)
                .arg("--home")
                .arg(home)
                .args(["--attach", &name])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn();
            match opened {
                Ok(mut child) => drop(child.wait()),
                Err(e) => log::warn!("cannot open the window of '{name}': {e}"),
            }
        });
        Ok(Some(cmd))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folder(PathBuf);

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// An x86 and an ARM machine, both called "Same".
    fn machines(test: &str) -> (Folder, VmManager) {
        let dir = std::env::temp_dir().join(format!("cardbox-{test}-{}", std::process::id()));
        let m = VmManager {
            x86: Store::new(dir.join("x86")).unwrap(),
            arm: Store::new(dir.join("arm")).unwrap(),
        };
        m.create(VmConfig::new("Same")).unwrap();
        m.arm.create(VmConfig::new("Same")).unwrap();
        std::fs::write(m.arm.vm_dir("Same").join(ARM_CONFIG), "uefi = true").unwrap();
        (Folder(dir), m)
    }

    fn names(m: &VmManager) -> Vec<String> {
        m.list().unwrap().into_iter().map(|c| c.name).collect()
    }

    #[test]
    fn both_kinds_are_listed_and_kept_apart() {
        let (_dir, m) = machines("list");
        // Not a machine of cardbox-arm.
        m.arm.create(VmConfig::new("Other")).unwrap();
        assert_eq!(names(&m), ["Same", "Same (ARM)"]);

        let mut cfg = m.list().unwrap().remove(1);
        cfg.memory_mb = 777;
        m.save(&cfg).unwrap();
        assert_eq!(m.arm.get("Same").unwrap().memory_mb, 777);
        assert_ne!(m.x86.get("Same").unwrap().memory_mb, 777);
        cfg.os_type.push('x');
        assert!(m.save(&cfg).is_err());

        let _lock = m.arm.lock("Same").unwrap();
        assert!(m.is_running("Same (ARM)"));
        assert!(!m.is_running("Same"));
        assert!(m.delete("Same (ARM)").is_err());
        m.delete("Same").unwrap();
        assert_eq!(names(&m), ["Same (ARM)"]);
    }

    #[test]
    fn a_clone_is_an_arm_machine_too() {
        let (_dir, m) = machines("clone");
        let clone = m.clone_vm("Same (ARM)", "Same (ARM) copia").unwrap();
        assert_eq!(clone.name, "Same copia (ARM)");
        assert_eq!(names(&m), ["Same", "Same (ARM)", "Same copia (ARM)"]);
    }

    #[test]
    fn only_arm_machines_run_in_the_arm_program() {
        let (_dir, m) = machines("start");
        let window = m.home().join("cardbox-vm");
        assert!(m.arm_command("Same", window.clone()).unwrap().is_none());
        assert!(m.arm_command("Same (ARM)", window).is_err());
        assert_eq!(
            m.arm_place("Same (ARM)"),
            Some(("Same".into(), m.arm.home().to_path_buf()))
        );
    }
}
