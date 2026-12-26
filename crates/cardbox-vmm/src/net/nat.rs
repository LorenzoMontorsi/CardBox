//! User-mode NAT, like VirtualBox's "NAT" network attachment.
//!
//! Adapter `n` (0-3) gets the network 10.0.(2+n).0/24:
//!
//! | address | role                                              |
//! |---------|---------------------------------------------------|
//! | .2      | gateway; as a destination it is the host itself   |
//! | .3      | DNS server (answered with the host's resolver)    |
//! | .15     | the guest, handed out by DHCP                     |
//!
//! Pings to other addresses are sent by the host (see [`super::ping`]).
//!
//! Everything runs on one thread per adapter. Guest TCP connections end
//! in a smoltcp stack and continue as ordinary host sockets; UDP flows map
//! to host UDP sockets. Port forwarding listens on the host's loopback
//! and connects to the guest through the same stack.

use super::{
    BROADCAST_MAC, ETH_ARP, ETH_IPV4, Ipv4, PROTO_ICMP, PROTO_TCP, PROTO_UDP, dhcp, dns, ethernet,
    finish, parse_ipv4, sum16,
};
use cardbox_core::{PortForward, Protocol};
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{self, Device, DeviceCapabilities, Medium};
use smoltcp::socket::tcp;
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr, IpListenEndpoint};
use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

/// Socket buffers of each TCP connection, per direction.
const TCP_BUFFER: usize = 256 * 1024;
/// Idle UDP flows are closed after this long.
const UDP_IDLE: Duration = Duration::from_secs(120);
/// Host connection attempts give up after this long.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// Echo requests waiting for a host reply at once, at most.
const PINGS_IN_FLIGHT: usize = 32;
const PING_TIMEOUT: Duration = Duration::from_secs(4);
/// First port the gateway uses for forwarded connections.
const FORWARD_PORT_BASE: u16 = 49152;

/// Hands a frame to the guest's network card; false once it is gone.
pub type Deliver = Box<dyn FnMut(&[u8]) -> bool + Send>;

pub struct NatConfig {
    /// Adapter number (0-3): selects the 10.0.(2+n).0/24 network.
    pub index: u8,
    pub guest_mac: [u8; 6],
    pub forwards: Vec<PortForward>,
    /// The address DHCP hands the guest; `None` uses the network's default
    /// (`.15`). A NAT network sets it so each machine gets a distinct one.
    pub guest_ip: Option<Ipv4Addr>,
    /// The two middle octets of the `10.a.b.0/24` subnet; `None` derives them
    /// from the adapter index. A NAT network sets them from the network name,
    /// so every machine on it shares one subnet.
    pub subnet: Option<(u8, u8)>,
}

/// Addresses of a NAT network.
#[derive(Clone, Copy)]
pub struct Network {
    pub gateway: Ipv4Addr,
    pub dns: Ipv4Addr,
    pub guest: Ipv4Addr,
    pub gateway_mac: [u8; 6],
}

impl Network {
    pub fn new(index: u8) -> Self {
        Network::subnet(0, 2 + index.min(3))
    }

    /// A network on the `10.a.b.0/24` subnet.
    pub fn subnet(a: u8, b: u8) -> Self {
        Network {
            gateway: Ipv4Addr::new(10, a, b, 2),
            dns: Ipv4Addr::new(10, a, b, 3),
            guest: Ipv4Addr::new(10, a, b, 15),
            gateway_mac: [0x52, 0x55, 0x0A, a, b, 0x02],
        }
    }

    fn contains(&self, a: Ipv4Addr) -> bool {
        a.octets()[..3] == self.gateway.octets()[..3]
    }

    /// The host address a guest destination stands for (None: not
    /// reachable through the NAT).
    fn host_target(&self, dst: Ipv4Addr) -> Option<Ipv4Addr> {
        if dst == self.gateway {
            Some(Ipv4Addr::LOCALHOST)
        } else if self.contains(dst)
            || dst.is_loopback()
            || dst.is_broadcast()
            || dst.is_multicast()
            || dst.is_unspecified()
        {
            None
        } else {
            Some(dst)
        }
    }

    /// How a host address appears to the guest.
    fn guest_view(&self, a: Ipv4Addr) -> Ipv4Addr {
        if a.is_loopback() { self.gateway } else { a }
    }
}

/// Starts the NAT thread for one adapter. Frames from the guest arrive on
/// `from_guest`; the thread stops when that channel closes or `deliver`
/// reports the card gone.
pub fn spawn(cfg: NatConfig, from_guest: Receiver<Vec<u8>>, deliver: Deliver) -> io::Result<()> {
    let mut nat = Nat::new(cfg, deliver);
    std::thread::Builder::new()
        .name(format!("cardbox-nat{}", nat.index))
        .spawn(move || nat.run(from_guest))?;
    Ok(())
}

/// A guest TCP connection: guest port, remote address and port as the
/// guest sees them.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Key {
    guest_port: u16,
    remote: Ipv4Addr,
    remote_port: u16,
}

struct Conn {
    handle: SocketHandle,
    host: TcpStream,
    host_eof: bool,
    guest_eof: bool,
    created: Instant,
}

struct UdpFlow {
    sock: UdpSocket,
    last: Instant,
}

struct UdpForward {
    sock: UdpSocket,
    guest_port: u16,
}

/// smoltcp's view of the link: IP packets in and out.
#[derive(Default)]
struct IpLink {
    rx: VecDeque<Vec<u8>>,
    tx: Vec<Vec<u8>>,
}

struct RxToken(Vec<u8>);
struct TxToken<'a>(&'a mut Vec<Vec<u8>>);

impl phy::RxToken for RxToken {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl phy::TxToken for TxToken<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut b = vec![0u8; len];
        let r = f(&mut b);
        self.0.push(b);
        r
    }
}

impl Device for IpLink {
    type RxToken<'a> = RxToken;
    type TxToken<'a> = TxToken<'a>;

    fn receive(&mut self, _: smoltcp::time::Instant) -> Option<(RxToken, TxToken<'_>)> {
        let p = self.rx.pop_front()?;
        Some((RxToken(p), TxToken(&mut self.tx)))
    }

    fn transmit(&mut self, _: smoltcp::time::Instant) -> Option<TxToken<'_>> {
        Some(TxToken(&mut self.tx))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ip;
        c.max_transmission_unit = 1500;
        c
    }
}

struct Nat {
    index: u8,
    net: Network,
    guest_mac: [u8; 6],
    deliver: Deliver,
    alive: bool,
    ip_id: u16,
    start: Instant,
    iface: Interface,
    link: IpLink,
    sockets: SocketSet<'static>,
    tcp: HashMap<Key, Conn>,
    /// Guest SYNs waiting for the host connection.
    pending: HashMap<Key, Vec<u8>>,
    connected_tx: Sender<(Key, io::Result<TcpStream>)>,
    connected_rx: Receiver<(Key, io::Result<TcpStream>)>,
    udp: HashMap<u16, UdpFlow>,
    /// IP packets for the guest from helper threads (DNS, ping).
    dns_tx: Sender<Vec<u8>>,
    dns_rx: Receiver<Vec<u8>>,
    pings: Arc<AtomicUsize>,
    tcp_listeners: Vec<(TcpListener, u16)>,
    udp_forwards: Vec<UdpForward>,
    /// Gateway port of forwarded UDP peers: (forward, peer).
    udp_peers: HashMap<u16, (usize, SocketAddr)>,
    next_port: u16,
    last_cleanup: Instant,
}

impl Nat {
    fn new(cfg: NatConfig, deliver: Deliver) -> Self {
        let mut net = match cfg.subnet {
            Some((a, b)) => Network::subnet(a, b),
            None => Network::new(cfg.index),
        };
        if let Some(ip) = cfg.guest_ip {
            net.guest = ip;
        }
        let mut link = IpLink::default();
        let start = Instant::now();
        let mut iface = Interface::new(
            Config::new(HardwareAddress::Ip),
            &mut link,
            smoltcp::time::Instant::from_millis(0),
        );
        iface.update_ip_addrs(|a| {
            let _ = a.push(IpCidr::new(IpAddress::Ipv4(net.gateway), 24));
        });
        // Accept connections to any address: they are the remote hosts.
        iface.set_any_ip(true);
        let _ = iface.routes_mut().add_default_ipv4_route(net.gateway);

        let mut tcp_listeners = Vec::new();
        let mut udp_forwards = Vec::new();
        for f in &cfg.forwards {
            let at = SocketAddr::from((Ipv4Addr::LOCALHOST, f.host_port));
            let r = match f.protocol {
                Protocol::Tcp => TcpListener::bind(at).and_then(|l| {
                    l.set_nonblocking(true)?;
                    tcp_listeners.push((l, f.guest_port));
                    Ok(())
                }),
                Protocol::Udp => UdpSocket::bind(at).and_then(|s| {
                    s.set_nonblocking(true)?;
                    udp_forwards.push(UdpForward {
                        sock: s,
                        guest_port: f.guest_port,
                    });
                    Ok(())
                }),
            };
            match r {
                Ok(()) => log::info!(
                    "NAT {}: forwarding {:?} {at} to guest port {}",
                    cfg.index,
                    f.protocol,
                    f.guest_port
                ),
                Err(e) => log::warn!(
                    "NAT {}: cannot forward {:?} port {}: {e}",
                    cfg.index,
                    f.protocol,
                    f.host_port
                ),
            }
        }
        let (connected_tx, connected_rx) = mpsc::channel();
        let (dns_tx, dns_rx) = mpsc::channel();
        Nat {
            index: cfg.index,
            net,
            guest_mac: cfg.guest_mac,
            deliver,
            alive: true,
            ip_id: 0,
            start,
            iface,
            link,
            sockets: SocketSet::new(Vec::new()),
            tcp: HashMap::new(),
            pending: HashMap::new(),
            connected_tx,
            connected_rx,
            udp: HashMap::new(),
            dns_tx,
            dns_rx,
            pings: Arc::new(AtomicUsize::new(0)),
            tcp_listeners,
            udp_forwards,
            udp_peers: HashMap::new(),
            next_port: FORWARD_PORT_BASE,
            last_cleanup: start,
        }
    }

    fn run(&mut self, from_guest: Receiver<Vec<u8>>) {
        let mut idle = 0u32;
        while self.alive {
            // Short waits while traffic flows, longer ones when quiet.
            let wait = Duration::from_millis(if idle == 0 {
                1
            } else {
                (1 << idle.min(4)).min(10)
            });
            let mut active = false;
            match from_guest.recv_timeout(wait) {
                Ok(f) => {
                    self.from_guest(&f);
                    active = true;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            while let Ok(f) = from_guest.try_recv() {
                self.from_guest(&f);
            }
            active |= self.service();
            idle = if active { 0 } else { idle + 1 };
        }
        log::debug!("NAT {}: stopped", self.index);
    }

    fn now(&self) -> smoltcp::time::Instant {
        smoltcp::time::Instant::from_millis(self.start.elapsed().as_millis() as i64)
    }

    fn next_id(&mut self) -> u16 {
        self.ip_id = self.ip_id.wrapping_add(1);
        self.ip_id
    }

    fn send_frame(&mut self, frame: &[u8]) {
        if !(self.deliver)(frame) {
            self.alive = false;
        }
    }

    /// Sends an IP packet to the guest.
    fn send_ip(&mut self, packet: &[u8]) {
        let f = ethernet(self.guest_mac, self.net.gateway_mac, ETH_IPV4, packet);
        self.send_frame(&f);
    }

    // ---- from the guest --------------------------------------------------

    fn from_guest(&mut self, f: &[u8]) {
        if f.len() < 14 {
            return;
        }
        let src: [u8; 6] = f[6..12].try_into().unwrap();
        if src[0] & 1 == 0 {
            self.guest_mac = src;
        }
        match u16::from_be_bytes([f[12], f[13]]) {
            ETH_ARP => self.arp(&f[14..]),
            ETH_IPV4 => {
                if let Some(ip) = parse_ipv4(&f[14..]) {
                    match ip.proto {
                        PROTO_UDP => self.udp_from_guest(&ip),
                        PROTO_TCP => self.tcp_from_guest(&ip),
                        PROTO_ICMP => self.icmp(&ip),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn arp(&mut self, a: &[u8]) {
        if a.len() < 28 || a[0..8] != [0, 1, 0x08, 0x00, 6, 4, 0, 1] {
            return; // not an Ethernet/IPv4 ARP request
        }
        let target = Ipv4Addr::new(a[24], a[25], a[26], a[27]);
        if !self.net.contains(target) || target == self.net.guest || target.octets()[3] == 0 {
            return;
        }
        // Every other address of the network is the gateway.
        let mut r = Vec::with_capacity(28);
        r.extend_from_slice(&[0, 1, 0x08, 0x00, 6, 4, 0, 2]);
        r.extend_from_slice(&self.net.gateway_mac);
        r.extend_from_slice(&target.octets());
        r.extend_from_slice(&a[8..18]); // the requester's MAC and IP
        let dst: [u8; 6] = a[8..14].try_into().unwrap();
        let f = ethernet(dst, self.net.gateway_mac, ETH_ARP, &r);
        self.send_frame(&f);
    }

    fn icmp(&mut self, ip: &Ipv4) {
        let p = ip.payload;
        if p.len() < 8 || p[0] != 8 {
            return; // not an echo request
        }
        // The gateway and the DNS server answer themselves.
        if ip.dst == self.net.gateway || ip.dst == self.net.dns {
            let id = self.next_id();
            self.send_ip(&echo_reply(ip.dst, ip.src, id, &p[..8], &p[8..]));
            return;
        }
        let Some(target) = self.net.host_target(ip.dst) else {
            return;
        };
        if self.pings.fetch_add(1, Ordering::SeqCst) >= PINGS_IN_FLIGHT {
            self.pings.fetch_sub(1, Ordering::SeqCst);
            return;
        }
        let (header, data) = (p[..8].to_vec(), p[8..].to_vec());
        let (tx, pings, from, to) = (self.dns_tx.clone(), self.pings.clone(), ip.dst, ip.src);
        let spawned = std::thread::Builder::new()
            .name("cardbox-ping".into())
            .spawn(move || {
                match super::ping::echo(target, &data, PING_TIMEOUT) {
                    Ok(Some(reply)) => {
                        let _ = tx.send(echo_reply(from, to, 0, &header, &reply));
                    }
                    Ok(None) => {}
                    Err(e) => {
                        static WARNED: AtomicBool = AtomicBool::new(false);
                        if !WARNED.swap(true, Ordering::Relaxed) {
                            log::warn!("NAT: the host cannot send pings: {e}");
                        }
                    }
                }
                pings.fetch_sub(1, Ordering::SeqCst);
            });
        if spawned.is_err() {
            self.pings.fetch_sub(1, Ordering::SeqCst);
        }
    }

    fn udp_from_guest(&mut self, ip: &Ipv4) {
        let p = ip.payload;
        if p.len() < 8 {
            return;
        }
        let sport = u16::from_be_bytes([p[0], p[1]]);
        let dport = u16::from_be_bytes([p[2], p[3]]);
        let len = (u16::from_be_bytes([p[4], p[5]]) as usize).clamp(8, p.len());
        let data = &p[8..len];
        if dport == dhcp::SERVER_PORT {
            self.dhcp(data);
            return;
        }
        if ip.dst == self.net.dns && dport == dns::PORT {
            let query = data.to_vec();
            let tx = self.dns_tx.clone();
            let (dns_ip, guest) = (self.net.dns, ip.src);
            let _ = std::thread::Builder::new()
                .name("cardbox-dns".into())
                .spawn(move || {
                    if let Some(answer) = dns::respond(&query) {
                        let _ = tx.send(super::udp(dns_ip, dns::PORT, guest, sport, 0, &answer));
                    }
                });
            return;
        }
        if ip.dst == self.net.gateway {
            if let Some(&(fwd, peer)) = self.udp_peers.get(&dport) {
                if self.udp_forwards[fwd].guest_port == sport {
                    let _ = self.udp_forwards[fwd].sock.send_to(data, peer);
                    return;
                }
            }
        }
        let Some(target) = self.net.host_target(ip.dst) else {
            return;
        };
        let flow = match self.udp.entry(sport) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let Ok(sock) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else {
                    return;
                };
                if sock.set_nonblocking(true).is_err() {
                    return;
                }
                e.insert(UdpFlow {
                    sock,
                    last: Instant::now(),
                })
            }
        };
        flow.last = Instant::now();
        if let Err(e) = flow.sock.send_to(data, (target, dport)) {
            log::debug!("NAT: UDP to {target}:{dport}: {e}");
        }
    }

    fn dhcp(&mut self, msg: &[u8]) {
        let lease = dhcp::Lease {
            client: self.net.guest,
            server: self.net.gateway,
            dns: self.net.dns,
            netmask: Ipv4Addr::new(255, 255, 255, 0),
            seconds: 86400,
        };
        if let Some(r) = dhcp::reply(msg, &lease) {
            log::debug!("NAT {}: DHCP reply, guest {}", self.index, self.net.guest);
            let id = self.next_id();
            let packet = super::udp(
                self.net.gateway,
                dhcp::SERVER_PORT,
                Ipv4Addr::BROADCAST,
                dhcp::CLIENT_PORT,
                id,
                &r,
            );
            let f = ethernet(BROADCAST_MAC, self.net.gateway_mac, ETH_IPV4, &packet);
            self.send_frame(&f);
        }
    }

    fn tcp_from_guest(&mut self, ip: &Ipv4) {
        let p = ip.payload;
        if p.len() < 20 {
            return;
        }
        let key = Key {
            guest_port: u16::from_be_bytes([p[0], p[1]]),
            remote: ip.dst,
            remote_port: u16::from_be_bytes([p[2], p[3]]),
        };
        let flags = p[13];
        let (syn, ack, rst) = (flags & 0x02 != 0, flags & 0x10 != 0, flags & 0x04 != 0);
        if self.tcp.contains_key(&key) || !(syn && !ack) {
            // Known connection, or a stray segment smoltcp answers with RST.
            if !rst || self.tcp.contains_key(&key) {
                self.link.rx.push_back(ip.packet.to_vec());
            }
            return;
        }
        if self.pending.contains_key(&key) {
            return; // a retransmitted SYN while the host connects
        }
        let Some(target) = self.net.host_target(ip.dst) else {
            self.refuse(ip);
            return;
        };
        self.pending.insert(key, ip.packet.to_vec());
        let tx = self.connected_tx.clone();
        let addr = SocketAddr::from((target, key.remote_port));
        let _ = std::thread::Builder::new()
            .name("cardbox-connect".into())
            .spawn(move || {
                let r = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT);
                let _ = tx.send((key, r));
            });
    }

    /// Answers a guest SYN with a reset (connection refused).
    fn refuse(&mut self, ip: &Ipv4) {
        let p = ip.payload;
        if p.len() < 20 {
            return;
        }
        let seq = u32::from_be_bytes(p[4..8].try_into().unwrap());
        let id = self.next_id();
        let rst = super::tcp(
            ip.dst,
            u16::from_be_bytes([p[2], p[3]]),
            ip.src,
            u16::from_be_bytes([p[0], p[1]]),
            0,
            seq.wrapping_add(1),
            0x14, // RST ACK
            id,
        );
        self.send_ip(&rst);
    }

    fn new_socket() -> tcp::Socket<'static> {
        let mut s = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0u8; TCP_BUFFER]),
            tcp::SocketBuffer::new(vec![0u8; TCP_BUFFER]),
        );
        s.set_nagle_enabled(false);
        s.set_ack_delay(None);
        s
    }

    // ---- the event loop's work -------------------------------------------

    /// Does everything that is ready; true if anything happened.
    fn service(&mut self) -> bool {
        let mut active = false;
        active |= self.finish_connects();
        active |= self.accept_forwards();
        active |= self.poll_udp();
        while let Ok(p) = self.dns_rx.try_recv() {
            self.send_ip(&p);
            active = true;
        }
        active |= !self.link.rx.is_empty();
        self.poll_stack();
        active |= self.pump();
        self.poll_stack();
        if self.last_cleanup.elapsed() > Duration::from_secs(1) {
            self.cleanup();
        }
        active
    }

    fn poll_stack(&mut self) {
        let now = self.now();
        self.iface.poll(now, &mut self.link, &mut self.sockets);
        for p in std::mem::take(&mut self.link.tx) {
            self.send_ip(&p);
        }
    }

    fn finish_connects(&mut self) -> bool {
        let mut any = false;
        while let Ok((key, r)) = self.connected_rx.try_recv() {
            any = true;
            let Some(syn) = self.pending.remove(&key) else {
                continue;
            };
            let stream = match r.and_then(|s| {
                s.set_nonblocking(true)?;
                let _ = s.set_nodelay(true);
                Ok(s)
            }) {
                Ok(s) => s,
                Err(e) => {
                    log::debug!(
                        "NAT: connection to {}:{} failed: {e}",
                        key.remote,
                        key.remote_port
                    );
                    if let Some(ip) = parse_ipv4(&syn) {
                        self.refuse(&ip);
                    }
                    continue;
                }
            };
            log::debug!(
                "NAT {}: connected to {}:{}",
                self.index,
                key.remote,
                key.remote_port
            );
            let mut sock = Self::new_socket();
            if sock
                .listen(IpListenEndpoint {
                    addr: Some(IpAddress::Ipv4(key.remote)),
                    port: key.remote_port,
                })
                .is_err()
            {
                continue;
            }
            let handle = self.sockets.add(sock);
            self.tcp.insert(
                key,
                Conn {
                    handle,
                    host: stream,
                    host_eof: false,
                    guest_eof: false,
                    created: Instant::now(),
                },
            );
            // Replay the SYN now that a socket waits for it; one at a time,
            // so that each listener takes its own SYN.
            self.link.rx.push_back(syn);
            self.poll_stack();
        }
        any
    }

    fn accept_forwards(&mut self) -> bool {
        let mut accepted = Vec::new();
        for (l, guest_port) in &self.tcp_listeners {
            while let Ok((s, peer)) = l.accept() {
                log::debug!("NAT: forwarded connection from {peer} to guest port {guest_port}");
                accepted.push((s, *guest_port));
            }
        }
        let any = !accepted.is_empty();
        for (stream, guest_port) in accepted {
            if stream.set_nonblocking(true).is_err() {
                continue;
            }
            let _ = stream.set_nodelay(true);
            let port = self.free_port(guest_port);
            let mut sock = Self::new_socket();
            let cx = self.iface.context();
            if sock
                .connect(
                    cx,
                    (IpAddress::Ipv4(self.net.guest), guest_port),
                    (IpAddress::Ipv4(self.net.gateway), port),
                )
                .is_err()
            {
                continue;
            }
            let handle = self.sockets.add(sock);
            self.tcp.insert(
                Key {
                    guest_port,
                    remote: self.net.gateway,
                    remote_port: port,
                },
                Conn {
                    handle,
                    host: stream,
                    host_eof: false,
                    guest_eof: false,
                    created: Instant::now(),
                },
            );
        }
        any
    }

    /// A gateway port for a forwarded connection to `guest_port`.
    fn free_port(&mut self, guest_port: u16) -> u16 {
        loop {
            let p = self.next_port;
            self.next_port = if p == u16::MAX {
                FORWARD_PORT_BASE
            } else {
                p + 1
            };
            let key = Key {
                guest_port,
                remote: self.net.gateway,
                remote_port: p,
            };
            if !self.tcp.contains_key(&key) && !self.udp_peers.contains_key(&p) {
                return p;
            }
        }
    }

    fn poll_udp(&mut self) -> bool {
        let mut out = Vec::new();
        let mut buf = vec![0u8; 65536];
        for (&guest_port, flow) in &mut self.udp {
            while let Ok((n, peer)) = flow.sock.recv_from(&mut buf) {
                if let SocketAddr::V4(peer) = peer {
                    flow.last = Instant::now();
                    out.push((
                        self.net.guest_view(*peer.ip()),
                        peer.port(),
                        guest_port,
                        buf[..n].to_vec(),
                    ));
                }
            }
        }
        for i in 0..self.udp_forwards.len() {
            while let Ok((n, peer)) = self.udp_forwards[i].sock.recv_from(&mut buf) {
                let existing = self
                    .udp_peers
                    .iter()
                    .find(|(_, (f, p))| *f == i && *p == peer)
                    .map(|(port, _)| *port);
                let port = match existing {
                    Some(p) => p,
                    None => {
                        let p = self.free_port(0);
                        self.udp_peers.insert(p, (i, peer));
                        p
                    }
                };
                out.push((
                    self.net.gateway,
                    port,
                    self.udp_forwards[i].guest_port,
                    buf[..n].to_vec(),
                ));
            }
        }
        let any = !out.is_empty();
        for (src, sport, dport, data) in out {
            let id = self.next_id();
            let packet = super::udp(src, sport, self.net.guest, dport, id, &data);
            self.send_ip(&packet);
        }
        any
    }

    /// Moves data between the guest connections and the host sockets.
    fn pump(&mut self) -> bool {
        let mut active = false;
        let mut dead = Vec::new();
        for (key, c) in &mut self.tcp {
            let s = self.sockets.get_mut::<tcp::Socket>(c.handle);
            // Host to guest.
            while !c.host_eof && s.can_send() {
                let r = s.send(|buf| match c.host.read(buf) {
                    Ok(0) => (0, Ok(0)),
                    Ok(n) => (n, Ok(n)),
                    Err(e) => (0, Err(e)),
                });
                match r {
                    Ok(Ok(0)) => {
                        c.host_eof = true;
                        s.close();
                        active = true;
                    }
                    Ok(Ok(_)) => active = true,
                    Ok(Err(e)) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Ok(Err(e)) if e.kind() == io::ErrorKind::Interrupted => {}
                    Ok(Err(_)) => {
                        s.abort();
                        dead.push(*key);
                        break;
                    }
                    Err(_) => break,
                }
            }
            // Guest to host.
            while s.can_recv() {
                let r = s.recv(|buf| match c.host.write(buf) {
                    Ok(n) => (n, Ok(n)),
                    Err(e) => (0, Err(e)),
                });
                match r {
                    Ok(Ok(0)) => break,
                    Ok(Ok(_)) => active = true,
                    Ok(Err(e)) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Ok(Err(e)) if e.kind() == io::ErrorKind::Interrupted => {}
                    Ok(Err(_)) => {
                        s.abort();
                        dead.push(*key);
                        break;
                    }
                    Err(_) => break,
                }
            }
            use tcp::State as S;
            let state = s.state();
            // The guest finished sending: pass the half-close on.
            if !c.guest_eof
                && !s.can_recv()
                && matches!(
                    state,
                    S::CloseWait | S::LastAck | S::Closing | S::TimeWait | S::Closed
                )
            {
                let _ = c.host.shutdown(Shutdown::Write);
                c.guest_eof = true;
            }
            let never_opened =
                matches!(state, S::Listen | S::SynSent) && c.created.elapsed() > CONNECT_TIMEOUT;
            if matches!(state, S::Closed | S::TimeWait) || never_opened {
                dead.push(*key);
            }
        }
        for key in dead {
            if let Some(c) = self.tcp.remove(&key) {
                self.sockets.remove(c.handle);
                active = true;
            }
        }
        active
    }

    fn cleanup(&mut self) {
        self.last_cleanup = Instant::now();
        self.udp.retain(|_, f| f.last.elapsed() < UDP_IDLE);
        if self.udp_peers.len() > 256 {
            self.udp_peers.clear();
        }
    }
}

/// An echo reply from `src` to `dst` answering the request whose header
/// (type, code, checksum, identifier, sequence) is `request`.
fn echo_reply(src: Ipv4Addr, dst: Ipv4Addr, ip_id: u16, request: &[u8], data: &[u8]) -> Vec<u8> {
    let mut reply = Vec::with_capacity(8 + data.len());
    reply.extend_from_slice(&[0, 0, 0, 0]);
    reply.extend_from_slice(&request[4..8]);
    reply.extend_from_slice(data);
    let sum = finish(sum16(&reply));
    reply[2..4].copy_from_slice(&sum.to_be_bytes());
    super::ipv4(src, dst, PROTO_ICMP, ip_id, &reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    const GUEST_MAC: [u8; 6] = [0x52, 0x54, 0, 0x12, 0x34, 0x56];

    struct Harness {
        to_nat: Sender<Vec<u8>>,
        from_nat: Arc<Mutex<VecDeque<Vec<u8>>>>,
        net: Network,
    }

    impl Harness {
        fn new(forwards: Vec<PortForward>) -> Self {
            let (to_nat, rx) = mpsc::channel();
            let from_nat = Arc::new(Mutex::new(VecDeque::new()));
            let q = from_nat.clone();
            spawn(
                NatConfig {
                    index: 0,
                    guest_mac: GUEST_MAC,
                    forwards,
                    guest_ip: None,
                    subnet: None,
                },
                rx,
                Box::new(move |f: &[u8]| {
                    q.lock().unwrap().push_back(f.to_vec());
                    true
                }),
            )
            .unwrap();
            Harness {
                to_nat,
                from_nat,
                net: Network::new(0),
            }
        }

        fn send_ip(&self, packet: &[u8]) {
            let f = ethernet(self.net.gateway_mac, GUEST_MAC, ETH_IPV4, packet);
            self.to_nat.send(f).unwrap();
        }

        /// Waits for an IPv4 packet matching `pred`.
        fn expect(&self, what: &str, pred: impl Fn(&Ipv4) -> bool) -> Vec<u8> {
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                let f = self.from_nat.lock().unwrap().pop_front();
                match f {
                    Some(f) if f.len() > 14 && f[12..14] == [8, 0] => {
                        if let Some(ip) = parse_ipv4(&f[14..]) {
                            assert!(
                                super::super::transport_checksum_ok(&ip) || ip.proto == PROTO_ICMP
                            );
                            if pred(&ip) {
                                return f[14..].to_vec();
                            }
                        }
                    }
                    Some(_) => {}
                    None => std::thread::sleep(Duration::from_millis(2)),
                }
            }
            panic!("timed out waiting for {what}");
        }
    }

    fn tcp_seg(
        net: &Network,
        sport: u16,
        dst: Ipv4Addr,
        dport: u16,
        seq: u32,
        ack: u32,
        flags: u8,
        data: &[u8],
    ) -> Vec<u8> {
        let mut t = super::super::tcp(net.guest, sport, dst, dport, seq, ack, flags, 1);
        // Add a window and the payload, then fix lengths and checksums.
        t[20 + 14..20 + 16].copy_from_slice(&65535u16.to_be_bytes());
        t.extend_from_slice(data);
        let total = t.len() as u16;
        t[2..4].copy_from_slice(&total.to_be_bytes());
        t[10..12].fill(0);
        let s = finish(sum16(&t[..20]));
        t[10..12].copy_from_slice(&s.to_be_bytes());
        t[36..38].fill(0);
        let ph = sum16(&net.guest.octets()) + sum16(&dst.octets()) + 6 + (t.len() - 20) as u32;
        let s = finish(ph + sum16(&t[20..]));
        t[36..38].copy_from_slice(&s.to_be_bytes());
        t
    }

    #[test]
    fn arp_dhcp_dns_and_ping() {
        let h = Harness::new(vec![]);
        // ARP for the gateway.
        let mut arp = vec![0, 1, 8, 0, 6, 4, 0, 1];
        arp.extend_from_slice(&GUEST_MAC);
        arp.extend_from_slice(&[10, 0, 2, 15, 0, 0, 0, 0, 0, 0, 10, 0, 2, 2]);
        h.to_nat
            .send(ethernet(BROADCAST_MAC, GUEST_MAC, ETH_ARP, &arp))
            .unwrap();
        // DHCP discover.
        let mut d = vec![0u8; 240];
        d[0] = 1;
        d[1] = 1;
        d[2] = 6;
        d[4..8].copy_from_slice(&[9, 9, 9, 9]);
        d[28..34].copy_from_slice(&GUEST_MAC);
        d[236..240].copy_from_slice(&[99, 130, 83, 99]);
        d.extend_from_slice(&[53, 1, 1, 255]);
        h.send_ip(&super::super::udp(
            Ipv4Addr::UNSPECIFIED,
            68,
            Ipv4Addr::BROADCAST,
            67,
            1,
            &d,
        ));
        let offer = h.expect("DHCP offer", |ip| {
            ip.proto == PROTO_UDP && ip.payload[2..4] == 68u16.to_be_bytes()
        });
        let offer = parse_ipv4(&offer).unwrap();
        assert_eq!(&offer.payload[8 + 16..8 + 20], &[10, 0, 2, 15]);
        // DNS: localhost through the host resolver.
        let mut q = vec![0xAB, 0xCD, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 9];
        q.extend_from_slice(b"localhost");
        q.extend_from_slice(&[0, 0, 1, 0, 1]);
        h.send_ip(&super::super::udp(h.net.guest, 5353, h.net.dns, 53, 2, &q));
        let r = h.expect("DNS answer", |ip| {
            ip.proto == PROTO_UDP && ip.src == h.net.dns
        });
        assert_eq!(&r[r.len() - 4..], &[127, 0, 0, 1]);
        // Ping the gateway.
        let mut echo = vec![8, 0, 0, 0, 0, 1, 0, 1, b'x'];
        let s = finish(sum16(&echo));
        echo[2..4].copy_from_slice(&s.to_be_bytes());
        h.send_ip(&super::super::ipv4(
            h.net.guest,
            h.net.gateway,
            PROTO_ICMP,
            3,
            &echo,
        ));
        h.expect("echo reply", |ip| {
            ip.proto == PROTO_ICMP && ip.payload[0] == 0
        });
    }

    #[test]
    fn udp_through_the_gateway() {
        let h = Harness::new(vec![]);
        let server = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = server.local_addr().unwrap().port();
        h.send_ip(&super::super::udp(
            h.net.guest,
            4000,
            h.net.gateway,
            port,
            1,
            b"hi",
        ));
        let mut buf = [0u8; 16];
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (n, peer) = server.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"hi");
        server.send_to(b"back", peer).unwrap();
        let r = h.expect("UDP reply", |ip| {
            ip.proto == PROTO_UDP && ip.src == h.net.gateway
        });
        assert_eq!(&r[28..], b"back");
    }

    #[test]
    fn tcp_connection_through_the_gateway() {
        let h = Harness::new(vec![]);
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = server.local_addr().unwrap().port();
        let gw = h.net.gateway;
        h.send_ip(&tcp_seg(&h.net, 40000, gw, port, 100, 0, 0x02, b""));
        let (mut conn, _) = server.accept().unwrap();
        let synack = h.expect("SYN-ACK", |ip| {
            ip.proto == PROTO_TCP && ip.payload[13] & 0x12 == 0x12
        });
        let ip = parse_ipv4(&synack).unwrap();
        let their_seq = u32::from_be_bytes(ip.payload[4..8].try_into().unwrap());
        let ack = u32::from_be_bytes(ip.payload[8..12].try_into().unwrap());
        assert_eq!(ack, 101);
        h.send_ip(&tcp_seg(
            &h.net,
            40000,
            gw,
            port,
            101,
            their_seq + 1,
            0x10,
            b"",
        ));
        h.send_ip(&tcp_seg(
            &h.net,
            40000,
            gw,
            port,
            101,
            their_seq + 1,
            0x18,
            b"GET",
        ));
        let mut buf = [0u8; 3];
        conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        conn.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"GET");
        conn.write_all(b"OK").unwrap();
        let data = h.expect("data from the host", |ip| {
            ip.proto == PROTO_TCP && ip.payload.len() > 20
        });
        let ip = parse_ipv4(&data).unwrap();
        let off = (ip.payload[12] >> 4) as usize * 4;
        assert_eq!(&ip.payload[off..], b"OK");
        // A closed port is refused with a reset.
        drop(server);
        h.send_ip(&tcp_seg(&h.net, 40001, gw, port, 500, 0, 0x02, b""));
        h.expect("RST", |ip| {
            ip.proto == PROTO_TCP
                && ip.payload[13] & 0x04 != 0
                && ip.payload[2..4] == 40001u16.to_be_bytes()
        });
    }

    #[test]
    fn tcp_port_forwarding() {
        let probe = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let host_port = probe.local_addr().unwrap().port();
        drop(probe);
        let h = Harness::new(vec![PortForward {
            protocol: Protocol::Tcp,
            host_port,
            guest_port: 22,
        }]);
        std::thread::sleep(Duration::from_millis(50));
        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, host_port)).unwrap();
        // The guest sees a SYN from the gateway to port 22.
        let syn = h.expect("forwarded SYN", |ip| {
            ip.proto == PROTO_TCP
                && ip.payload[13] & 0x12 == 0x02
                && ip.payload[2..4] == 22u16.to_be_bytes()
        });
        let ip = parse_ipv4(&syn).unwrap();
        assert_eq!((ip.src, ip.dst), (h.net.gateway, h.net.guest));
        let gw_port = u16::from_be_bytes([ip.payload[0], ip.payload[1]]);
        let seq = u32::from_be_bytes(ip.payload[4..8].try_into().unwrap());
        // SYN-ACK from the guest's port 22, then data.
        let reply = |seq_g: u32, ack: u32, flags: u8, data: &[u8]| {
            let mut t = tcp_seg(&h.net, 22, h.net.gateway, gw_port, seq_g, ack, flags, data);
            let _ = &mut t;
            t
        };
        h.send_ip(&reply(7000, seq + 1, 0x12, b""));
        h.expect("ACK of the handshake", |ip| {
            ip.proto == PROTO_TCP && ip.payload[13] & 0x10 != 0
        });
        h.send_ip(&reply(7001, seq + 1, 0x18, b"SSH-2.0"));
        let mut buf = [0u8; 7];
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"SSH-2.0");
    }
}
