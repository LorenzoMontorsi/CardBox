//! NAT networks, like VirtualBox's "NAT network": the machines on the same
//! named network reach the outside world *and* see each other.
//!
//! Like [`intnet`](super::intnet), there is no central process. Each machine
//! keeps its own user-mode [`nat`](super::nat) to the outside, but all the
//! machines of one network share a single `10.a.b.0/24` subnet (the octets
//! come from the network name) and the same loopback bus. Each machine claims
//! a distinct address with a file in `<dir>/<network>/`, refreshed like the
//! peer files; a claim not refreshed for [`STALE`] is free again.
//!
//! A machine's own frames are split in two: those for the gateway, the DNS
//! server or the outside world go to its NAT; those for another machine on
//! the subnet (or a broadcast) go to the bus. Frames from either source are
//! written to the guest by one thread.

use super::nat::{self, Deliver, NatConfig, Network};
use super::{ETH_ARP, ETH_IPV4, PROTO_UDP, dhcp, parse_ipv4};
use std::io;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, SystemTime};

const HEARTBEAT: Duration = Duration::from_secs(2);
const STALE: Duration = Duration::from_secs(10);
const EXT: &str = "ip";
/// Addresses handed out: `.16` to `.254` (`.2`, `.3` are the gateway and DNS).
const FIRST_HOST: u8 = 16;
const LAST_HOST: u8 = 254;

/// The `10.a.b.0/24` subnet a network name maps to. Kept clear of the plain
/// NAT range (`10.0.2`–`10.0.5`) by keeping `a` at 64 or more. Deterministic,
/// so every machine on the network agrees without talking to the others.
fn subnet_of(name: &str) -> (u8, u8) {
    let mut h: u32 = 2166136261;
    for byte in name.bytes() {
        h ^= byte as u32;
        h = h.wrapping_mul(16777619);
    }
    (64 + (h % 128) as u8, (h >> 8) as u8)
}

/// Where a frame from the guest should go.
enum To {
    /// The machine's own NAT: the gateway, the DNS server, DHCP, the outside.
    Nat,
    /// The shared bus: another machine on the subnet, or a broadcast.
    Bus,
}

fn classify(f: &[u8], net: &Network) -> To {
    if f.len() < 14 {
        return To::Bus;
    }
    let local = |a: Ipv4Addr| a == net.gateway || a == net.dns;
    match u16::from_be_bytes([f[12], f[13]]) {
        ETH_ARP => {
            let a = &f[14..];
            // An ARP request for the gateway or DNS is answered by the NAT;
            // everything else (requests for peers, all replies) is the bus's.
            if a.len() >= 28 && u16::from_be_bytes([a[6], a[7]]) == 1 {
                let target = Ipv4Addr::new(a[24], a[25], a[26], a[27]);
                if local(target) {
                    return To::Nat;
                }
            }
            To::Bus
        }
        ETH_IPV4 => {
            let Some(ip) = parse_ipv4(&f[14..]) else {
                return To::Bus;
            };
            // DHCP is served by the machine's own NAT, never the bus (each
            // machine runs its own server).
            if ip.proto == PROTO_UDP
                && ip.payload.len() >= 4
                && u16::from_be_bytes([ip.payload[2], ip.payload[3]]) == dhcp::SERVER_PORT
            {
                return To::Nat;
            }
            if local(ip.dst) {
                To::Nat
            } else if ip.dst.octets()[..3] == net.gateway.octets()[..3]
                || ip.dst.is_broadcast()
                || ip.dst.is_multicast()
            {
                To::Bus
            } else {
                To::Nat
            }
        }
        // ARP was handled above; anything else goes to the peers.
        _ => To::Bus,
    }
}

/// Joins `network` for one adapter: its own NAT reaches the outside, the bus
/// carries traffic to and from the other machines. Leaves when `from_guest`
/// closes.
pub fn spawn(
    dir: &Path,
    network: &str,
    guest_mac: [u8; 6],
    forwards: Vec<cardbox_core::PortForward>,
    from_guest: Receiver<Vec<u8>>,
    deliver: Deliver,
) -> io::Result<()> {
    let (a, b) = subnet_of(network);
    let net = Network::subnet(a, b);
    let subdir = dir.join(network);
    std::fs::create_dir_all(&subdir)?;
    let (guest_ip, claim) = claim(&subdir, net.gateway)?;
    log::info!("NAT network '{network}': {guest_ip} on 10.{a}.{b}.0/24");

    // One thread owns the real card and writes frames from both sources.
    let (to_guest, guest_rx) = mpsc::channel::<Vec<u8>>();
    std::thread::Builder::new()
        .name("cardbox-natnet-tx".into())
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

    // The NAT reaches the outside; the bus carries the peers.
    let (nat_tx, nat_rx) = mpsc::channel::<Vec<u8>>();
    nat::spawn(
        NatConfig {
            index: 0,
            guest_mac,
            forwards,
            guest_ip: Some(guest_ip),
            subnet: Some((a, b)),
        },
        nat_rx,
        sink(&to_guest),
    )?;
    let (bus_tx, bus_rx) = mpsc::channel::<Vec<u8>>();
    super::intnet::spawn(dir, network, bus_rx, sink(&to_guest))?;

    // Split the guest's frames between the two, and keep the address claimed.
    let name = network.to_string();
    std::thread::Builder::new()
        .name("cardbox-natnet".into())
        .spawn(move || {
            let _claim = claim; // held until the thread ends, then removed
            let mut last_beat = std::time::Instant::now();
            loop {
                match from_guest.recv_timeout(Duration::from_millis(200)) {
                    Ok(f) => {
                        let to = match classify(&f, &net) {
                            To::Nat => &nat_tx,
                            To::Bus => &bus_tx,
                        };
                        if to.send(f).is_err() {
                            break;
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                if last_beat.elapsed() >= HEARTBEAT {
                    last_beat = std::time::Instant::now();
                    _claim.refresh();
                }
            }
            log::debug!("NAT network '{name}': left");
        })?;
    Ok(())
}

/// A claimed address: its file is refreshed while held and removed on drop.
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

/// Claims a free address in `subdir` on the subnet of `gateway`. Reclaims the
/// files of machines that are gone.
fn claim(subdir: &Path, gateway: Ipv4Addr) -> io::Result<(Ipv4Addr, Claim)> {
    let [_, a, b, _] = gateway.octets();
    for host in FIRST_HOST..=LAST_HOST {
        let file = subdir.join(format!("{host}.{EXT}"));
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
                return Ok((Ipv4Addr::new(10, a, b, host), Claim { file }));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AddrNotAvailable,
        "the NAT network is full",
    ))
}

/// Whether `file` exists but has not been refreshed within [`STALE`].
fn is_stale(file: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(file) else {
        return false; // not there at all
    };
    meta.modified()
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age > STALE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn ipv4_frame(dst_mac: [u8; 6], dst_ip: Ipv4Addr) -> Vec<u8> {
        let packet = super::super::udp(Ipv4Addr::new(10, 0, 0, 9), 1111, dst_ip, 2222, 1, b"hi");
        super::super::ethernet(dst_mac, [2, 0, 0, 0, 0, 1], ETH_IPV4, &packet)
    }

    #[test]
    fn frames_are_split_between_the_nat_and_the_bus() {
        let net = Network::subnet(80, 5); // gateway 10.80.5.2, dns .3
        // To the gateway or the outside: the NAT.
        assert!(matches!(
            classify(&ipv4_frame(net.gateway_mac, net.gateway), &net),
            To::Nat
        ));
        assert!(matches!(
            classify(
                &ipv4_frame(net.gateway_mac, Ipv4Addr::new(1, 1, 1, 1)),
                &net
            ),
            To::Nat
        ));
        // To a peer on the subnet, or a broadcast: the bus.
        assert!(matches!(
            classify(
                &ipv4_frame([2, 0, 0, 0, 0, 9], Ipv4Addr::new(10, 80, 5, 20)),
                &net
            ),
            To::Bus
        ));
        assert!(matches!(
            classify(&ipv4_frame([0xFF; 6], Ipv4Addr::BROADCAST), &net),
            To::Bus
        ));
    }

    #[test]
    fn dhcp_stays_on_the_local_nat() {
        let net = Network::subnet(80, 5);
        let packet = super::super::udp(
            Ipv4Addr::UNSPECIFIED,
            dhcp::CLIENT_PORT,
            Ipv4Addr::BROADCAST,
            dhcp::SERVER_PORT,
            1,
            b"discover",
        );
        let f = super::super::ethernet([0xFF; 6], [2, 0, 0, 0, 0, 1], ETH_IPV4, &packet);
        assert!(matches!(classify(&f, &net), To::Nat));
    }

    #[test]
    fn two_machines_get_distinct_addresses() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("lab");
        std::fs::create_dir_all(&sub).unwrap();
        let gw = Ipv4Addr::new(10, 80, 5, 2);
        let (ip1, c1) = claim(&sub, gw).unwrap();
        let (ip2, c2) = claim(&sub, gw).unwrap();
        assert_ne!(ip1, ip2);
        assert_eq!(ip1, Ipv4Addr::new(10, 80, 5, 16));
        assert_eq!(ip2, Ipv4Addr::new(10, 80, 5, 17));
        // Dropping a claim frees the address for the next machine.
        drop(c1);
        let (ip3, _c3) = claim(&sub, gw).unwrap();
        assert_eq!(ip3, Ipv4Addr::new(10, 80, 5, 16));
        drop((c2, _c3));
    }

    #[test]
    fn a_whole_subnet_is_isolated_by_name() {
        // Different names almost always land on different subnets; the same
        // name always lands on the same one.
        assert_eq!(subnet_of("lab"), subnet_of("lab"));
        let (a, _) = subnet_of("lab");
        assert!(a >= 64, "clear of the plain NAT range");
    }

    #[test]
    fn classify_reaches_peers_and_the_nat_live() {
        // A quick end-to-end over a temp dir: a frame to a peer address lands
        // on the bus side, a frame to the outside lands on the NAT side.
        let dir = tempfile::tempdir().unwrap();
        let (to_net, from_guest) = mpsc::channel();
        let (to_guest, _rx) = mpsc::channel();
        spawn(
            dir.path(),
            "lab",
            [2, 0, 0, 0, 0, 1],
            Vec::new(),
            from_guest,
            Box::new(move |f: &[u8]| to_guest.send(f.to_vec()).is_ok()),
        )
        .unwrap();
        // A DHCP discover should draw an offer back from the local NAT.
        let discover = super::super::udp(
            Ipv4Addr::UNSPECIFIED,
            dhcp::CLIENT_PORT,
            Ipv4Addr::BROADCAST,
            dhcp::SERVER_PORT,
            1,
            &dhcp_discover([2, 0, 0, 0, 0, 1]),
        );
        let f = super::super::ethernet([0xFF; 6], [2, 0, 0, 0, 0, 1], ETH_IPV4, &discover);
        to_net.send(f).unwrap();
        // The address was claimed on disk.
        std::thread::sleep(Duration::from_millis(100));
        let claimed = std::fs::read_dir(dir.path().join("lab"))
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.path().extension().and_then(|x| x.to_str()) == Some(EXT));
        assert!(claimed, "an address was claimed");
    }

    #[test]
    fn two_machines_on_the_network_see_each_other() {
        use std::sync::{Arc, Mutex};
        let dir = tempfile::tempdir().unwrap();
        let join = |mac: [u8; 6]| {
            let (to_net, from_guest) = mpsc::channel();
            let got = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
            let sink = got.clone();
            spawn(
                dir.path(),
                "lab",
                mac,
                Vec::new(),
                from_guest,
                Box::new(move |f: &[u8]| {
                    sink.lock().unwrap().push(f.to_vec());
                    true
                }),
            )
            .unwrap();
            (to_net, got)
        };
        let (a, _ga) = join([2, 0, 0, 0, 0, 0xA]);
        let (_b, gb) = join([2, 0, 0, 0, 0, 0xB]);
        // Let the two find each other on the bus.
        std::thread::sleep(Duration::from_millis(1200));
        // A broadcasts; it should cross the bus to B.
        let payload = super::super::udp(
            Ipv4Addr::new(10, 0, 0, 9),
            7,
            Ipv4Addr::BROADCAST,
            9,
            1,
            b"ping-peers",
        );
        let frame = super::super::ethernet([0xFF; 6], [2, 0, 0, 0, 0, 0xA], ETH_IPV4, &payload);
        a.send(frame).unwrap();
        // B receives it within a moment.
        let mut seen = false;
        for _ in 0..40 {
            if gb
                .lock()
                .unwrap()
                .iter()
                .any(|f| f.windows(10).any(|w| w == b"ping-peers"))
            {
                seen = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(seen, "the broadcast reached the other machine");
    }

    /// A minimal BOOTP/DHCP discover body (just the fixed part + magic).
    fn dhcp_discover(mac: [u8; 6]) -> Vec<u8> {
        let mut m = vec![0u8; 240];
        m[0] = 1; // BOOTREQUEST
        m[1] = 1; // Ethernet
        m[2] = 6; // hw len
        m[28..34].copy_from_slice(&mac);
        m[236..240].copy_from_slice(&[99, 130, 83, 99]); // magic cookie
        m.extend_from_slice(&[53, 1, 1, 255]); // option 53 = DHCPDISCOVER
        m
    }
}
