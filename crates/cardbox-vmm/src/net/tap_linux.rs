//! The host's TAP device on Linux, for host-only networking (bridged follows).
//!
//! Linux has a TAP device built in: `/dev/net/tun` opened with `IFF_TAP` gives
//! a virtual Ethernet card whose frames CardBox reads and writes directly. The
//! device is created *persistent* and owned by the current user, so creating
//! and addressing it needs privilege only once; after that CardBox attaches to
//! it and moves frames as an ordinary user. Nothing here is a driver of ours:
//! the TAP device and `ip` are part of Linux.

#![cfg(target_os = "linux")]

use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, OwnedFd};
use std::process::Command;

/// `TUNSETIFF`: `_IOW('T', 202, int)` — attaches an fd to a TAP/TUN device.
const TUNSETIFF: libc::c_ulong = 0x4004_54ca;

/// A `struct ifreq` as the TAP ioctls use it: the device name and the flags.
/// `ifreq` is 40 bytes; only the name and the leading flags short matter here.
#[repr(C)]
struct IfReq {
    name: [libc::c_char; 16],
    flags: libc::c_short,
    _pad: [u8; 22],
}

fn ifreq(name: &str, flags: libc::c_short) -> io::Result<IfReq> {
    let bytes = name.as_bytes();
    if bytes.len() >= 16 {
        return Err(io::Error::other("the TAP interface name is too long"));
    }
    let mut r = IfReq {
        name: [0; 16],
        flags,
        _pad: [0; 22],
    };
    for (slot, b) in r.name.iter_mut().zip(bytes) {
        *slot = *b as libc::c_char;
    }
    Ok(r)
}

/// The interface name a host-only subnet uses, e.g. `cbx199` for `192.168.199.*`.
pub fn host_only_name(b: u8) -> String {
    format!("cbx{b}")
}

/// Whether running without `root` (so the privileged setup is needed when a
/// thing is not already in place).
fn not_root() -> bool {
    unsafe { libc::geteuid() != 0 }
}

/// Whether a desktop session is present, so a graphical `pkexec` prompt makes
/// sense rather than a terminal `sudo`.
fn has_desktop() -> bool {
    std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some()
}

fn on_path(prog: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|p| p.join(prog).is_file())
    })
}

/// Runs `script` with the rights to configure the network. When already `root`
/// it runs it directly; on a desktop it asks through `pkexec` (one prompt);
/// otherwise it uses `sudo`.
fn run_privileged(script: &str) -> io::Result<()> {
    let mut cmd = if !not_root() {
        let mut c = Command::new("sh");
        c.args(["-c", script]);
        c
    } else if has_desktop() && on_path("pkexec") {
        let mut c = Command::new("pkexec");
        c.args(["sh", "-c", script]);
        c
    } else {
        let mut c = Command::new("sudo");
        c.args(["sh", "-c", script]);
        c
    };
    let status = cmd.status()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "the privileged network setup failed (exit {:?}); run CardBox with the \
             rights to configure the network, or install polkit (pkexec)",
            status.code()
        )));
    }
    Ok(())
}

/// Whether interface `name` already carries address `ip` (a plain-user check,
/// so the privileged setup can be skipped when it is already done).
fn has_addr(name: &str, ip: Ipv4Addr) -> bool {
    let Ok(out) = Command::new("ip")
        .args(["-o", "-4", "addr", "show", "dev", name])
        .output()
    else {
        return false;
    };
    String::from_utf8_lossy(&out.stdout).contains(&format!("inet {ip}/"))
}

/// Ensures a persistent host-only TAP named `name` exists, owned by this user,
/// and carries `ip/prefix`. Needs privilege only the first time (a prompt);
/// when it is already set up this is a plain-user no-op.
pub fn ensure(name: &str, ip: Ipv4Addr, prefix: u8) -> io::Result<()> {
    if has_addr(name, ip) {
        log::info!("TAP '{name}' already set for host-only ({ip})");
        return Ok(());
    }
    let uid = unsafe { libc::getuid() };
    // `|| true` on the add: harmless if the device already exists.
    let script = format!(
        "set -e\n\
         ip tuntap add dev {name} mode tap user {uid} 2>/dev/null || true\n\
         ip addr flush dev {name}\n\
         ip addr add {ip}/{prefix} dev {name}\n\
         ip link set {name} up\n"
    );
    run_privileged(&script)?;
    log::info!("TAP '{name}' ready for host-only ({ip}/{prefix})");
    Ok(())
}

/// An open TAP device: raw Ethernet frames go in and out of it. The file
/// descriptor closes itself on drop; when the device is persistent it stays.
pub struct Tap {
    fd: OwnedFd,
}

impl Tap {
    /// Attaches to the existing persistent TAP named `name`. Allowed without
    /// privilege when the device is owned by this user.
    pub fn open(name: &str) -> io::Result<Tap> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/net/tun")?;
        let fd = OwnedFd::from(file);
        let mut req = ifreq(name, (libc::IFF_TAP | libc::IFF_NO_PI) as libc::c_short)?;
        let rc = unsafe { libc::ioctl(fd.as_raw_fd(), TUNSETIFF, &mut req as *mut IfReq) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Tap { fd })
    }

    /// Reads one frame from the host into `buf`, blocking until one arrives.
    pub fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        let n = unsafe {
            libc::read(
                self.fd.as_raw_fd(),
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
            )
        };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    }

    /// Writes one frame to the host.
    pub fn send(&self, frame: &[u8]) -> io::Result<()> {
        let n = unsafe {
            libc::write(
                self.fd.as_raw_fd(),
                frame.as_ptr() as *const libc::c_void,
                frame.len(),
            )
        };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_fit_and_match_subnet() {
        assert_eq!(host_only_name(199), "cbx199");
        assert!(host_only_name(255).len() < 16);
        // ifreq rejects an over-long name and accepts a normal one.
        assert!(ifreq("cbx199", 0).is_ok());
        assert!(ifreq("this-name-is-way-too-long", 0).is_err());
    }
}
