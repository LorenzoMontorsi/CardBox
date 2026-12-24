//! Internal networks, like VirtualBox's "internal network": the adapters
//! attached to the same named network exchange Ethernet frames with each
//! other and with nothing else.
//!
//! There is no central process. Each adapter owns a UDP socket on the
//! host's loopback and announces its port with a file in
//! `<dir>/<network>/`, refreshed every [`HEARTBEAT`]; files not refreshed
//! for [`STALE`] belong to machines that are gone. Frames go to the port
//! that last sent from the destination MAC, or to every port, like a
//! learning switch.

use super::nat::Deliver;
use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

const HEARTBEAT: Duration = Duration::from_secs(2);
const STALE: Duration = Duration::from_secs(10);
/// How often the list of peers is read again.
const RESCAN: Duration = Duration::from_millis(500);
const EXT: &str = "peer";

/// The other adapters on the network, and where each MAC was last seen.
#[derive(Default)]
struct Switch {
    peers: Vec<SocketAddr>,
    macs: HashMap<[u8; 6], SocketAddr>,
}

/// Joins `network` (a [valid name](cardbox_core::valid_network_name)) for
/// one adapter: frames from the guest arrive on `from_guest`, frames from
/// the other machines go to `deliver`. Leaves the network when
/// `from_guest` closes.
pub fn spawn(
    dir: &Path,
    network: &str,
    from_guest: Receiver<Vec<u8>>,
    mut deliver: Deliver,
) -> io::Result<()> {
    let dir = dir.join(network);
    std::fs::create_dir_all(&dir)?;
    let sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    let me = sock.local_addr()?;
    let file = dir.join(format!("{}.{EXT}", me.port()));
    std::fs::write(&file, std::process::id().to_string())?;
    sock.set_read_timeout(Some(Duration::from_millis(200)))?;
    let rx = sock.try_clone()?;
    let switch = Arc::new(Mutex::new(Switch::default()));
    let alive = Arc::new(AtomicBool::new(true));
    log::info!("internal network '{network}': joined as {me}");

    let (sw, up) = (switch.clone(), alive.clone());
    std::thread::Builder::new()
        .name("cardbox-intnet-rx".into())
        .spawn(move || {
            let mut buf = vec![0u8; 65536];
            while up.load(Ordering::Relaxed) {
                match rx.recv_from(&mut buf) {
                    Ok((n, from)) if n >= 14 && from.ip().is_loopback() => {
                        let src: [u8; 6] = buf[6..12].try_into().unwrap();
                        if src[0] & 1 == 0 {
                            sw.lock().unwrap().macs.insert(src, from);
                        }
                        if !deliver(&buf[..n]) {
                            break;
                        }
                    }
                    // Timeouts, and on Windows the "port unreachable" a
                    // send to a machine that is gone leaves behind.
                    _ => {}
                }
            }
            up.store(false, Ordering::Relaxed);
        })?;

    let name = network.to_string();
    std::thread::Builder::new()
        .name("cardbox-intnet-tx".into())
        .spawn(move || {
            let mut last_scan = Instant::now() - RESCAN;
            let mut last_beat = Instant::now();
            while alive.load(Ordering::Relaxed) {
                if last_scan.elapsed() >= RESCAN {
                    last_scan = Instant::now();
                    let peers = scan(&dir, me);
                    let mut sw = switch.lock().unwrap();
                    sw.macs.retain(|_, a| peers.contains(a));
                    sw.peers = peers;
                }
                if last_beat.elapsed() >= HEARTBEAT {
                    last_beat = Instant::now();
                    let _ = std::fs::write(&file, std::process::id().to_string());
                }
                match from_guest.recv_timeout(Duration::from_millis(100)) {
                    Ok(f) if f.len() >= 14 => {
                        let dst: [u8; 6] = f[0..6].try_into().unwrap();
                        let sw = switch.lock().unwrap();
                        match sw.macs.get(&dst) {
                            Some(a) => {
                                let _ = sock.send_to(&f, a);
                            }
                            None => {
                                for a in &sw.peers {
                                    let _ = sock.send_to(&f, a);
                                }
                            }
                        }
                    }
                    Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            alive.store(false, Ordering::Relaxed);
            let _ = std::fs::remove_file(&file);
            log::debug!("internal network '{name}': left");
        })?;
    Ok(())
}

/// The ports announced in `dir`, other than `me`; removes stale files.
fn scan(dir: &PathBuf, me: SocketAddr) -> Vec<SocketAddr> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let now = SystemTime::now();
    let mut peers = Vec::new();
    for e in entries.flatten() {
        let path = e.path();
        if path.extension().and_then(|x| x.to_str()) != Some(EXT) {
            continue;
        }
        let Some(port) = path
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| s.parse::<u16>().ok())
        else {
            continue;
        };
        let age = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .unwrap_or_default();
        if age > STALE {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        let a = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        if a != me {
            peers.push(a);
        }
    }
    peers
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn frame(dst: [u8; 6], src: [u8; 6], body: &[u8]) -> Vec<u8> {
        super::super::ethernet(dst, src, 0x88B5, body)
    }

    fn join(dir: &Path, net: &str) -> (mpsc::Sender<Vec<u8>>, mpsc::Receiver<Vec<u8>>) {
        let (to_net, from_guest) = mpsc::channel();
        let (to_guest, rx) = mpsc::channel();
        spawn(
            dir,
            net,
            from_guest,
            Box::new(move |f: &[u8]| to_guest.send(f.to_vec()).is_ok()),
        )
        .unwrap();
        (to_net, rx)
    }

    #[test]
    fn machines_on_the_same_network_see_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let (a_tx, a_rx) = join(dir.path(), "lab");
        let (b_tx, b_rx) = join(dir.path(), "lab");
        let (c_tx, c_rx) = join(dir.path(), "other");
        std::thread::sleep(RESCAN * 2);
        let (ma, mb) = ([2, 0, 0, 0, 0, 0xA], [2, 0, 0, 0, 0, 0xB]);
        let t = Duration::from_secs(2);
        // A broadcast reaches B only.
        a_tx.send(frame([0xFF; 6], ma, b"hello")).unwrap();
        assert_eq!(&b_rx.recv_timeout(t).unwrap()[14..], b"hello");
        // B answers A by MAC.
        b_tx.send(frame(ma, mb, b"hi A")).unwrap();
        assert_eq!(&a_rx.recv_timeout(t).unwrap()[14..], b"hi A");
        c_tx.send(frame([0xFF; 6], [2, 0, 0, 0, 0, 0xC], b"nobody"))
            .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert!(a_rx.try_recv().is_err() && b_rx.try_recv().is_err() && c_rx.try_recv().is_err());
        // Leaving removes the announcement.
        drop((a_tx, b_tx, c_tx));
        std::thread::sleep(Duration::from_millis(400));
        let left = std::fs::read_dir(dir.path().join("lab")).unwrap().count();
        assert_eq!(left, 0);
    }
}
