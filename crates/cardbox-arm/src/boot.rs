//! What a machine boots: settings that only ARM machines have, kept next to
//! the machine definition in `arm.toml`.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

const FILE: &str = "arm.toml";
const KERNEL: &str = "kernel";
const INITRD: &str = "initrd";
pub const DEFAULT_CMDLINE: &str = "console=ttyAMA0";

/// The kernel and the initrd are copies in the machine folder.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootConfig {
    pub cmdline: String,
    #[serde(default)]
    pub initrd: bool,
}

impl BootConfig {
    /// None if `dir` is not the folder of an ARM machine.
    pub fn load(dir: &Path) -> Result<Option<Self>> {
        let path = dir.join(FILE);
        if !path.is_file() {
            return Ok(None);
        }
        let text = fs::read_to_string(&path)?;
        let config =
            toml::from_str(&text).with_context(|| format!("cannot read {}", path.display()))?;
        Ok(Some(config))
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        let tmp = dir.join("arm.toml.tmp");
        fs::write(&tmp, toml::to_string_pretty(self)?)?;
        fs::rename(tmp, dir.join(FILE))?;
        Ok(())
    }

    /// Copies a kernel into the machine, with its initrd or without any.
    pub fn install(&mut self, dir: &Path, kernel: &Path, initrd: Option<&Path>) -> Result<()> {
        copy(kernel, &dir.join(KERNEL))?;
        if let Some(initrd) = initrd {
            copy(initrd, &dir.join(INITRD))?;
        }
        self.initrd = initrd.is_some();
        Ok(())
    }

    pub fn read_images(&self, dir: &Path) -> Result<(Vec<u8>, Option<Vec<u8>>)> {
        let read = |name: &str| {
            let path = dir.join(name);
            fs::read(&path).with_context(|| format!("cannot read {}", path.display()))
        };
        let initrd = self.initrd.then(|| read(INITRD)).transpose()?;
        Ok((read(KERNEL)?, initrd))
    }
}

fn copy(from: &Path, to: &Path) -> Result<()> {
    fs::copy(from, to).with_context(|| format!("cannot copy {}", from.display()))?;
    Ok(())
}
