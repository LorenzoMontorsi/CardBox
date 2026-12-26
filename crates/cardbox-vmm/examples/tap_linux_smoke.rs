//! Linux-only smoke test for the host-only TAP.
//!
//! Creates the host-only TAP, opens it, and prints the first Ethernet frame the
//! host puts on the segment (for example the ARP from `ping 192.168.231.2`).
//! Needs the rights to create the device: in WSL run it as root (`wsl -u root`),
//! which has no passwordless sudo.

#[cfg(target_os = "linux")]
fn main() {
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

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("this smoke test is Linux-only");
}
