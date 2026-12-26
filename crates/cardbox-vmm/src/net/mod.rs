//! Network backends for the emulated network cards.
//!
//! [`nat`] is the user-mode NAT (VirtualBox's "NAT" attachment): the guest
//! sits on a private 10.0.x.0/24 network and reaches the outside world
//! through ordinary sockets of the CardBox process, so it needs no
//! privileges, drivers or host configuration.

pub mod dhcp;
pub mod dns;
pub mod hostnet;
pub mod intnet;
pub mod nat;
pub mod natnet;
pub mod ping;
#[cfg(target_os = "linux")]
pub mod tap_linux;
#[cfg(windows)]
pub mod tap_windows;

use std::net::Ipv4Addr;

pub const ETH_IPV4: u16 = 0x0800;
pub const ETH_ARP: u16 = 0x0806;
pub const BROADCAST_MAC: [u8; 6] = [0xFF; 6];

pub const PROTO_ICMP: u8 = 1;
pub const PROTO_TCP: u8 = 6;
pub const PROTO_UDP: u8 = 17;

/// One's complement sum of big-endian 16-bit words (not folded).
pub fn sum16(d: &[u8]) -> u32 {
    let mut s = 0u32;
    let mut c = d.chunks_exact(2);
    for w in &mut c {
        s = s.wrapping_add(u16::from_be_bytes([w[0], w[1]]) as u32);
    }
    if let [b] = c.remainder() {
        s = s.wrapping_add((*b as u32) << 8);
    }
    s
}

/// The Internet checksum of a sum from [`sum16`].
pub fn finish(mut s: u32) -> u16 {
    while s >> 16 != 0 {
        s = (s & 0xFFFF) + (s >> 16);
    }
    !(s as u16)
}

pub fn ethernet(dst: [u8; 6], src: [u8; 6], ethertype: u16, payload: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(14 + payload.len());
    f.extend_from_slice(&dst);
    f.extend_from_slice(&src);
    f.extend_from_slice(&ethertype.to_be_bytes());
    f.extend_from_slice(payload);
    f
}

/// An IPv4 packet (20-byte header, don't-fragment).
pub fn ipv4(src: Ipv4Addr, dst: Ipv4Addr, proto: u8, id: u16, payload: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(20 + payload.len());
    p.extend_from_slice(&[0x45, 0]);
    p.extend_from_slice(&((20 + payload.len()) as u16).to_be_bytes());
    p.extend_from_slice(&id.to_be_bytes());
    p.extend_from_slice(&[0x40, 0, 64, proto, 0, 0]);
    p.extend_from_slice(&src.octets());
    p.extend_from_slice(&dst.octets());
    let sum = finish(sum16(&p));
    p[10..12].copy_from_slice(&sum.to_be_bytes());
    p.extend_from_slice(payload);
    p
}

/// Sum of the TCP/UDP pseudo-header.
fn pseudo_sum(src: Ipv4Addr, dst: Ipv4Addr, proto: u8, len: usize) -> u32 {
    sum16(&src.octets()) + sum16(&dst.octets()) + proto as u32 + len as u32
}

/// An IPv4 packet carrying a UDP datagram.
pub fn udp(src: Ipv4Addr, sport: u16, dst: Ipv4Addr, dport: u16, id: u16, data: &[u8]) -> Vec<u8> {
    let len = 8 + data.len();
    let mut u = Vec::with_capacity(len);
    u.extend_from_slice(&sport.to_be_bytes());
    u.extend_from_slice(&dport.to_be_bytes());
    u.extend_from_slice(&(len as u16).to_be_bytes());
    u.extend_from_slice(&[0, 0]);
    u.extend_from_slice(data);
    let mut sum = finish(pseudo_sum(src, dst, PROTO_UDP, len) + sum16(&u));
    if sum == 0 {
        sum = 0xFFFF;
    }
    u[6..8].copy_from_slice(&sum.to_be_bytes());
    ipv4(src, dst, PROTO_UDP, id, &u)
}

/// A bare TCP segment (no options, no data) in an IPv4 packet.
#[allow(clippy::too_many_arguments)]
pub fn tcp(
    src: Ipv4Addr,
    sport: u16,
    dst: Ipv4Addr,
    dport: u16,
    seq: u32,
    ack: u32,
    flags: u8,
    id: u16,
) -> Vec<u8> {
    let mut t = Vec::with_capacity(20);
    t.extend_from_slice(&sport.to_be_bytes());
    t.extend_from_slice(&dport.to_be_bytes());
    t.extend_from_slice(&seq.to_be_bytes());
    t.extend_from_slice(&ack.to_be_bytes());
    t.extend_from_slice(&[0x50, flags, 0, 0, 0, 0, 0, 0]);
    let sum = finish(pseudo_sum(src, dst, PROTO_TCP, t.len()) + sum16(&t));
    t[16..18].copy_from_slice(&sum.to_be_bytes());
    ipv4(src, dst, PROTO_TCP, id, &t)
}

/// A parsed IPv4 packet.
pub struct Ipv4<'a> {
    pub src: Ipv4Addr,
    pub dst: Ipv4Addr,
    pub proto: u8,
    /// The whole packet, cut to its total length.
    pub packet: &'a [u8],
    pub payload: &'a [u8],
}

/// Parses an IPv4 packet; fragments are not supported and give None.
pub fn parse_ipv4(p: &[u8]) -> Option<Ipv4<'_>> {
    if p.len() < 20 || p[0] >> 4 != 4 {
        return None;
    }
    let ihl = (p[0] & 0xF) as usize * 4;
    let total = u16::from_be_bytes([p[2], p[3]]) as usize;
    if ihl < 20 || total < ihl || total > p.len() {
        return None;
    }
    let frag = u16::from_be_bytes([p[6], p[7]]);
    if frag & 0x3FFF != 0 {
        return None; // more fragments, or a fragment offset
    }
    Some(Ipv4 {
        src: Ipv4Addr::new(p[12], p[13], p[14], p[15]),
        dst: Ipv4Addr::new(p[16], p[17], p[18], p[19]),
        proto: p[9],
        packet: &p[..total],
        payload: &p[ihl..total],
    })
}

/// Verifies the checksum of a TCP or UDP payload of `ip`.
pub fn transport_checksum_ok(ip: &Ipv4) -> bool {
    if ip.proto == PROTO_UDP && ip.payload.len() >= 8 && ip.payload[6..8] == [0, 0] {
        return true; // UDP without checksum
    }
    finish(pseudo_sum(ip.src, ip.dst, ip.proto, ip.payload.len()) + sum16(ip.payload)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_round_trip() {
        let a = Ipv4Addr::new(10, 0, 2, 2);
        let b = Ipv4Addr::new(10, 0, 2, 15);
        let p = udp(a, 53, b, 4000, 7, b"hello");
        let ip = parse_ipv4(&p).unwrap();
        assert_eq!((ip.src, ip.dst, ip.proto), (a, b, PROTO_UDP));
        assert_eq!(finish(sum16(&p[..20])), 0);
        assert!(transport_checksum_ok(&ip));
        assert_eq!(&ip.payload[8..], b"hello");
        let t = tcp(a, 80, b, 5000, 1, 2, 0x14, 8);
        assert!(transport_checksum_ok(&parse_ipv4(&t).unwrap()));
        // Ethernet padding past the total length is ignored.
        let mut padded = p.clone();
        padded.extend_from_slice(&[0; 10]);
        assert_eq!(parse_ipv4(&padded).unwrap().packet.len(), p.len());
    }
}
