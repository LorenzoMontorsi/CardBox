//! On-disk registry of virtual machines.
//!
//! ```text
//! <home>/
//!   <name>/
//!     <name>.cbox              machine definition (TOML)
//!     *.cbd / *.img            disks created for the machine
//!     nvram.fd                 UEFI variables (UEFI machines)
//!     tpm.bin                  memory of the TPM (machines with a TPM)
//!     Saved.cbstate            saved machine state (resumed on start)
//!     Snapshots/<uuid>/
//!       machine.cbox           definition at snapshot time; its disks
//!                              are not written any more
//!       slot<N>.disk           copies of the disks (old snapshots only)
//!       nvram.fd               copy of the UEFI variables
//!       tpm.bin                copy of the memory of the TPM
//!       state.cbstate          machine state, for snapshots of a running
//!                              (or saved) machine
//! ```
//! A snapshot copies no disk: the images in use become read-only and the
//! machine goes on with differential images over them. Deleting a snapshot
//! merges the images that only it needed.
//!
//! `<home>` is `$CARDBOX_HOME`, or `CardBox VMs` in the user's home folder.

use crate::config::{DiskAttachment, SnapshotInfo, VmConfig};
use crate::disk::{self, BlockDevice, CbdDisk, DiskFormat, LiveDisks};
use crate::{Error, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

pub const CONFIG_EXT: &str = "cbox";
const SNAPSHOT_DIR: &str = "Snapshots";
const NVRAM: &str = "nvram.fd";
const TPM: &str = "tpm.bin";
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

    /// A file the manager creates to ask the window of a running machine to
    /// come to the front; the window removes it when it does.
    pub fn show_request_path(&self, name: &str) -> PathBuf {
        self.vm_dir(name).join(".show-window")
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
        self.check_disks(cfg)?;
        // Snapshots come and go only through the functions below: `cfg` may
        // date from before one taken in the machine's window.
        let mut cfg = cfg.clone();
        cfg.snapshots = read_config(&path)?.snapshots;
        write_config(&path, &cfg)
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
                if disk::disk_parent(&from)?.is_some() {
                    disk::convert_disk(&from, &dir.join(&file), DiskFormat::Cbd)?;
                } else {
                    fs::copy(&from, dir.join(&file))?;
                }
                disk.path = PathBuf::from(file);
            }
            mirror_file(&self.nvram_path(&src.name), &dir.join(NVRAM))?;
            mirror_file(&self.tpm_path(&src.name), &dir.join(TPM))?;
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

    /// Where the TPM of a machine keeps its keys.
    pub fn tpm_path(&self, name: &str) -> PathBuf {
        self.vm_dir(name).join(TPM)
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

    /// Saves the machine definition and freezes its disks (and copies the
    /// saved state, if the machine has one). The machine must not be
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
        self.finish_snapshot(vm, &info, None)?;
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

    /// Freezes the disks, on which the machine goes on through new
    /// differential images, and records the snapshot. `info.running` says
    /// whether the machine state was written; `live` are the disks of the
    /// running (paused) machine, which switch to the new images.
    pub fn finish_snapshot(
        &self,
        vm: &str,
        info: &SnapshotInfo,
        live: Option<&LiveDisks>,
    ) -> Result<()> {
        let mut cfg = self.get(vm)?;
        let dir = self.snapshot_dir(&cfg, info.id);
        let mut diffs = Vec::new();
        let result = (|| {
            mirror_file(&self.nvram_path(&cfg.name), &dir.join(NVRAM))?;
            mirror_file(&self.tpm_path(&cfg.name), &dir.join(TPM))?;
            let mut frozen = cfg.clone();
            frozen.snapshots.clear();
            write_config(&dir.join(format!("machine.{CONFIG_EXT}")), &frozen)?;
            let bases: Vec<PathBuf> = cfg
                .disks
                .iter()
                .map(|d| self.resolve_disk(&cfg, &d.path))
                .collect();
            let open = self.add_diffs(&mut cfg, &bases, &mut diffs)?;
            cfg.snapshots.push(info.clone());
            write_config(&self.config_path(&cfg.name), &cfg)?;
            Ok(open)
        })();
        match result {
            Ok(open) => {
                for (slot, disk) in open {
                    if let Some((_, l)) = live.and_then(|l| l.iter().find(|l| l.0 == slot)) {
                        l.switch(disk);
                    }
                }
                Ok(())
            }
            Err(e) => {
                for d in diffs {
                    let _ = fs::remove_file(d);
                }
                let _ = fs::remove_dir_all(&dir);
                Err(e)
            }
        }
    }

    /// Gives every disk of `cfg` a new differential image over its base in
    /// `bases`. The files made are added to `created`; returns them open.
    fn add_diffs(
        &self,
        cfg: &mut VmConfig,
        bases: &[PathBuf],
        created: &mut Vec<PathBuf>,
    ) -> Result<Vec<(u8, Box<dyn BlockDevice>)>> {
        let mut open = Vec::new();
        for (d, base) in cfg.disks.iter_mut().zip(bases) {
            let file = PathBuf::from(format!("{}.cbd", unique_stem(&d.path)));
            let path = self.vm_dir(&cfg.name).join(&file);
            let r = disk::create_diff(&path, base);
            if path.exists() {
                created.push(path);
            }
            open.push((d.slot, r?));
            d.path = file;
        }
        Ok(open)
    }

    /// The image of `disk` in a snapshot whose folder is `dir`.
    fn snapshot_disk(&self, dir: &Path, frozen: &VmConfig, disk: &DiskAttachment) -> PathBuf {
        let copy = dir.join(format!("slot{}.disk", disk.slot));
        if copy.is_file() {
            copy
        } else {
            self.resolve_disk(frozen, &disk.path)
        }
    }

    /// The definition stored with a snapshot, under the machine's name.
    fn snapshot_config(&self, dir: &Path, name: &str) -> Result<VmConfig> {
        let mut c = read_config(&dir.join(format!("machine.{CONFIG_EXT}")))?;
        c.name = name.to_string();
        Ok(c)
    }

    /// Returns the machine to the state saved in a snapshot: the changes
    /// made to its disks since then are dropped. The snapshot is kept.
    pub fn restore_snapshot(&self, vm: &str, snapshot: &str) -> Result<VmConfig> {
        let cfg = self.get(vm)?;
        self.ensure_stopped(&cfg.name)?;
        let info = Self::find_snapshot(&cfg, snapshot)?;
        let dir = self.snapshot_dir(&cfg, info.id);
        let mut restored = self.snapshot_config(&dir, &cfg.name)?;
        restored.uuid = cfg.uuid;
        restored.snapshots = cfg.snapshots.clone();
        restored.validate()?;
        let original: Vec<PathBuf> = restored
            .disks
            .iter()
            .map(|d| self.resolve_disk(&restored, &d.path))
            .collect();
        let bases: Vec<PathBuf> = restored
            .disks
            .iter()
            .map(|d| self.snapshot_disk(&dir, &restored, d))
            .collect();
        let mut diffs = Vec::new();
        let result = (|| {
            self.add_diffs(&mut restored, &bases, &mut diffs)?;
            // The machine resumes where the snapshot was taken, or boots.
            mirror_file(&dir.join(SNAPSHOT_STATE), &self.saved_state_path(&cfg.name))?;
            mirror_file(&dir.join(NVRAM), &self.nvram_path(&cfg.name))?;
            mirror_file(&dir.join(TPM), &self.tpm_path(&cfg.name))?;
            write_config(&self.config_path(&cfg.name), &restored)
        })();
        if let Err(e) = result {
            for d in diffs {
                let _ = fs::remove_file(d);
            }
            return Err(e);
        }
        // The images the machine used until now.
        for d in &cfg.disks {
            let old = self.resolve_disk(&cfg, &d.path);
            let r = (|| {
                // Restoring a snapshot made of copies replaces the disk.
                let replaced = original.contains(&old)
                    && !bases.contains(&old)
                    && self.is_inside(&cfg.name, &old)
                    && disk::disk_parent(&old)?.is_none()
                    && self.image_children(&old)?.is_empty()
                    && self.image_users(&cfg.name, &old)?.is_empty();
                if replaced {
                    fs::remove_file(&old)?;
                    return Ok(());
                }
                self.release_image(&cfg.name, old.clone())
            })();
            if let Err(e) = r {
                log::warn!("cannot clean up {}: {e}", old.display());
            }
        }
        self.get(&cfg.name)
    }

    /// Deletes a snapshot, merging the disk images only it needed.
    pub fn delete_snapshot(&self, vm: &str, snapshot: &str) -> Result<()> {
        let mut cfg = self.get(vm)?;
        self.ensure_stopped(&cfg.name)?;
        let info = Self::find_snapshot(&cfg, snapshot)?;
        let dir = self.snapshot_dir(&cfg, info.id);
        let images: Vec<PathBuf> = match self.snapshot_config(&dir, &cfg.name) {
            Ok(frozen) => frozen
                .disks
                .iter()
                .map(|d| self.snapshot_disk(&dir, &frozen, d))
                .collect(),
            Err(e) => {
                log::warn!("snapshot '{}': {e}", info.name);
                Vec::new()
            }
        };
        cfg.snapshots.retain(|s| s.id != info.id);
        write_config(&self.config_path(&cfg.name), &cfg)?;
        for image in images {
            if !image.is_file() {
                continue;
            }
            let image = if image.starts_with(&dir) && !self.image_children(&image)?.is_empty() {
                self.move_out(&cfg.name, &image)?
            } else {
                image
            };
            self.release_image(&cfg.name, image)?;
        }
        if dir.exists() {
            fs::remove_dir_all(dir)?;
        }
        Ok(())
    }

    fn is_inside(&self, name: &str, path: &Path) -> bool {
        match (fs::canonicalize(self.vm_dir(name)), fs::canonicalize(path)) {
            (Ok(dir), Ok(p)) => p.starts_with(dir),
            _ => false,
        }
    }

    /// Moves an image with children from a snapshot folder to the machine
    /// folder.
    fn move_out(&self, name: &str, image: &Path) -> Result<PathBuf> {
        let ext = match disk::detect_format(image)? {
            DiskFormat::Raw => "img",
            DiskFormat::Cbd => "cbd",
        };
        let to = self
            .vm_dir(name)
            .join(format!("{}.{ext}", unique_stem(Path::new("disk"))));
        // Both names exist until every child points to the new one.
        let linked = fs::hard_link(image, &to).is_ok();
        let children = self.image_children(image)?;
        if !linked {
            fs::rename(image, &to)?;
        }
        for c in children {
            CbdDisk::set_parent(&c, &to)?;
        }
        if linked {
            fs::remove_file(image)?;
        }
        Ok(to)
    }

    /// The differential images made directly over `image`, in the folders
    /// of all machines.
    fn image_children(&self, image: &Path) -> Result<Vec<PathBuf>> {
        let Ok(image) = fs::canonicalize(image) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for dir in fs::read_dir(&self.home)? {
            let dir = dir?.path();
            if !dir.is_dir() {
                continue;
            }
            for f in fs::read_dir(dir)? {
                let f = f?.path();
                if f.extension().is_none_or(|e| e != "cbd") {
                    continue;
                }
                if let Ok(Some(p)) = disk::disk_parent(&f) {
                    if fs::canonicalize(p).is_ok_and(|p| p == image) {
                        out.push(f);
                    }
                }
            }
        }
        Ok(out)
    }

    /// The definition files of the machine (its own and its snapshots')
    /// with a disk on `image`.
    fn image_users(&self, name: &str, image: &Path) -> Result<Vec<(PathBuf, VmConfig)>> {
        let image = fs::canonicalize(image)?;
        let current = read_config(&self.config_path(name))?;
        let mut files = vec![self.config_path(name)];
        for s in &current.snapshots {
            files.push(
                self.snapshot_dir(&current, s.id)
                    .join(format!("machine.{CONFIG_EXT}")),
            );
        }
        let mut out = Vec::new();
        for (i, f) in files.into_iter().enumerate() {
            let mut c = read_config(&f)?;
            c.name = name.to_string();
            let dir = f.parent().unwrap_or(Path::new(""));
            let uses = c.disks.iter().any(|d| {
                let p = if i == 0 {
                    self.resolve_disk(&c, &d.path)
                } else {
                    self.snapshot_disk(dir, &c, d)
                };
                fs::canonicalize(p).is_ok_and(|p| p == image)
            });
            if uses {
                out.push((f, c));
            }
        }
        Ok(out)
    }

    /// `image` lost a user: deletes it if nothing needs it any more, or
    /// merges its only child into it.
    fn release_image(&self, name: &str, mut image: PathBuf) -> Result<()> {
        loop {
            if !image.is_file() || !self.image_users(name, &image)?.is_empty() {
                return Ok(());
            }
            let children = self.image_children(&image)?;
            match &children[..] {
                [] => {
                    // Images that are not differential were attached by the
                    // user, who may want them back.
                    let Some(parent) = disk::disk_parent(&image)? else {
                        return Ok(());
                    };
                    if !self.is_inside(name, &image) {
                        return Ok(());
                    }
                    fs::remove_file(&image)?;
                    image = parent;
                }
                [child] if self.is_inside(name, child) => {
                    disk::merge_into_parent(child)?;
                    // Both read the same now: everything can move to `image`.
                    for c in self.image_children(child)? {
                        CbdDisk::set_parent(&c, &image)?;
                    }
                    let gone = fs::canonicalize(child)?;
                    for (file, mut c) in self.image_users(name, child)? {
                        for d in &mut c.disks {
                            let p = if d.path.is_absolute() {
                                d.path.clone()
                            } else {
                                self.vm_dir(name).join(&d.path)
                            };
                            if fs::canonicalize(p).is_ok_and(|p| p == gone) {
                                d.path = match image.strip_prefix(self.vm_dir(name)) {
                                    Ok(rel) => rel.to_path_buf(),
                                    Err(_) => image.clone(),
                                };
                            }
                        }
                        write_config(&file, &c)?;
                    }
                    fs::remove_file(child)?;
                    return Ok(());
                }
                _ => return Ok(()),
            }
        }
    }

    /// Fails if a disk of `cfg` is an image that snapshots depend on:
    /// writing to it would corrupt them.
    pub fn check_disks(&self, cfg: &VmConfig) -> Result<()> {
        for d in &cfg.disks {
            let path = self.resolve_disk(cfg, &d.path);
            if !self.image_children(&path)?.is_empty() {
                return Err(Error::Invalid(format!(
                    "{} cannot be used directly: snapshots depend on it",
                    path.display()
                )));
            }
        }
        Ok(())
    }
}

/// A new file name for an image made from the one at `path`.
fn unique_stem(path: &Path) -> String {
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("disk");
    // Drop the suffix a previous call added.
    let base = match stem.rsplit_once('-') {
        Some((b, x)) if x.len() == 8 && x.bytes().all(|c| c.is_ascii_hexdigit()) => b,
        _ => stem,
    };
    let id = Uuid::new_v4().simple().to_string();
    format!("{base}-{}", &id[..8])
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
    // Following the window is only of the host.
    let display = |c: &VmConfig| crate::DisplayConfig {
        auto_resize: true,
        ..c.display.clone()
    };
    old.memory_mb != new.memory_mb
        || old.cpus != new.cpus
        || old.firmware != new.firmware
        || old.secure_boot != new.secure_boot
        || old.tpm != new.tpm
        || old.storage != new.storage
        || old.disks != new.disks
        || old.has_cd_drive() != new.has_cd_drive()
        || old.guest_agent != new.guest_agent
        || old.shared_folders.is_empty() != new.shared_folders.is_empty()
        || nics(old) != nics(new)
        || display(old) != display(new)
        || old.usb_tablet != new.usb_tablet
        || old.audio != new.audio
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{LiveDisk, create_disk, open_disk};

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
        fs::write(m.tpm_path("test"), b"keys").unwrap();
        m.take_snapshot("test", "clean", "").unwrap();
        fs::write(m.nvram_path("test"), b"changed").unwrap();
        fs::write(m.tpm_path("test"), b"changed").unwrap();
        let mut c = m.get("test").unwrap();
        let now = m.resolve_disk(&c, &c.disks[0].path);
        assert_ne!(now, disk);
        open_disk(&now, false)
            .unwrap()
            .write_sectors(0, &[2; 512])
            .unwrap();
        c.memory_mb = 256;
        m.save(&c).unwrap();

        let r = m.restore_snapshot("test", "clean").unwrap();
        assert_eq!(r.memory_mb, 128);
        assert_eq!(fs::read(m.nvram_path("test")).unwrap(), b"vars");
        assert_eq!(fs::read(m.tpm_path("test")).unwrap(), b"keys");
        assert_eq!(r.snapshots.len(), 1);
        let mut s = [0u8; 512];
        assert!(!now.exists(), "the discarded changes");
        open_disk(&m.resolve_disk(&r, &r.disks[0].path), true)
            .unwrap()
            .read_sectors(0, &mut s)
            .unwrap();
        assert_eq!(s, [1; 512]);

        let cl = m.clone_vm("test", "copy").unwrap();
        assert_ne!(cl.uuid, cfg.uuid);
        assert!(cl.snapshots.is_empty());
        let copy = m.resolve_disk(&cl, &cl.disks[0].path);
        assert!(disk::disk_parent(&copy).unwrap().is_none(), "standalone");
        assert!(m.nvram_path("copy").is_file());
        assert!(m.tpm_path("copy").is_file());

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

    fn first_byte(path: &Path, lba: u64) -> u8 {
        let mut s = [0u8; 512];
        open_disk(path, true)
            .unwrap()
            .read_sectors(lba, &mut s)
            .unwrap();
        s[0]
    }

    fn cbd_files(m: &VmManager, vm: &str) -> usize {
        fs::read_dir(m.vm_dir(vm))
            .unwrap()
            .filter(|f| {
                let p = f.as_ref().unwrap().path();
                p.extension().is_some_and(|e| e == "cbd")
            })
            .count()
    }

    /// Snapshots of a disk outside the machine folder, one of them live.
    #[test]
    fn snapshot_chains_merge() {
        let home = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let m = VmManager::new(home.path()).unwrap();
        let base = other.path().join("mine.img");
        create_disk(&base, 4 << 20, DiskFormat::Raw).unwrap();
        let mut cfg = m.create(VmConfig::new("vm")).unwrap();
        cfg.disks.push(DiskAttachment {
            slot: 0,
            path: base.clone(),
        });
        m.save(&cfg).unwrap();
        let disk = || {
            let c = m.get("vm").unwrap();
            m.resolve_disk(&c, &c.disks[0].path)
        };
        let write = |lba: u64, v: u8| {
            let mut d = open_disk(&disk(), false).unwrap();
            d.write_sectors(lba, &[v; 512]).unwrap();
        };
        write(0, 1);
        m.take_snapshot("vm", "one", "").unwrap();
        write(0, 2);
        // A live snapshot: the machine's handle moves to the new image.
        let mut live = LiveDisk::new(open_disk(&disk(), false).unwrap());
        let (info, _) = m.begin_snapshot("vm", "two", "").unwrap();
        m.finish_snapshot("vm", &info, Some(&vec![(0, live.clone())]))
            .unwrap();
        live.write_sectors(0, &[3; 512]).unwrap();
        drop(live);
        assert_eq!(first_byte(&disk(), 0), 3);
        m.take_snapshot("vm", "three", "").unwrap();
        write(4096, 4);
        assert_eq!(cbd_files(&m, "vm"), 3);

        // The base must not be written behind the snapshots.
        cfg.description = "stale".into();
        assert!(m.save(&cfg).is_err());

        // Deleting the first merges the second one's image into the base.
        m.delete_snapshot("vm", "one").unwrap();
        assert_eq!(cbd_files(&m, "vm"), 2);
        assert_eq!(first_byte(&base, 0), 2);
        assert_eq!((first_byte(&disk(), 0), first_byte(&disk(), 4096)), (3, 4));
        // Restoring branches off; the image of "three" stays.
        m.restore_snapshot("vm", "two").unwrap();
        assert_eq!((first_byte(&disk(), 0), first_byte(&disk(), 4096)), (2, 0));
        write(8, 5);
        m.restore_snapshot("vm", "three").unwrap();
        assert_eq!((first_byte(&disk(), 0), first_byte(&disk(), 8)), (3, 0));
        write(8, 6);
        // Without snapshots the machine is back on its own file.
        m.delete_snapshot("vm", "two").unwrap();
        m.delete_snapshot("vm", "three").unwrap();
        assert_eq!(cbd_files(&m, "vm"), 0);
        assert_eq!(disk(), base);
        assert_eq!((first_byte(&base, 0), first_byte(&base, 8)), (3, 6));
        assert!(m.get("vm").unwrap().snapshots.is_empty());
    }

    /// Snapshots from before differential images hold copies of the disks.
    #[test]
    fn snapshots_with_disk_copies() {
        let home = tempfile::tempdir().unwrap();
        let m = VmManager::new(home.path()).unwrap();
        let mut cfg = m.create(VmConfig::new("vm")).unwrap();
        let file = m.vm_dir("vm").join("d.cbd");
        let mut d = create_disk(&file, 4 << 20, DiskFormat::Cbd).unwrap();
        d.write_sectors(0, &[2; 512]).unwrap();
        drop(d);
        cfg.disks.push(DiskAttachment {
            slot: 0,
            path: "d.cbd".into(),
        });
        m.save(&cfg).unwrap();
        let (info, state) = m.begin_snapshot("vm", "old", "").unwrap();
        let dir = state.parent().unwrap().to_path_buf();
        write_config(&dir.join("machine.cbox"), &cfg).unwrap();
        let mut d = create_disk(&dir.join("slot0.disk"), 4 << 20, DiskFormat::Cbd).unwrap();
        d.write_sectors(0, &[1; 512]).unwrap();
        drop(d);
        cfg.snapshots.push(info);
        write_config(&m.config_path("vm"), &cfg).unwrap();

        let r = m.restore_snapshot("vm", "old").unwrap();
        assert!(!file.exists(), "replaced");
        let now = m.resolve_disk(&r, &r.disks[0].path);
        assert_eq!(first_byte(&now, 0), 1);
        open_disk(&now, false)
            .unwrap()
            .write_sectors(1, &[7; 512])
            .unwrap();
        m.delete_snapshot("vm", "old").unwrap();
        assert!(!dir.exists());
        let c = m.get("vm").unwrap();
        let now = m.resolve_disk(&c, &c.disks[0].path);
        assert_eq!((first_byte(&now, 0), first_byte(&now, 1)), (1, 7));
        assert_eq!(cbd_files(&m, "vm"), 1);
    }
}
