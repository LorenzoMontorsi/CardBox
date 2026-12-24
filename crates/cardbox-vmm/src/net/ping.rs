//! ICMP echo through the host, without administrator rights: Windows'
//! ICMP helper API, and unprivileged datagram ICMP sockets on Linux
//! (allowed by `net.ipv4.ping_group_range`, open to all users on most
//! distributions) and macOS.

use std::io;
use std::net::Ipv4Addr;
use std::time::Duration;

/// Sends an echo request carrying `data` to `dst` and waits up to
/// `timeout` for the reply. Returns the reply's data, or `None` when no
/// reply came.
pub fn echo(dst: Ipv4Addr, data: &[u8], timeout: Duration) -> io::Result<Option<Vec<u8>>> {
    imp::echo(dst, data, timeout)
}

#[cfg(windows)]
mod imp {
    use super::*;
    use windows::Win32::NetworkManagement::IpHelper::{
        ICMP_ECHO_REPLY, IP_OPTION_INFORMATION, IcmpCloseHandle, IcmpCreateFile, IcmpSendEcho,
    };

    pub fn echo(dst: Ipv4Addr, data: &[u8], timeout: Duration) -> io::Result<Option<Vec<u8>>> {
        if data.len() > 65500 {
            return Ok(None);
        }
        // SAFETY: plain Win32 calls; the reply buffer is large enough
        // (reply header, data and 8 bytes for an ICMP error, as documented)
        // and 8-byte aligned for ICMP_ECHO_REPLY.
        unsafe {
            let h = IcmpCreateFile().map_err(io::Error::other)?;
            let size = std::mem::size_of::<ICMP_ECHO_REPLY>() + data.len() + 8 + 32;
            let mut buf = vec![0u64; size.div_ceil(8)];
            let opts = IP_OPTION_INFORMATION {
                Ttl: 64,
                ..Default::default()
            };
            let n = IcmpSendEcho(
                h,
                u32::from_ne_bytes(dst.octets()),
                data.as_ptr().cast(),
                data.len() as u16,
                Some(&opts),
                buf.as_mut_ptr().cast(),
                (buf.len() * 8) as u32,
                timeout.as_millis().clamp(1, u32::MAX as u128) as u32,
            );
            let r = if n == 0 {
                None
            } else {
                let reply = &*(buf.as_ptr() as *const ICMP_ECHO_REPLY);
                (reply.Status == 0).then(|| {
                    std::slice::from_raw_parts(reply.Data as *const u8, reply.DataSize as usize)
                        .to_vec()
                })
            };
            let _ = IcmpCloseHandle(h);
            Ok(r)
        }
    }
}

#[cfg(unix)]
mod imp {
    use super::*;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::sync::atomic::{AtomicU16, Ordering};
    use std::time::Instant;

    static SEQ: AtomicU16 = AtomicU16::new(1);

    pub fn echo(dst: Ipv4Addr, data: &[u8], timeout: Duration) -> io::Result<Option<Vec<u8>>> {
        // SAFETY: plain socket calls on a descriptor owned by `fd`.
        unsafe {
            let raw = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, libc::IPPROTO_ICMP);
            if raw < 0 {
                return Err(io::Error::last_os_error());
            }
            let fd = OwnedFd::from_raw_fd(raw);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed).to_be_bytes();
            // Linux replaces the identifier with the socket's own; macOS
            // keeps it and needs the checksum.
            let mut pkt = vec![8, 0, 0, 0, 0x43, 0x42, seq[0], seq[1]];
            pkt.extend_from_slice(data);
            let sum = super::super::finish(super::super::sum16(&pkt));
            pkt[2..4].copy_from_slice(&sum.to_be_bytes());

            let mut addr: libc::sockaddr_in = std::mem::zeroed();
            #[cfg(target_os = "macos")]
            {
                addr.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
            }
            addr.sin_family = libc::AF_INET as _;
            addr.sin_addr.s_addr = u32::from_ne_bytes(dst.octets());
            let sent = libc::sendto(
                fd.as_raw_fd(),
                pkt.as_ptr().cast(),
                pkt.len(),
                0,
                &addr as *const libc::sockaddr_in as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            );
            if sent < 0 {
                return Err(io::Error::last_os_error());
            }
            let deadline = Instant::now() + timeout;
            let mut buf = vec![0u8; data.len() + 128];
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Ok(None);
                }
                let tv = libc::timeval {
                    tv_sec: left.as_secs() as _,
                    tv_usec: left.subsec_micros().max(1) as _,
                };
                libc::setsockopt(
                    fd.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_RCVTIMEO,
                    &tv as *const libc::timeval as *const libc::c_void,
                    std::mem::size_of::<libc::timeval>() as libc::socklen_t,
                );
                let n = libc::recv(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0);
                if n < 0 {
                    let e = io::Error::last_os_error();
                    if e.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Ok(None); // timed out
                }
                let mut r = &buf[..n as usize];
                // macOS hands over the IP header too.
                if r.len() >= 20 && r[0] >> 4 == 4 {
                    let ihl = (r[0] & 15) as usize * 4;
                    r = &r[ihl.min(r.len())..];
                }
                if r.len() >= 8 && r[0] == 0 && r[6..8] == seq && &r[8..] == data {
                    return Ok(Some(r[8..].to_vec()));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ping_loopback() {
        let data = b"cardbox ping test 0123456789";
        match echo(Ipv4Addr::LOCALHOST, data, Duration::from_secs(2)) {
            Ok(r) => assert_eq!(r.as_deref(), Some(&data[..])),
            // Unprivileged ICMP sockets disabled on this host.
            Err(e) => eprintln!("skipped: {e}"),
        }
    }
}
