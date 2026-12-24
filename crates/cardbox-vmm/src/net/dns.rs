//! The NAT's DNS server: answers the guest's queries with the host's own
//! resolver (getaddrinfo), so it follows whatever the host uses (DHCP
//! servers, VPN, hosts file) without reading its configuration.
//!
//! Only IPv4 addresses (type A) are resolved: the NAT network has no
//! IPv6, so AAAA and other types get an empty answer.

use std::net::{Ipv4Addr, ToSocketAddrs};

pub const PORT: u16 = 53;

const TYPE_A: u16 = 1;
const CLASS_IN: u16 = 1;
const RCODE_FORMERR: u8 = 1;
const RCODE_NXDOMAIN: u8 = 3;
const RCODE_NOTIMP: u8 = 4;

/// A question from the guest.
pub struct Query {
    id: u16,
    flags: u16,
    /// The question section as received (name, type, class).
    question: Vec<u8>,
    pub name: String,
    pub qtype: u16,
    qclass: u16,
}

impl Query {
    /// Whether the answer needs the resolver.
    pub fn wants_address(&self) -> bool {
        self.qtype == TYPE_A && self.qclass == CLASS_IN && !self.name.is_empty()
    }
}

/// Parses a standard query with one question.
pub fn parse(msg: &[u8]) -> Result<Query, Option<Vec<u8>>> {
    if msg.len() < 12 {
        return Err(None);
    }
    let id = u16::from_be_bytes([msg[0], msg[1]]);
    let flags = u16::from_be_bytes([msg[2], msg[3]]);
    let qdcount = u16::from_be_bytes([msg[4], msg[5]]);
    if flags & 0x8000 != 0 {
        return Err(None); // a response, not a query
    }
    let error = |rcode| Err(Some(header(id, flags, rcode, 0, 0)));
    if (flags >> 11) & 0xF != 0 {
        return error(RCODE_NOTIMP); // only standard queries
    }
    if qdcount != 1 {
        return error(RCODE_FORMERR);
    }
    let mut i = 12;
    let mut labels = Vec::new();
    loop {
        let Some(&len) = msg.get(i) else {
            return error(RCODE_FORMERR);
        };
        i += 1;
        if len == 0 {
            break;
        }
        if len & 0xC0 != 0 {
            return error(RCODE_FORMERR); // no compression in questions
        }
        let Some(label) = msg.get(i..i + len as usize) else {
            return error(RCODE_FORMERR);
        };
        labels.push(String::from_utf8_lossy(label).into_owned());
        i += len as usize;
    }
    let Some(tail) = msg.get(i..i + 4) else {
        return error(RCODE_FORMERR);
    };
    Ok(Query {
        id,
        flags,
        question: msg[12..i + 4].to_vec(),
        name: labels.join("."),
        qtype: u16::from_be_bytes([tail[0], tail[1]]),
        qclass: u16::from_be_bytes([tail[2], tail[3]]),
    })
}

fn header(id: u16, query_flags: u16, rcode: u8, qd: u16, an: u16) -> Vec<u8> {
    // Response, recursion desired copied, recursion available.
    let flags = 0x8000 | (query_flags & 0x0100) | 0x0080 | rcode as u16;
    let mut h = Vec::with_capacity(512);
    h.extend_from_slice(&id.to_be_bytes());
    h.extend_from_slice(&flags.to_be_bytes());
    h.extend_from_slice(&qd.to_be_bytes());
    h.extend_from_slice(&an.to_be_bytes());
    h.extend_from_slice(&[0, 0, 0, 0]);
    h
}

/// The answer to `q`: `addrs` for an A query (None: the name does not
/// exist).
pub fn answer(q: &Query, addrs: Option<&[Ipv4Addr]>) -> Vec<u8> {
    let addrs = match addrs {
        Some(a) => a,
        None if q.wants_address() => {
            let mut r = header(q.id, q.flags, RCODE_NXDOMAIN, 1, 0);
            r.extend_from_slice(&q.question);
            return r;
        }
        None => &[],
    };
    // Keep the reply within a plain 512-byte UDP message.
    let addrs = &addrs[..addrs.len().min(16)];
    let mut r = header(q.id, q.flags, 0, 1, addrs.len() as u16);
    r.extend_from_slice(&q.question);
    for a in addrs {
        r.extend_from_slice(&[0xC0, 0x0C]); // name: pointer to the question
        r.extend_from_slice(&TYPE_A.to_be_bytes());
        r.extend_from_slice(&CLASS_IN.to_be_bytes());
        r.extend_from_slice(&60u32.to_be_bytes()); // TTL
        r.extend_from_slice(&4u16.to_be_bytes());
        r.extend_from_slice(&a.octets());
    }
    r
}

/// Resolves `name` with the host's resolver (blocking).
pub fn resolve(name: &str) -> Option<Vec<Ipv4Addr>> {
    let name = name.trim_end_matches('.');
    let mut out = Vec::new();
    for a in (name, 0).to_socket_addrs().ok()? {
        if let std::net::IpAddr::V4(v4) = a.ip() {
            if !out.contains(&v4) {
                out.push(v4);
            }
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Answers a query, resolving it if needed (blocking).
pub fn respond(msg: &[u8]) -> Option<Vec<u8>> {
    match parse(msg) {
        Ok(q) if q.wants_address() => Some(answer(&q, resolve(&q.name).as_deref())),
        Ok(q) => Some(answer(&q, Some(&[]))),
        Err(reply) => reply,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(name: &str, qtype: u16) -> Vec<u8> {
        let mut m = vec![0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        for l in name.split('.') {
            m.push(l.len() as u8);
            m.extend_from_slice(l.as_bytes());
        }
        m.push(0);
        m.extend_from_slice(&qtype.to_be_bytes());
        m.extend_from_slice(&1u16.to_be_bytes());
        m
    }

    #[test]
    fn answers() {
        let q = parse(&query("example.com", 1)).ok().unwrap();
        assert_eq!(q.name, "example.com");
        assert!(q.wants_address());
        let r = answer(&q, Some(&[Ipv4Addr::new(93, 184, 216, 34)]));
        assert_eq!(&r[0..2], &[0x12, 0x34]);
        assert_eq!(r[3] & 0xF, 0);
        assert_eq!(u16::from_be_bytes([r[6], r[7]]), 1);
        assert_eq!(&r[r.len() - 4..], &[93, 184, 216, 34]);
        let nx = answer(&q, None);
        assert_eq!(nx[3] & 0xF, RCODE_NXDOMAIN);
        // AAAA: empty success.
        let q6 = parse(&query("example.com", 28)).ok().unwrap();
        let r6 = answer(&q6, Some(&[]));
        assert_eq!((r6[3] & 0xF, r6[7]), (0, 0));
        // The host resolver knows localhost.
        let local = respond(&query("localhost", 1)).unwrap();
        assert_eq!(&local[local.len() - 4..], &[127, 0, 0, 1]);
    }
}
