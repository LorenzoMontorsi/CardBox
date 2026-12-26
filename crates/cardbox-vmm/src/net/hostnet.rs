//! Host-only and bridged networking.
//!
//! Both put the machines of one named network on a shared loopback bus, like
//! an [internal network](super::intnet), so they see each other with no
//! central process. What they add is a link to the host:
//!
//! * **host-only** gives the host an isolated address on the segment. Each
//!   machine keeps its own small DHCP server and claims a distinct address
//!   (`192.168.b.0/24`, the octet from the network name), exactly as a
//!   [NAT network](super::natnet) does, but there is no NAT to the outside:
//!   the guest reaches only the host and its peers.
//!
//! * **bridged** joins the host's TAP device to a bridge with the physical
//!   card, so the guest sits on the real local network and gets its address
//!   from the network's own DHCP. This is a Linux and macOS feature: on
//!   Windows a true bridge needs a packet-filter driver we cannot ship, so
//!   bridged is refused there (NAT and host-only cover the Windows cases).
//!
//! The host end is a TAP device: [`tap_windows`](super::tap_windows) on
//! Windows (host-only only), and on Linux (see [`tap_linux`](super::tap_linux))
//! `/dev/net/tun` for host-only or a `macvtap` on the physical card for
//! bridged (macOS, with `feth`, is still to do). One machine per network
//! becomes the *uplink*: it opens the device and bridges it to the bus, so
//! every machine on the bus reaches the host through it. The others are
//! bus-only. Bringing the device up needs administrator rights once, so only
//! the first machine on the network asks.

use super::nat::Deliver;
use super::{BROADCAST_MAC, ETH_IPV4, PROTO_UDP, dhcp, ethernet, parse_ipv4};
use std::io;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, SystemTime};

const HEARTBEAT: Duration = Duration::from_secs(2);
const STALE: Duration = Duration::from_secs(10);
const IP_EXT: &str = "ip";
const LOCK_EXT: &str = "lock";
/// Addresses handed out to guests: `.16` to `.254` (`.1` is the host).
const FIRST_HOST: u8 = 16;
const LAST_HOST: u8 = 254;

/// Which kind of host network this is.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// An isolated segment; the host has an address, no route to the outside.
    HostOnly,
    /// Joined to the physical network through a host bridge.
    Bridged,
}

/// The `192.168.b.0/24` subnet a host-only network name maps to. Deterministic,
/// so every machine on the network agrees without talking to the others.
fn subnet_of(name: &str) -> u8 {
    let mut h: u32 = 2166136261;
    for byte in name.bytes() {
        h ^= byte as u32;
        h = h.wrapping_mul(16777619);
    }
    1 + (h % 254) as u8
}

/// The MAC the host-only DHCP server and host address answer from.
fn host_mac(b: u8) -> [u8; 6] {
    [0x52, 0x55, 0xC0, 0xA8, b, 0x01]
}

/// Joins `network` as `kind` for one adapter. Frames from the guest arrive on
/// `from_guest`; frames from the peers and the host go to `deliver`. Leaves
/// when `from_guest` closes.
pub fn spawn(
    dir: &Path,
    network: &str,
    kind: Kind,
    guest_mac: [u8; 6],
    from_guest: Receiver<Vec<u8>>,
    deliver: Deliver,
) -> io::Result<()> {
    let subdir = dir.join(network);
    std::fs::create_dir_all(&subdir)?;
    let b = subnet_of(network);
    let host_ip = Ipv4Addr::new(192, 168, b, 1);

    // One thread owns the real card and writes frames from every source.
    let (to_guest, guest_rx) = mpsc::channel::<Vec<u8>>();
    std::thread::Builder::new()
        .name("cardbox-hostnet-tx".into())
        .spawn(move || {
            let mut deliver = deliver;
            while let Ok(f) = guest_rx.recv() {
                if !deliver(&f) {
                    break;
                }
            }
        })?;
    let sink = |tx: &mpsc::Sender<Vec<u8>>| -> Deliver {
        let tx = tx.clone();
        Box::new(move |f: &[u8]| tx.send(f.to_vec()).is_ok())
    };

    // The peers share the bus; the guest's non-DHCP frames go onto it.
    let (bus_tx, bus_rx) = mpsc::channel::<Vec<u8>>();
    super::intnet::spawn(dir, network, bus_rx, sink(&to_guest))?;

    // Host-only hands the guest an address of its own; bridged leaves that to
    // the real network.
    let lease = match kind {
        Kind::HostOnly => {
            let (guest_ip, claim) = claim(&subdir, b)?;
            log::info!("host-only '{network}': {guest_ip} on 192.168.{b}.0/24, host {host_ip}");
            Some((
                dhcp::Lease {
                    client: guest_ip,
                    server: host_ip,
                    dns: host_ip,
                    netmask: Ipv4Addr::new(255, 255, 255, 0),
                    seconds: 86400,
                },
                claim,
            ))
        }
        Kind::Bridged => {
            log::info!("bridged '{network}': the guest uses the local network's DHCP");
            None
        }
    };

    // Become the host uplink if no one else is; non-fatal if it fails.
    let uplink = become_uplink(dir, network, &subdir, kind, host_ip, guest_mac);

    let name = network.to_string();
    std::thread::Builder::new()
        .name("cardbox-hostnet".into())
        .spawn(move || {
            let _uplink = uplink; // owns the TAP and the lock until the end
            let _lease_claim = lease.as_ref().map(|(_, c)| c);
            let mut last_beat = std::time::Instant::now();
            loop {
                match from_guest.recv_timeout(Duration::from_millis(200)) {
                    Ok(f) => {
                        // Host-only answers the guest's DHCP itself; everything
                        // else (and all bridged traffic) goes onto the bus.
                        if let Some((lease, _)) = &lease {
                            if let Some(reply) = dhcp_for(&f, lease, b) {
                                if to_guest.send(reply).is_err() {
                                    break;
                                }
                                continue;
                            }
                        }
                        if bus_tx.send(f).is_err() {
                            break;
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                if last_beat.elapsed() >= HEARTBEAT {
                    last_beat = std::time::Instant::now();
                    if let Some((_, claim)) = &lease {
                        claim.refresh();
                    }
                    if let Some(u) = _uplink.as_ref() {
                        u.refresh();
                    }
                }
            }
            log::debug!("host network '{name}': left");
        })?;
    Ok(())
}

/// If `f` is a DHCP request to the server port, the reply frame for it.
fn dhcp_for(f: &[u8], lease: &dhcp::Lease, b: u8) -> Option<Vec<u8>> {
    if f.len() < 14 || u16::from_be_bytes([f[12], f[13]]) != ETH_IPV4 {
        return None;
    }
    let ip = parse_ipv4(&f[14..])?;
    if ip.proto != PROTO_UDP || ip.payload.len() < 8 {
        return None;
    }
    if u16::from_be_bytes([ip.payload[2], ip.payload[3]]) != dhcp::SERVER_PORT {
        return None;
    }
    let len = (u16::from_be_bytes([ip.payload[4], ip.payload[5]]) as usize).clamp(8, ip.payload.len());
    let reply = dhcp::reply(&ip.payload[8..len], lease)?;
    let packet = super::udp(
        lease.server,
        dhcp::SERVER_PORT,
        Ipv4Addr::BROADCAST,
        dhcp::CLIENT_PORT,
        0,
        &reply,
    );
    Some(ethernet(BROADCAST_MAC, host_mac(b), ETH_IPV4, &packet))
}

/// The host uplink: the TAP adapter and the lock that marks this machine as the
/// one that owns it.
struct Uplink {
    lock: PathBuf,
    kind: Kind,
    #[cfg(windows)]
    _tap: std::sync::Arc<super::tap_windows::Tap>,
    #[cfg(target_os = "linux")]
    _tap: std::sync::Arc<super::tap_linux::Tap>,
}

impl Uplink {
    fn refresh(&self) {
        let _ = std::fs::write(&self.lock, std::process::id().to_string());
    }
}

impl Drop for Uplink {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.lock);
        let _ = self.kind;
    }
}

/// Tries to claim the uplink lock and bring the host adapter up. Returns the
/// uplink if this machine won and the adapter came up, otherwise `None` (a
/// peer is the uplink, or the adapter could not be brought up).
fn become_uplink(
    dir: &Path,
    network: &str,
    subdir: &Path,
    kind: Kind,
    host_ip: Ipv4Addr,
    guest_mac: [u8; 6],
) -> Option<Uplink> {
    let lock = subdir.join(format!("uplink.{LOCK_EXT}"));
    if is_stale(&lock) {
        let _ = std::fs::remove_file(&lock);
    }
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)
    {
        Ok(_) => {}
        Err(_) => return None, // a peer is already the uplink
    }
    match bring_up(dir, network, kind, host_ip, guest_mac) {
        Ok(up) => {
            #[cfg(any(windows, target_os = "linux"))]
            {
                Some(Uplink {
                    lock,
                    kind,
                    _tap: up,
                })
            }
            #[cfg(not(any(windows, target_os = "linux")))]
            {
                let _ = up;
                Some(Uplink { lock, kind })
            }
        }
        Err(e) => {
            log::warn!(
                "host network '{network}': running without a host link ({e}); \
                 the machines still see each other"
            );
            let _ = std::fs::remove_file(&lock);
            None
        }
    }
}

#[cfg(windows)]
fn bring_up(
    dir: &Path,
    network: &str,
    kind: Kind,
    host_ip: Ipv4Addr,
    _guest_mac: [u8; 6],
) -> io::Result<std::sync::Arc<super::tap_windows::Tap>> {
    use super::tap_windows::{self, Tap};
    use std::sync::Arc;
    if kind == Kind::Bridged {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "bridged networking is available on Linux and macOS, not on Windows; \
             use NAT or host-only here",
        ));
    }
    let adapter = tap_windows::ensure(host_ip, 24)?;
    let tap = Arc::new(Tap::open(&adapter.guid)?);
    wire_uplink(dir, network, tap.clone())?;
    Ok(tap)
}

#[cfg(target_os = "linux")]
fn bring_up(
    dir: &Path,
    network: &str,
    kind: Kind,
    host_ip: Ipv4Addr,
    guest_mac: [u8; 6],
) -> io::Result<std::sync::Arc<super::tap_linux::Tap>> {
    use super::tap_linux::{self, Tap};
    use std::sync::Arc;
    let tap = match kind {
        Kind::HostOnly => {
            let name = tap_linux::host_only_name(subnet_of(network));
            tap_linux::ensure(&name, host_ip, 24)?;
            Tap::open(&name)?
        }
        Kind::Bridged => {
            let name = tap_linux::bridged_name(subnet_of(network));
            let ifindex = tap_linux::ensure_bridged(&name, guest_mac)?;
            Tap::open_macvtap(ifindex)?
        }
    };
    let tap = Arc::new(tap);
    wire_uplink(dir, network, tap.clone())?;
    Ok(tap)
}

/// Makes the TAP another participant on the bus: frames it reads from the host
/// go onto the bus, frames from the bus are written to it. Shared by the
/// Windows and Linux uplinks.
#[cfg(any(windows, target_os = "linux"))]
fn wire_uplink<T>(dir: &Path, network: &str, tap: std::sync::Arc<T>) -> io::Result<()>
where
    T: TapIo + Send + Sync + 'static,
{
    let (tap_to_bus, tap_rx) = mpsc::channel::<Vec<u8>>();
    let reader = tap.clone();
    std::thread::Builder::new()
        .name("cardbox-uplink-rx".into())
        .spawn(move || {
            let mut buf = vec![0u8; 2048];
            loop {
                match reader.recv(&mut buf) {
                    Ok(n) if n >= 14 => {
                        if tap_to_bus.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        })?;
    let writer = tap;
    super::intnet::spawn(
        dir,
        network,
        tap_rx,
        Box::new(move |f: &[u8]| {
            let _ = writer.send(f);
            true
        }),
    )
}

/// The raw-frame operations an uplink TAP offers, so one wiring helper serves
/// both the Windows and Linux devices.
#[cfg(any(windows, target_os = "linux"))]
trait TapIo {
    fn recv(&self, buf: &mut [u8]) -> io::Result<usize>;
    fn send(&self, frame: &[u8]) -> io::Result<()>;
}

#[cfg(windows)]
impl TapIo for super::tap_windows::Tap {
    fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        super::tap_windows::Tap::recv(self, buf)
    }
    fn send(&self, frame: &[u8]) -> io::Result<()> {
        super::tap_windows::Tap::send(self, frame)
    }
}

#[cfg(target_os = "linux")]
impl TapIo for super::tap_linux::Tap {
    fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        super::tap_linux::Tap::recv(self, buf)
    }
    fn send(&self, frame: &[u8]) -> io::Result<()> {
        super::tap_linux::Tap::send(self, frame)
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn bring_up(
    _dir: &Path,
    network: &str,
    _kind: Kind,
    _host_ip: Ipv4Addr,
    _guest_mac: [u8; 6],
) -> io::Result<()> {
    // macOS (feth) host link is not implemented yet; the machines still see
    // each other over the bus.
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!("a host link for '{network}' is not supported on this OS yet"),
    ))
}

/// A claimed guest address: its file is refreshed while held, removed on drop.
struct Claim {
    file: PathBuf,
}

impl Claim {
    fn refresh(&self) {
        let _ = std::fs::write(&self.file, std::process::id().to_string());
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
    }
}

/// Claims a free guest address on `192.168.b.0/24`.
fn claim(subdir: &Path, b: u8) -> io::Result<(Ipv4Addr, Claim)> {
    for host in FIRST_HOST..=LAST_HOST {
        let file = subdir.join(format!("{host}.{IP_EXT}"));
        if is_stale(&file) {
            let _ = std::fs::remove_file(&file);
        }
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&file)
        {
            Ok(mut f) => {
                use std::io::Write;
                let _ = write!(f, "{}", std::process::id());
                return Ok((Ipv4Addr::new(192, 168, b, host), Claim { file }));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AddrNotAvailable,
        "the host-only network is full",
    ))
}

/// Whether `file` exists but has not been refreshed within [`STALE`].
fn is_stale(file: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(file) else {
        return false;
    };
    meta.modified()
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age > STALE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_map_to_stable_subnets() {
        assert_eq!(subnet_of("lab"), subnet_of("lab"));
        assert!((1..=254).contains(&subnet_of("lab")));
        assert!((1..=254).contains(&subnet_of("")));
    }

    #[test]
    fn host_only_answers_dhcp() {
        let b = subnet_of("lab");
        let lease = dhcp::Lease {
            client: Ipv4Addr::new(192, 168, b, 16),
            server: Ipv4Addr::new(192, 168, b, 1),
            dns: Ipv4Addr::new(192, 168, b, 1),
            netmask: Ipv4Addr::new(255, 255, 255, 0),
            seconds: 86400,
        };
        // A DHCP discover draws an offer; other traffic does not.
        let mut d = vec![0u8; 240];
        d[0] = 1;
        d[1] = 1;
        d[2] = 6;
        d[236..240].copy_from_slice(&[99, 130, 83, 99]);
        d.extend_from_slice(&[53, 1, 1, 255]);
        let discover = super::super::udp(
            Ipv4Addr::UNSPECIFIED,
            dhcp::CLIENT_PORT,
            Ipv4Addr::BROADCAST,
            dhcp::SERVER_PORT,
            1,
            &d,
        );
        let frame = ethernet(BROADCAST_MAC, [2, 0, 0, 0, 0, 1], ETH_IPV4, &discover);
        let reply = dhcp_for(&frame, &lease, b).expect("an offer");
        let ip = parse_ipv4(&reply[14..]).unwrap();
        assert_eq!(&ip.payload[8 + 16..8 + 20], &lease.client.octets());
        // A plain ping is not DHCP.
        let ping = ethernet(
            [2, 0, 0, 0, 0, 9],
            [2, 0, 0, 0, 0, 1],
            ETH_IPV4,
            &super::super::ipv4(
                lease.client,
                Ipv4Addr::new(192, 168, b, 17),
                super::super::PROTO_ICMP,
                1,
                &[8, 0, 0, 0],
            ),
        );
        assert!(dhcp_for(&ping, &lease, b).is_none());
    }

    #[test]
    fn two_machines_get_distinct_addresses() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("lab");
        std::fs::create_dir_all(&sub).unwrap();
        let (ip1, c1) = claim(&sub, 50).unwrap();
        let (ip2, _c2) = claim(&sub, 50).unwrap();
        assert_ne!(ip1, ip2);
        assert_eq!(ip1, Ipv4Addr::new(192, 168, 50, 16));
        assert_eq!(ip2, Ipv4Addr::new(192, 168, 50, 17));
        drop(c1);
        let (ip3, _c3) = claim(&sub, 50).unwrap();
        assert_eq!(ip3, Ipv4Addr::new(192, 168, 50, 16));
    }

    #[test]
    fn only_one_machine_becomes_the_uplink() {
        // Without a real adapter the uplink cannot come up, but the lock must
        // still be taken by exactly one claimant at a time.
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("lab");
        std::fs::create_dir_all(&sub).unwrap();
        let lock = sub.join(format!("uplink.{LOCK_EXT}"));
        assert!(
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock)
                .is_ok()
        );
        // A second attempt to take the same lock fails.
        assert!(
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock)
                .is_err()
        );
    }
}
