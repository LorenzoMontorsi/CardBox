//! Linux-only smoke test for the host TAP devices.
//!
//! * `tap_linux_smoke` (or `... hostonly`): creates the host-only TAP, opens it,
//!   and prints the first Ethernet frame the host puts on the segment (for
//!   example the ARP from `ping 192.168.231.2`).
//! * `tap_linux_smoke bridged <gateway-ip>`: creates a macvtap on the physical
//!   card, broadcasts an ARP request for the gateway, and prints the frames it
//!   reads back — an ARP reply from the gateway proves two-way LAN traffic.
//!
//! Needs the rights to create the device: in WSL run it as root (`wsl -u root`),
//! which has no passwordless sudo.

#[cfg(target_os = "linux")]
fn main() {
    let mode = std::env::args().nth(1).unwrap_or_else(|| "hostonly".into());
    if mode == "bridged" {
        bridged();
    } else {
        host_only();
    }
}

#[cfg(target_os = "linux")]
fn host_only() {
    use cardbox_vmm::net::tap_linux::{self, Tap};
    let name = "cbxsmoke";
    let ip: std::net::Ipv4Addr = "192.168.231.1".parse().unwrap();
    tap_linux::ensure(name, ip, 24).expect("create and address the TAP");
    let tap = Tap::open(name).expect("attach to the TAP");
    eprintln!("tap '{name}' up with {ip}/24; waiting for one frame (ping 192.168.231.2)...");
    let mut buf = vec![0u8; 2048];
    let n = tap.recv(&mut buf).expect("read a frame");
    let ethertype = if n >= 14 {
        u16::from_be_bytes([buf[12], buf[13]])
    } else {
        0
    };
    println!("RECV {n} bytes, ethertype 0x{ethertype:04x}: {:02x?}", &buf[..n.min(42)]);
}

#[cfg(target_os = "linux")]
fn bridged() {
    use cardbox_vmm::net::tap_linux::{self, Tap};
    let gw: std::net::Ipv4Addr = std::env::args()
        .nth(2)
        .expect("usage: tap_linux_smoke bridged <gateway-ip>")
        .parse()
        .expect("a gateway IPv4 address");
    let mac = [0x02, 0xca, 0xb0, 0x00, 0x00, 0x01];
    let name = "cbxbsmoke";
    let idx = tap_linux::ensure_bridged(name, mac).expect("create the macvtap");
    let tap = Tap::open_macvtap(idx).expect("attach to the macvtap");
    eprintln!("macvtap '{name}' (ifindex {idx}) up on the LAN; asking who-has {gw}...");

    // A broadcast ARP request for the gateway, from our MAC / 0.0.0.0.
    let mut arp = Vec::with_capacity(42);
    arp.extend_from_slice(&[0xff; 6]); // dst: broadcast
    arp.extend_from_slice(&mac); // src
    arp.extend_from_slice(&[0x08, 0x06]); // ethertype ARP
    arp.extend_from_slice(&[0x00, 0x01, 0x08, 0x00, 6, 4, 0x00, 0x01]); // eth/ipv4, request
    arp.extend_from_slice(&mac); // sender MAC
    arp.extend_from_slice(&[0, 0, 0, 0]); // sender IP 0.0.0.0
    arp.extend_from_slice(&[0; 6]); // target MAC
    arp.extend_from_slice(&gw.octets()); // target IP
    match tap.send(&arp) {
        Ok(()) => eprintln!("SEND ok ({} bytes) -- raw-frame TX accepted", arp.len()),
        Err(e) => {
            eprintln!("SEND failed: {e}");
            return;
        }
    }

    // Read a few frames (wrap the run in `timeout` so a quiet segment can't
    // hang it). An ARP reply from the gateway proves a full round-trip.
    let mut buf = vec![0u8; 2048];
    for i in 0..6 {
        let n = match tap.recv(&mut buf) {
            Ok(n) if n >= 14 => n,
            Ok(_) => continue,
            Err(e) => {
                eprintln!("RECV err: {e}");
                return;
            }
        };
        let ethertype = u16::from_be_bytes([buf[12], buf[13]]);
        eprintln!("RECV[{i}] {n} bytes, ethertype 0x{ethertype:04x}, src {:02x?}", &buf[6..12]);
        if ethertype == 0x0806 && n >= 42 {
            let op = u16::from_be_bytes([buf[20], buf[21]]);
            let sender_ip = std::net::Ipv4Addr::new(buf[28], buf[29], buf[30], buf[31]);
            if op == 2 && sender_ip == gw {
                eprintln!("ARP REPLY from {gw}: MAC {:02x?} -- full bridged round-trip!", &buf[22..28]);
                return;
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("this smoke test is Linux-only");
}
