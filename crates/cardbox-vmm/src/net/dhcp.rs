//! The NAT's DHCP server: one fixed lease for the guest.

use std::net::Ipv4Addr;

pub const SERVER_PORT: u16 = 67;
pub const CLIENT_PORT: u16 = 68;

const MAGIC: [u8; 4] = [99, 130, 83, 99];
const DISCOVER: u8 = 1;
const OFFER: u8 = 2;
const REQUEST: u8 = 3;
const ACK: u8 = 5;
const NAK: u8 = 6;
const INFORM: u8 = 8;

/// What the server hands out.
pub struct Lease {
    pub client: Ipv4Addr,
    pub server: Ipv4Addr,
    pub dns: Ipv4Addr,
    pub netmask: Ipv4Addr,
    pub seconds: u32,
}

/// Option `code` of a DHCP message.
fn option(opts: &[u8], code: u8) -> Option<&[u8]> {
    let mut i = 0;
    while i < opts.len() {
        match opts[i] {
            0 => i += 1,
            255 => break,
            c => {
                let len = *opts.get(i + 1)? as usize;
                let v = opts.get(i + 2..i + 2 + len)?;
                if c == code {
                    return Some(v);
                }
                i += 2 + len;
            }
        }
    }
    None
}

/// The reply (BOOTP payload) to a client message, if it needs one.
pub fn reply(msg: &[u8], lease: &Lease) -> Option<Vec<u8>> {
    if msg.len() < 240 || msg[0] != 1 || msg[236..240] != MAGIC {
        return None;
    }
    let opts = &msg[240..];
    let kind = *option(opts, 53)?.first()?;
    let (answer, give_address) = match kind {
        DISCOVER => (OFFER, true),
        REQUEST => {
            let wanted = option(opts, 50)
                .filter(|v| v.len() == 4)
                .map(|v| Ipv4Addr::new(v[0], v[1], v[2], v[3]))
                .unwrap_or_else(|| Ipv4Addr::new(msg[12], msg[13], msg[14], msg[15]));
            let other_server = option(opts, 54).is_some_and(|v| v != lease.server.octets());
            if other_server {
                return None; // the client picked another server
            }
            if wanted == lease.client || wanted.is_unspecified() {
                (ACK, true)
            } else {
                (NAK, false)
            }
        }
        INFORM => (ACK, false),
        _ => return None,
    };
    let mut r = vec![0u8; 240];
    r[0] = 2; // BOOTREPLY
    r[1] = 1; // Ethernet
    r[2] = 6;
    r[4..8].copy_from_slice(&msg[4..8]); // transaction id
    r[10..12].copy_from_slice(&msg[10..12]); // flags
    if kind == INFORM {
        r[12..16].copy_from_slice(&msg[12..16]);
    }
    if give_address {
        r[16..20].copy_from_slice(&lease.client.octets());
    }
    r[20..24].copy_from_slice(&lease.server.octets());
    r[28..44].copy_from_slice(&msg[28..44]); // client hardware address
    r[236..240].copy_from_slice(&MAGIC);
    let mut put = |code: u8, v: &[u8]| {
        r.push(code);
        r.push(v.len() as u8);
        r.extend_from_slice(v);
    };
    put(53, &[answer]);
    put(54, &lease.server.octets());
    if answer != NAK {
        if give_address {
            put(51, &lease.seconds.to_be_bytes());
            put(58, &(lease.seconds / 2).to_be_bytes());
            put(59, &(lease.seconds / 8 * 7).to_be_bytes());
        }
        put(1, &lease.netmask.octets());
        put(3, &lease.server.octets());
        put(6, &lease.dns.octets());
    }
    r.push(255);
    // Pad to the classic 300-byte BOOTP minimum.
    if r.len() < 300 {
        r.resize(300, 0);
    }
    Some(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(kind: u8, requested: Option<[u8; 4]>) -> Vec<u8> {
        let mut m = vec![0u8; 240];
        m[0] = 1;
        m[1] = 1;
        m[2] = 6;
        m[4..8].copy_from_slice(&[1, 2, 3, 4]);
        m[28..34].copy_from_slice(&[0x52, 0x54, 0, 1, 2, 3]);
        m[236..240].copy_from_slice(&MAGIC);
        m.extend_from_slice(&[53, 1, kind]);
        if let Some(ip) = requested {
            m.extend_from_slice(&[50, 4]);
            m.extend_from_slice(&ip);
        }
        m.push(255);
        m
    }

    #[test]
    fn discover_request() {
        let lease = Lease {
            client: Ipv4Addr::new(10, 0, 2, 15),
            server: Ipv4Addr::new(10, 0, 2, 2),
            dns: Ipv4Addr::new(10, 0, 2, 3),
            netmask: Ipv4Addr::new(255, 255, 255, 0),
            seconds: 86400,
        };
        let offer = reply(&message(DISCOVER, None), &lease).unwrap();
        assert_eq!(offer[0], 2);
        assert_eq!(&offer[4..8], &[1, 2, 3, 4]);
        assert_eq!(&offer[16..20], &[10, 0, 2, 15]);
        assert_eq!(option(&offer[240..], 53), Some(&[OFFER][..]));
        assert_eq!(option(&offer[240..], 3), Some(&[10, 0, 2, 2][..]));
        assert_eq!(option(&offer[240..], 6), Some(&[10, 0, 2, 3][..]));
        let ack = reply(&message(REQUEST, Some([10, 0, 2, 15])), &lease).unwrap();
        assert_eq!(option(&ack[240..], 53), Some(&[ACK][..]));
        let nak = reply(&message(REQUEST, Some([192, 168, 1, 9])), &lease).unwrap();
        assert_eq!(option(&nak[240..], 53), Some(&[NAK][..]));
    }
}
