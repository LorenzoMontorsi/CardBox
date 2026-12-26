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

/// The physical network card carrying the default route: the one to bridge the
/// guest onto for bridged networking.
fn default_phys() -> io::Result<String> {
    let out = Command::new("ip").args(["route", "show", "default"]).output()?;
    // e.g. "default via 192.168.1.254 dev eth0 proto dhcp metric 100"
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut it = line.split_whitespace();
        while let Some(tok) = it.next() {
            if tok == "dev" {
                if let Some(dev) = it.next() {
                    return Ok(dev.to_string());
                }
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "no default-route network card to bridge with",
    ))
}

fn read_ifindex(name: &str) -> io::Result<u32> {
    let s = std::fs::read_to_string(format!("/sys/class/net/{name}/ifindex"))?;
    s.trim()
        .parse()
        .map_err(|_| io::Error::other("could not read the macvtap ifindex"))
}

fn mac_str(m: [u8; 6]) -> String {
    format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        m[0], m[1], m[2], m[3], m[4], m[5]
    )
}

/// The macvtap name a bridged network uses, e.g. `cbxb12` from the network name.
pub fn bridged_name(b: u8) -> String {
    format!("cbxb{b}")
}

/// Ensures a macvtap device named `name` sits on the host's physical card in
/// bridge mode, so the guest is a full member of the real local network with
/// its own MAC and gets its address from the network's DHCP. Returns the
/// device's ifindex (its character device is `/dev/tap<ifindex>`).
///
/// Unlike a classic Linux bridge, a macvtap leaves the host's own address and
/// routes on the physical card untouched, so it is safe and reversible. It is
/// put in promiscuous mode so one uplink serves every guest on the bus.
/// Needs privilege only the first time (a prompt).
pub fn ensure_bridged(name: &str, mac: [u8; 6]) -> io::Result<u32> {
    if let Ok(idx) = read_ifindex(name) {
        log::info!("macvtap '{name}' already present for bridged (ifindex {idx})");
        return Ok(idx);
    }
    let phys = default_phys()?;
    let uid = unsafe { libc::getuid() };
    let mac = mac_str(mac);
    // Wait for udev to make /dev/tap<idx> before handing it to the user.
    let script = format!(
        "set -e\n\
         ip link add link {phys} name {name} address {mac} type macvtap mode bridge\n\
         ip link set {name} promisc on\n\
         ip link set {name} up\n\
         idx=$(cat /sys/class/net/{name}/ifindex)\n\
         for _ in $(seq 1 30); do [ -e /dev/tap$idx ] && break; sleep 0.1; done\n\
         chown {uid} /dev/tap$idx\n\
         chmod 600 /dev/tap$idx\n"
    );
    run_privileged(&script)?;
    let idx = read_ifindex(name)?;
    log::info!("macvtap '{name}' ready for bridged on {phys} (ifindex {idx})");
    Ok(idx)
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

    /// Opens a macvtap device (for bridged networking) by its ifindex: its
    /// character device `/dev/tap<ifindex>` carries Ethernet frames.
    ///
    /// A macvtap fd defaults to carrying a `virtio-net` header before each
    /// frame; `TUNSETIFF` with `IFF_TAP | IFF_NO_PI` (and not `IFF_VNET_HDR`)
    /// turns that off, so what goes in and out is the raw frame the bus wants.
    pub fn open_macvtap(ifindex: u32) -> io::Result<Tap> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(format!("/dev/tap{ifindex}"))?;
        let fd = OwnedFd::from(file);
        let mut req = ifreq("", (libc::IFF_TAP | libc::IFF_NO_PI) as libc::c_short)?;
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
