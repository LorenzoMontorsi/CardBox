//! What a machine boots: settings that only ARM machines have, kept next to
//! the machine definition in `arm.toml`.

use anyhow::{Context, Result, bail};
use cardbox_vmm::machine_arm::ArmBoot;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

const FILE: &str = "arm.toml";
const KERNEL: &str = "kernel";
const INITRD: &str = "initrd";
const UEFI_CODE: &str = "uefi-code.fd";
/// The name the x86 machines use, so that snapshots and clones include it.
const UEFI_VARS: &str = "nvram.fd";
/// The firmware used by default; see `firmware/README.md`.
static CODE: &[u8] = include_bytes!("../../../firmware/aavmf-code.fd");
static VARS: &[u8] = include_bytes!("../../../firmware/aavmf-vars.fd");
/// The same with Secure Boot, and variables that hold Microsoft's keys.
static SECURE_CODE: &[u8] = include_bytes!("../../../firmware/aavmf-code-secure.fd");
static SECURE_VARS: &[u8] = include_bytes!("../../../firmware/aavmf-vars-secure.fd");
/// Names in Debian's package qemu-efi-aarch64.
const FIRMWARE_CODE: [&str; 2] = ["AAVMF_CODE.no-secboot.fd", "AAVMF_CODE.fd"];
const FIRMWARE_VARS: &str = "AAVMF_VARS.fd";
pub const DEFAULT_CMDLINE: &str = "console=ttyAMA0";

/// The kernel, the initrd and the firmware are copies in the machine folder.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootConfig {
    /// Boots through UEFI firmware; the other settings are for a kernel.
    #[serde(default)]
    pub uefi: bool,
    #[serde(default)]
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

    /// Gives the machine new variables and a copy of the firmware: the one in
    /// this program, with Secure Boot if `secure`, or the one in the folder
    /// `from`.
    pub fn install_uefi(&mut self, dir: &Path, from: Option<&Path>, secure: bool) -> Result<()> {
        let (code, vars) = match from {
            Some(from) => read_firmware(from)?,
            None if secure => (SECURE_CODE.to_vec(), SECURE_VARS.to_vec()),
            None => (CODE.to_vec(), VARS.to_vec()),
        };
        fs::write(dir.join(UEFI_CODE), code)?;
        fs::write(dir.join(UEFI_VARS), vars)?;
        self.uefi = true;
        Ok(())
    }

    /// UEFI firmware tries the disks in the given order.
    pub fn load_images(&self, dir: &Path, order: Vec<usize>) -> Result<ArmBoot> {
        if self.uefi {
            return Ok(ArmBoot::Uefi {
                code: read(&dir.join(UEFI_CODE))?,
                vars: dir.join(UEFI_VARS),
                order,
            });
        }
        let initrd = self.initrd.then(|| read(&dir.join(INITRD))).transpose()?;
        Ok(ArmBoot::Linux {
            kernel: read(&dir.join(KERNEL))?,
            initrd,
            cmdline: self.cmdline.clone(),
        })
    }
}

/// The images in a folder, without the padding that brings them to 64 MiB.
fn read_firmware(from: &Path) -> Result<(Vec<u8>, Vec<u8>)> {
    let code = FIRMWARE_CODE
        .iter()
        .map(|name| from.join(name))
        .find(|path| path.is_file())
        .with_context(|| format!("no {} in {}", FIRMWARE_CODE[1], from.display()))?;
    let mut code = read(&code)?;
    // The first page only jumps to the volume after it.
    volume_size(code.get(4096..).unwrap_or_default()).context("this is not ARM UEFI firmware")?;
    let used = code.iter().rposition(|&b| b != 0).map_or(0, |n| n + 1);
    code.truncate(used.next_multiple_of(64 << 10).min(code.len()));

    let mut vars = read(&from.join(FIRMWARE_VARS))?;
    let size = volume_size(&vars).context("this is not a store of UEFI variables")?;
    vars.truncate(size);
    Ok((code, vars))
}

/// The size in the header of an edk2 firmware volume.
fn volume_size(image: &[u8]) -> Result<usize> {
    if image.get(40..44) != Some(b"_FVH") {
        bail!("no firmware volume");
    }
    let size = u64::from_le_bytes(image[32..40].try_into()?) as usize;
    if size > image.len() {
        bail!("the firmware volume is truncated");
    }
    Ok(size)
}

fn read(path: &Path) -> Result<Vec<u8>> {
    fs::read(path).with_context(|| format!("cannot read {}", path.display()))
}

fn copy(from: &Path, to: &Path) -> Result<()> {
    fs::copy(from, to).with_context(|| format!("cannot copy {}", from.display()))?;
    Ok(())
}
