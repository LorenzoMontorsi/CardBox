//! On-disk registry of virtual machines.
//!
//! ```text
//! <home>/
//!   <name>/
//!     <name>.cbox              machine definition (TOML)
//!     *.cbd / *.img            disks created for the machine
//!     nvram.fd                 UEFI variables (UEFI machines)
//!     Saved.cbstate            saved machine state (resumed on start)
//!     Snapshots/<uuid>/
//!       machine.cbox           definition at snapshot time
//!       slot<N>.disk           copy of each attached disk
//!       nvram.fd               copy of the UEFI variables
//!       state.cbstate          machine state, for snapshots of a running
//!                              (or saved) machine
//! ```
//! `<home>` is `$CARDBOX_HOME`, or `CardBox VMs` in the user's home folder.

use crate::config::{SnapshotInfo, VmConfig};
use crate::{Error, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

pub const CONFIG_EXT: &str = "cbox";
const SNAPSHOT_DIR: &str = "Snapshots";
const NVRAM: &str = "nvram.fd";
const SAVED_STATE: &str = "Saved.cbstate";
const SNAPSHOT_STATE: &str = "state.cbstate";

/// Makes `to` a copy of `from`, or removes it if `from` does not exist.
fn mirror_file(from: &Path, to: &Path) -> Result<()> {
    if from.is_file() {
        fs::copy(from, to)?;
    } else if to.is_file() {
        fs::remove_file(to)?;
    }
    Ok(())
}

pub struct VmManager {
    home: PathBuf,
}

const LOCK_FILE: &str = ".running.lock";

/// Held while a machine runs. The OS releases the lock if the process
/// dies, so a crash never leaves a machine stuck as "running".
pub struct VmLock {
    _file: fs::File,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn validate_name(name: &str) -> Result<()> {
    let ok = !name.trim().is_empty()
        && name.len() <= 64
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ' '))
        && !name.starts_with(' ')
        && !name.ends_with(' ')
        && !name.ends_with('.');
    if ok {
        Ok(())
    } else {
        Err(Error::InvalidName(name.to_string()))
    }
}

fn read_config(path: &Path) -> Result<VmConfig> {
    let text = fs::read_to_string(path)?;
    let parse_err = |source| Error::ConfigParse {
        path: path.to_path_buf(),
        source,
    };
    let table: toml::Table = toml::from_str(&text).map_err(parse_err)?;
    let cfg: VmConfig = toml::from_str(&text).map_err(parse_err)?;
    // Definitions from before network settings get a random MAC address by
    // default: store it now, so that it stays the same from run to run.
    if !table.contains_key("network") {
        if let Err(e) = write_config(path, &cfg) {
            log::warn!("cannot update {}: {e}", path.display());
        }
    }
    Ok(cfg)
}

fn write_config(path: &Path, cfg: &VmConfig) -> Result<()> {
    let text = toml::to_string_pretty(cfg)?;
    // Write then rename so a crash never leaves a half-written definition.
    let tmp = path.with_extension("cbox.tmp");
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

impl VmManager {
    pub fn new(home: impl Into<PathBuf>) -> Result<Self> {
        let home = home.into();
        fs::create_dir_all(&home)?;
        Ok(VmManager { home })
    }

    /// Uses `$CARDBOX_HOME`, or `~/CardBox VMs`.
    pub fn from_env() -> Result<Self> {
        if let Some(h) = std::env::var_os("CARDBOX_HOME") {
            return Self::new(PathBuf::from(h));
        }
        let user = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
            .ok_or_else(|| {
                Error::Invalid("cannot find the home folder; set CARDBOX_HOME".into())
            })?;
        Self::new(user.join("CardBox VMs"))
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn vm_dir(&self, name: &str) -> PathBuf {
        self.home.join(name)
    }

    pub fn config_path(&self, name: &str) -> PathBuf {
        self.vm_dir(name).join(format!("{name}.{CONFIG_EXT}"))
    }

    /// Resolves a disk path stored in a config (relative paths are relative
    /// to the machine folder).
    pub fn resolve_disk(&self, cfg: &VmConfig, path: &Path) -> PathBuf {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.vm_dir(&cfg.name).join(path)
        }
    }

    pub fn create(&self, cfg: VmConfig) -> Result<VmConfig> {
        validate_name(&cfg.name)?;
        cfg.validate()?;
        let dir = self.vm_dir(&cfg.name);
        if dir.exists() {
            return Err(Error::VmExists(cfg.name));
        }
        if self.list()?.iter().any(|v| v.uuid == cfg.uuid) {
            return Err(Error::Invalid(format!(
                "UUID {} already registered",
                cfg.uuid
            )));
        }
        fs::create_dir_all(&dir)?;
        write_config(&self.config_path(&cfg.name), &cfg)?;
        Ok(cfg)
    }

    pub fn list(&self) -> Result<Vec<VmConfig>> {
        let mut out = Vec::new();
        for entry in fs::read_dir(&self.home)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = self.config_path(&name);
            if path.is_file() {
                out.push(read_config(&path)?);
            }
        }
        out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        Ok(out)
    }

    /// Finds a machine by name or UUID.
    pub fn get(&self, name_or_uuid: &str) -> Result<VmConfig> {
        if validate_name(name_or_uuid).is_ok() {
            let path = self.config_path(name_or_uuid);
            if path.is_file() {
                return read_config(&path);
            }
        }
        if let Ok(id) = Uuid::parse_str(name_or_uuid) {
            if let Some(cfg) = self.list()?.into_iter().find(|c| c.uuid == id) {
                return Ok(cfg);
            }
        }
        Err(Error::VmNotFound(name_or_uuid.to_string()))
    }

    /// Writes a changed definition. While the machine has a saved state
    /// its hardware cannot change (the state would no longer fit it).
    pub fn save(&self, cfg: &VmConfig) -> Result<()> {
        cfg.validate()?;
        let path = self.config_path(&cfg.name);
        if !path.is_file() {
            return Err(Error::VmNotFound(cfg.name.clone()));
        }
        if self.has_saved_state(&cfg.name) && hardware_changed(&read_config(&path)?, cfg) {
            return Err(Error::Invalid(format!(
                "'{}' has a saved state: discard it before changing the hardware",
                cfg.name
            )));
        }
        write_config(&path, cfg)
    }

    /// Marks the machine as running; fails if it already is.
    pub fn lock(&self, name: &str) -> Result<VmLock> {
        let path = self.vm_dir(name).join(LOCK_FILE);
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(VmLock { _file: file }),
            Err(fs::TryLockError::WouldBlock) => Err(Error::Invalid(format!(
                "virtual machine '{name}' is already running"
            ))),
            Err(fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }

    pub fn is_running(&self, name: &str) -> bool {
        let path = self.vm_dir(name).join(LOCK_FILE);
        match fs::OpenOptions::new().write(true).open(path) {
            Ok(f) => matches!(f.try_lock(), Err(fs::TryLockError::WouldBlock)),
            Err(_) => false,
        }
    }

    fn ensure_stopped(&self, name: &str) -> Result<()> {
        if self.is_running(name) {
            Err(Error::Invalid(format!(
                "virtual machine '{name}' is running; power it off first"
            )))
        } else {
            Ok(())
        }
    }

    /// Deletes the machine folder, including disks stored inside it.
    /// Disks attached from elsewhere are left alone.
    pub fn delete(&self, name_or_uuid: &str) -> Result<()> {
        let cfg = self.get(name_or_uuid)?;
        self.ensure_stopped(&cfg.name)?;
        fs::remove_dir_all(self.vm_dir(&cfg.name))?;
        Ok(())
    }

    /// Full clone: new UUID, copies of all attached disks, no snapshots.
    pub fn clone_vm(&self, source: &str, new_name: &str) -> Result<VmConfig> {
        validate_name(new_name)?;
        let src = self.get(source)?;
        self.ensure_stopped(&src.name)?;
        let dir = self.vm_dir(new_name);
        if dir.exists() {
            return Err(Error::VmExists(new_name.to_string()));
        }
        fs::create_dir_all(&dir)?;
        let result = (|| {
            let mut cfg = src.clone();
            cfg.uuid = Uuid::new_v4();
            cfg.name = new_name.to_string();
            cfg.snapshots.clear();
            cfg.regenerate_macs();
            for disk in &mut cfg.disks {
                let from = self.resolve_disk(&src, &disk.path);
                let file = from
                    .file_name()
                    .map(|f| f.to_owned())
                    .unwrap_or_else(|| format!("disk{}", disk.slot).into());
                fs::copy(&from, dir.join(&file))?;
                disk.path = PathBuf::from(file);
            }
            mirror_file(&self.nvram_path(&src.name), &dir.join(NVRAM))?;
            write_config(&self.config_path(new_name), &cfg)?;
            Ok(cfg)
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(&dir);
        }
        result
    }

    fn snapshot_dir(&self, cfg: &VmConfig, id: Uuid) -> PathBuf {
        self.vm_dir(&cfg.name)
            .join(SNAPSHOT_DIR)
            .join(id.to_string())
    }

    fn find_snapshot(cfg: &VmConfig, name_or_id: &str) -> Result<SnapshotInfo> {
        cfg.snapshots
            .iter()
            .find(|s| s.name == name_or_id || s.id.to_string() == name_or_id)
            .cloned()
            .ok_or_else(|| Error::SnapshotNotFound(name_or_id.to_string()))
    }

    /// Where the UEFI variables of a machine are kept.
    pub fn nvram_path(&self, name: &str) -> PathBuf {
        self.vm_dir(name).join(NVRAM)
    }

    /// Where the state of a saved machine is kept until it resumes.
    pub fn saved_state_path(&self, name: &str) -> PathBuf {
        self.vm_dir(name).join(SAVED_STATE)
    }

    /// Whether the machine was saved and resumes where it was.
    pub fn has_saved_state(&self, name: &str) -> bool {
        self.saved_state_path(name).is_file()
    }

    /// Forgets the saved state: the machine boots from scratch next time.
    pub fn discard_saved_state(&self, name: &str) -> Result<()> {
        self.ensure_stopped(name)?;
        match fs::remove_file(self.saved_state_path(name)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// Saves the machine definition and a copy of every attached disk (and
    /// the saved state, if the machine has one). The machine must not be
    /// running: see [`begin_snapshot`](Self::begin_snapshot) for that.
    pub fn take_snapshot(&self, vm: &str, name: &str, description: &str) -> Result<SnapshotInfo> {
        let cfg = self.get(vm)?;
        self.ensure_stopped(&cfg.name)?;
        let saved = self.saved_state_path(&cfg.name);
        let (mut info, state) = self.begin_snapshot(vm, name, description)?;
        if saved.is_file() {
            if let Err(e) = fs::copy(&saved, &state) {
                self.abandon_snapshot(vm, &info);
                return Err(e.into());
            }
            info.running = true;
        }
        self.finish_snapshot(vm, &info)?;
        Ok(info)
    }

    /// First step of a snapshot of a running machine, in the process that
    /// runs it: returns the snapshot and where to write the machine state.
    /// Then, with the machine paused and its disks written out,
    /// [`finish_snapshot`](Self::finish_snapshot) (or
    /// [`abandon_snapshot`](Self::abandon_snapshot) on failure).
    pub fn begin_snapshot(
        &self,
        vm: &str,
        name: &str,
        description: &str,
    ) -> Result<(SnapshotInfo, PathBuf)> {
        let cfg = self.get(vm)?;
        if name.trim().is_empty() {
            return Err(Error::Invalid("snapshot name cannot be empty".into()));
        }
        if cfg.snapshots.iter().any(|s| s.name == name) {
            return Err(Error::Invalid(format!("snapshot '{name}' already exists")));
        }
        let info = SnapshotInfo {
            id: Uuid::new_v4(),
            name: name.to_string(),
            description: description.to_string(),
            created: now(),
            running: false,
        };
        let dir = self.snapshot_dir(&cfg, info.id);
        fs::create_dir_all(&dir)?;
        Ok((info, dir.join(SNAPSHOT_STATE)))
    }

    /// Drops a snapshot started with [`begin_snapshot`](Self::begin_snapshot).
    pub fn abandon_snapshot(&self, vm: &str, info: &SnapshotInfo) {
        if let Ok(cfg) = self.get(vm) {
            let _ = fs::remove_dir_all(self.snapshot_dir(&cfg, info.id));
        }
    }

    /// Copies the disks and records the snapshot. `info.running` says
    /// whether the machine state was written.
    pub fn finish_snapshot(&self, vm: &str, info: &SnapshotInfo) -> Result<()> {
        let mut cfg = self.get(vm)?;
        let dir = self.snapshot_dir(&cfg, info.id);
        let result = (|| {
            for disk in &cfg.disks {
                fs::copy(
                    self.resolve_disk(&cfg, &disk.path),
                    dir.join(format!("slot{}.disk", disk.slot)),
                )?;
            }
            mirror_file(&self.nvram_path(&cfg.name), &dir.join(NVRAM))?;
            let mut frozen = cfg.clone();
            frozen.snapshots.clear();
            write_config(&dir.join(format!("machine.{CONFIG_EXT}")), &frozen)
        })();
        if let Err(e) = result {
            let _ = fs::remove_dir_all(&dir);
            return Err(e);
        }
        cfg.snapshots.push(info.clone());
        self.save(&cfg)?;
        Ok(())
    }

    /// Returns the machine to the state saved in a snapshot. Current disk
    /// contents are overwritten. The snapshot itself is kept.
    pub fn restore_snapshot(&self, vm: &str, snapshot: &str) -> Result<VmConfig> {
        let cfg = self.get(vm)?;
        self.ensure_stopped(&cfg.name)?;
        let info = Self::find_snapshot(&cfg, snapshot)?;
        let dir = self.snapshot_dir(&cfg, info.id);
        let mut restored = read_config(&dir.join(format!("machine.{CONFIG_EXT}")))?;
        for disk in &restored.disks {
            fs::copy(
                dir.join(format!("slot{}.disk", disk.slot)),
                self.resolve_disk(&restored, &disk.path),
            )?;
        }
        // The machine resumes where the snapshot was taken, or boots.
        mirror_file(&dir.join(SNAPSHOT_STATE), &self.saved_state_path(&cfg.name))?;
        mirror_file(&dir.join(NVRAM), &self.nvram_path(&cfg.name))?;
        restored.name = cfg.name.clone();
        restored.uuid = cfg.uuid;
        restored.snapshots = cfg.snapshots;
        restored.validate()?;
        write_config(&self.config_path(&cfg.name), &restored)?;
        Ok(restored)
    }

    pub fn delete_snapshot(&self, vm: &str, snapshot: &str) -> Result<()> {
        let mut cfg = self.get(vm)?;
        let info = Self::find_snapshot(&cfg, snapshot)?;
        cfg.snapshots.retain(|s| s.id != info.id);
        self.save(&cfg)?;
        let dir = self.snapshot_dir(&cfg, info.id);
        if dir.exists() {
            fs::remove_dir_all(dir)?;
        }
        Ok(())
    }
}

/// Whether `new` differs from `old` in what a saved machine state
/// depends on: memory, processors, firmware, devices and disks. The
/// description, network attachments, serial port, boot order and the CD
/// image (but not the drive) may change.
fn hardware_changed(old: &VmConfig, new: &VmConfig) -> bool {
    let nics = |c: &VmConfig| -> Vec<_> {
        c.network
            .iter()
            .map(|n| (n.enabled, n.model, n.mac.clone()))
            .collect()
    };
    old.memory_mb != new.memory_mb
        || old.cpus != new.cpus
        || old.firmware != new.firmware
        || old.storage != new.storage
        || old.disks != new.disks
        || old.cdrom.is_some() != new.cdrom.is_some()
        || nics(old) != nics(new)
        || old.display != new.display
        || old.usb_tablet != new.usb_tablet
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DiskAttachment;
    use crate::disk::{DiskFormat, create_disk, open_disk};

    #[test]
    fn old_definitions_keep_their_mac() {
        let home = tempfile::tempdir().unwrap();
        let m = VmManager::new(home.path()).unwrap();
        let cfg = m.create(VmConfig::new("Old")).unwrap();
        // Strip the network section, as in definitions from older versions.
        let path = m.config_path("Old");
        let text = fs::read_to_string(&path).unwrap();
        let mut table: toml::Table = toml::from_str(&text).unwrap();
        table.remove("network");
        fs::write(&path, toml::to_string(&table).unwrap()).unwrap();
        let a = m.get("Old").unwrap().network[0].mac.clone();
        let b = m.get("Old").unwrap().network[0].mac.clone();
        assert_eq!(a, b);
        assert_eq!(cfg.name, "Old");
    }

    #[test]
    fn names() {
        assert!(validate_name("Ubuntu 24.04").is_ok());
        for bad in ["", "..", "a/b", "a\\b", " x", "x.", "con:"] {
            assert!(validate_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn lifecycle() {
        let home = tempfile::tempdir().unwrap();
        let m = VmManager::new(home.path()).unwrap();
        let mut cfg = m.create(VmConfig::new("test")).unwrap();
        assert!(matches!(
            m.create(VmConfig::new("test")),
            Err(Error::VmExists(_))
        ));
        assert_eq!(m.get(&cfg.uuid.to_string()).unwrap().name, "test");

        let disk = m.vm_dir("test").join("test.cbd");
        create_disk(&disk, 4 << 20, DiskFormat::Cbd)
            .unwrap()
            .write_sectors(0, &[1; 512])
            .unwrap();
        cfg.disks.push(DiskAttachment {
            slot: 0,
            path: "test.cbd".into(),
        });
        cfg.memory_mb = 128;
        m.save(&cfg).unwrap();

        fs::write(m.nvram_path("test"), b"vars").unwrap();
        m.take_snapshot("test", "clean", "").unwrap();
        fs::write(m.nvram_path("test"), b"changed").unwrap();
        open_disk(&disk, false)
            .unwrap()
            .write_sectors(0, &[2; 512])
            .unwrap();
        let mut c = m.get("test").unwrap();
        c.memory_mb = 256;
        m.save(&c).unwrap();

        let r = m.restore_snapshot("test", "clean").unwrap();
        assert_eq!(r.memory_mb, 128);
        assert_eq!(fs::read(m.nvram_path("test")).unwrap(), b"vars");
        assert_eq!(r.snapshots.len(), 1);
        let mut s = [0u8; 512];
        open_disk(&disk, true)
            .unwrap()
            .read_sectors(0, &mut s)
            .unwrap();
        assert_eq!(s, [1; 512]);

        let cl = m.clone_vm("test", "copy").unwrap();
        assert_ne!(cl.uuid, cfg.uuid);
        assert!(cl.snapshots.is_empty());
        assert!(m.vm_dir("copy").join("test.cbd").is_file());
        assert!(m.nvram_path("copy").is_file());

        {
            let _l = m.lock("test").unwrap();
            assert!(m.is_running("test"));
            assert!(m.lock("test").is_err());
            assert!(m.delete("test").is_err());
        }
        assert!(!m.is_running("test"));

        // A saved machine: snapshots keep its state, restoring brings it
        // back, restoring a powered-off snapshot drops it.
        fs::write(m.saved_state_path("test"), b"state").unwrap();
        let live = m.take_snapshot("test", "saved", "").unwrap();
        assert!(live.running);
        let mut more = m.get("test").unwrap();
        more.memory_mb *= 2;
        assert!(m.save(&more).is_err());
        more.memory_mb /= 2;
        more.description = "notes".into();
        m.save(&more).unwrap();
        m.discard_saved_state("test").unwrap();
        assert!(!m.has_saved_state("test"));
        m.restore_snapshot("test", "saved").unwrap();
        assert_eq!(fs::read(m.saved_state_path("test")).unwrap(), b"state");
        m.restore_snapshot("test", "clean").unwrap();
        assert!(!m.has_saved_state("test"));
        m.delete_snapshot("test", "saved").unwrap();
        m.delete_snapshot("test", "clean").unwrap();
        assert!(m.get("test").unwrap().snapshots.is_empty());
        assert_eq!(m.list().unwrap().len(), 2);
        m.delete("test").unwrap();
        assert!(matches!(m.get("test"), Err(Error::VmNotFound(_))));
    }
}
