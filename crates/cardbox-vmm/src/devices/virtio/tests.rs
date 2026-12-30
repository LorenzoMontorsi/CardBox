use super::blk::*;
use super::net::*;
use super::queue::*;
use super::*;
use crate::devices::PortDevice;
use crate::devices::chipset::ChipsetHandle;
use crate::devices::ioapic::{ApicMessage, LocalApic};
use crate::devices::pci::PirqRouting;
use cardbox_core::disk::{DiskFormat, create_disk};
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;

const RING: u64 = 0x10000; // PFN 0x10
const BUF: u64 = 0x40000;

fn pin() -> PciIrq {
    PciIrq::new(PirqRouting::default(), ChipsetHandle::new(), 8, 0)
}

fn bars() -> Bars {
    Bars {
        io: Arc::default(),
        mmio: Arc::new(|_| {}),
    }
}

/// Driver side of one queue at `ring`.
struct Driver {
    ring: u64,
    avail_idx: u16,
    used_seen: u16,
    next_desc: u16,
    size: u16,
}

impl Driver {
    fn new(ring: u64) -> Self {
        Self::with_size(ring, LEGACY_QUEUE_SIZE)
    }

    fn with_size(ring: u64, size: u16) -> Self {
        Driver {
            ring,
            size,
            avail_idx: 0,
            used_seen: 0,
            next_desc: 0,
        }
    }

    fn avail(&self) -> u64 {
        self.ring + 16 * self.size as u64
    }

    /// In the page after the available ring, as the legacy interface wants.
    fn used_ring(&self) -> u64 {
        (self.avail() + 6 + 2 * self.size as u64 + 4095) & !4095
    }

    /// Posts a chain of (addr, len, writable) buffers.
    fn post(&mut self, mem: &GuestMemory, bufs: &[(u64, u32, bool)]) {
        let head = self.next_desc;
        for (i, &(addr, len, w)) in bufs.iter().enumerate() {
            let idx = self.next_desc;
            self.next_desc = (self.next_desc + 1) % self.size;
            let mut d = [0u8; 16];
            d[0..8].copy_from_slice(&addr.to_le_bytes());
            d[8..12].copy_from_slice(&len.to_le_bytes());
            let mut flags = if w { DESC_WRITE } else { 0 };
            if i + 1 < bufs.len() {
                flags |= DESC_NEXT;
            }
            d[12..14].copy_from_slice(&flags.to_le_bytes());
            d[14..16].copy_from_slice(&self.next_desc.to_le_bytes());
            mem.write(self.ring + 16 * idx as u64, &d);
        }
        let avail = self.avail();
        mem.write(
            avail + 4 + 2 * (self.avail_idx % self.size) as u64,
            &head.to_le_bytes(),
        );
        self.avail_idx = self.avail_idx.wrapping_add(1);
        mem.write(avail + 2, &self.avail_idx.to_le_bytes());
    }

    /// The next used entry: (head, len).
    fn used(&mut self, mem: &GuestMemory) -> Option<(u32, u32)> {
        let used = self.used_ring();
        let mut b = [0u8; 2];
        mem.read(used + 2, &mut b);
        if u16::from_le_bytes(b) == self.used_seen {
            return None;
        }
        let mut e = [0u8; 8];
        mem.read(used + 4 + 8 * (self.used_seen % self.size) as u64, &mut e);
        self.used_seen += 1;
        Some((
            u32::from_le_bytes(e[0..4].try_into().unwrap()),
            u32::from_le_bytes(e[4..8].try_into().unwrap()),
        ))
    }
}

fn setup_queue<P: PortDevice>(dev: &mut P, q: u16, ring: u64) {
    dev.write(0x0E, 2, q as u32);
    assert_eq!(dev.read(0x0C, 2), LEGACY_QUEUE_SIZE as u32);
    dev.write(0x08, 4, (ring >> 12) as u32);
}

#[test]
fn blk_write_read_flush_and_id() {
    let dir = tempfile::tempdir().unwrap();
    let disk = create_disk(&dir.path().join("d.img"), 1 << 20, DiskFormat::Raw).unwrap();
    let mem = Arc::new(GuestMemory::new(4).unwrap());
    let mut dev = VirtioBlk::new(
        mem.clone(),
        blk_pci_function(bars(), pin(), None).1,
        disk,
        "CBTEST",
    );
    assert_eq!(dev.read(0x14, 4), 2048); // capacity, low half
    assert_ne!(dev.read(0x00, 4) as u64 & BLK_F_FLUSH, 0);
    setup_queue(&mut dev, 0, RING);
    dev.write(0x12, 1, 7);
    let mut drv = Driver::new(RING);
    let header = |kind: u32, sector: u64| {
        let mut h = [0u8; 16];
        h[0..4].copy_from_slice(&kind.to_le_bytes());
        h[8..16].copy_from_slice(&sector.to_le_bytes());
        h
    };
    let (hdr, data, status) = (BUF, BUF + 0x100, BUF + 0x2000);
    let pattern: Vec<u8> = (0..1024).map(|i| (i % 251) as u8).collect();
    mem.write(hdr, &header(BLK_T_OUT, 10));
    mem.write(data, &pattern);
    drv.post(
        &mem,
        &[(hdr, 16, false), (data, 1024, false), (status, 1, true)],
    );
    dev.write(0x10, 2, 0);
    dev.flush();
    assert_eq!(drv.used(&mem), Some((0, 1)));
    let mut s = [9u8];
    mem.read(status, &mut s);
    assert_eq!(s[0], BLK_S_OK);
    assert_eq!(dev.read(0x13, 1), 1); // ISR: queue interrupt, then cleared
    assert_eq!(dev.read(0x13, 1), 0);

    mem.write(data, &[0u8; 1024]);
    mem.write(hdr, &header(BLK_T_IN, 10));
    drv.post(
        &mem,
        &[(hdr, 16, false), (data, 1024, true), (status, 1, true)],
    );
    dev.write(0x10, 2, 0);
    dev.flush();
    assert_eq!(drv.used(&mem).unwrap().1, 1025);
    let mut back = vec![0u8; 1024];
    mem.read(data, &mut back);
    assert_eq!(back, pattern);

    mem.write(hdr, &header(BLK_T_IN, 2047));
    drv.post(
        &mem,
        &[(hdr, 16, false), (data, 1024, true), (status, 1, true)],
    );
    dev.write(0x10, 2, 0);
    dev.flush();
    drv.used(&mem).unwrap();
    mem.read(status, &mut s);
    assert_eq!(s[0], BLK_S_IOERR);

    mem.write(hdr, &header(BLK_T_GET_ID, 0));
    drv.post(
        &mem,
        &[(hdr, 16, false), (data, 20, true), (status, 1, true)],
    );
    dev.write(0x10, 2, 0);
    dev.flush();
    drv.used(&mem).unwrap();
    let mut id = [0u8; 6];
    mem.read(data, &mut id);
    assert_eq!(&id, b"CBTEST");

    dev.write(0x12, 1, 0); // reset
    assert_eq!(dev.read(0x08, 4), 0);
}

#[test]
fn net_transmit_with_checksum_and_receive() {
    let mem = Arc::new(GuestMemory::new(4).unwrap());
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let mac = [0x52, 0x54, 0, 1, 2, 3];
    let mut dev = VirtioNet::new(
        mem.clone(),
        net_pci_function(bars(), pin(), None).1,
        mac,
        true,
        Box::new(move |f: &[u8]| {
            let _ = tx.send(f.to_vec());
        }),
    );
    assert_eq!(dev.read(0x14, 4), u32::from_le_bytes([0x52, 0x54, 0, 1]));
    assert_eq!(dev.read(0x1A, 2), 1); // link up
    let (rx_ring, tx_ring) = (RING, RING + 0x10000);
    setup_queue(&mut dev, 0, rx_ring);
    setup_queue(&mut dev, 1, tx_ring);
    dev.write(0x12, 1, 7);

    // A UDP packet whose checksum the device must fill in.
    let src = std::net::Ipv4Addr::new(10, 0, 2, 15);
    let dst = std::net::Ipv4Addr::new(10, 0, 2, 2);
    let full = crate::net::udp(src, 1234, dst, 53, 1, b"hello");
    let mut ip = full.clone();
    let udp_sum = 20 + 6;
    // Seed with the pseudo-header sum, as a guest does for NEEDS_CSUM.
    let mut pseudo = Vec::new();
    pseudo.extend_from_slice(&src.octets());
    pseudo.extend_from_slice(&dst.octets());
    pseudo.extend_from_slice(&[0, 17]);
    pseudo.extend_from_slice(&((ip.len() - 20) as u16).to_be_bytes());
    let seed = !crate::net::finish(crate::net::sum16(&pseudo));
    ip[udp_sum..udp_sum + 2].copy_from_slice(&seed.to_be_bytes());
    let frame = crate::net::ethernet([0xFF; 6], mac, crate::net::ETH_IPV4, &ip);
    let mut hdr = [0u8; NET_HDR];
    hdr[0] = 1;
    hdr[6..8].copy_from_slice(&(14u16 + 20).to_le_bytes());
    hdr[8..10].copy_from_slice(&6u16.to_le_bytes());
    mem.write(BUF, &hdr);
    mem.write(BUF + 0x100, &frame);
    let mut txd = Driver::new(tx_ring);
    txd.post(
        &mem,
        &[
            (BUF, NET_HDR as u32, false),
            (BUF + 0x100, frame.len() as u32, false),
        ],
    );
    dev.write(0x10, 2, 1);
    let sent = rx.try_recv().unwrap();
    assert_eq!(&sent[14..], &full[..]);
    assert!(txd.used(&mem).is_some());

    // Receive: queued until the driver posts a buffer.
    let h = dev.handle();
    assert!(h.deliver(b"0123456789abcdefFRAME"));
    let mut rxd = Driver::new(rx_ring);
    rxd.post(&mem, &[(BUF + 0x1000, 2048, true)]);
    dev.write(0x10, 2, 0);
    let (_, len) = rxd.used(&mem).unwrap();
    assert_eq!(len as usize, NET_HDR + 21);
    let mut got = vec![0u8; 21];
    mem.read(BUF + 0x1000 + NET_HDR as u64, &mut got);
    assert_eq!(&got, b"0123456789abcdefFRAME");
}

#[derive(Default)]
struct Recorder(Mutex<Vec<ApicMessage>>);

impl LocalApic for Recorder {
    fn deliver(&self, msg: ApicMessage) {
        self.0.lock().unwrap().push(msg);
    }
}

impl Recorder {
    fn vectors(&self) -> Vec<u8> {
        std::mem::take(&mut *self.0.lock().unwrap())
            .iter()
            .map(|m| m.vector)
            .collect()
    }
}

fn read32(dev: &mut dyn MmioDevice, at: u64) -> u32 {
    let mut b = [0u8; 4];
    dev.mmio_read(at, &mut b);
    u32::from_le_bytes(b)
}

/// Sets a device up through the modern interface as a driver does, with
/// `features` and one MSI-X vector (0x40 + queue) per queue.
fn start_modern(dev: &mut dyn MmioDevice, features: u64, rings: &[u64]) {
    dev.mmio_write(0x14, &[0]);
    dev.mmio_write(0x14, &[3]);
    dev.mmio_write(0x00, &1u32.to_le_bytes());
    assert_eq!(read32(dev, 0x04), 1, "VERSION_1");
    for half in 0..2u32 {
        dev.mmio_write(0x08, &half.to_le_bytes());
        dev.mmio_write(0x0C, &((features >> (32 * half)) as u32).to_le_bytes());
    }
    dev.mmio_write(0x14, &[0xB]);
    assert_eq!(read32(dev, 0x14) as u8, 0xB, "features accepted");
    for (i, &ring) in rings.iter().enumerate() {
        let q = i as u16;
        let entry = MSIX_TABLE + 16 * i as u64;
        dev.mmio_write(entry, &0xFEE0_1000u32.to_le_bytes());
        dev.mmio_write(entry + 8, &(0x40 + i as u32).to_le_bytes());
        dev.mmio_write(entry + 12, &0u32.to_le_bytes());
        dev.mmio_write(0x16, &q.to_le_bytes());
        assert_eq!(read32(dev, 0x18) as u16, QUEUE_SIZE);
        dev.mmio_write(0x18, &64u16.to_le_bytes());
        dev.mmio_write(0x1A, &q.to_le_bytes());
        let d = Driver::with_size(ring, 64);
        // Both ways of writing 64 bits.
        dev.mmio_write(0x20, &ring.to_le_bytes());
        dev.mmio_write(0x28, &(d.avail() as u32).to_le_bytes());
        dev.mmio_write(0x2C, &0u32.to_le_bytes());
        dev.mmio_write(0x30, &d.used_ring().to_le_bytes());
        dev.mmio_write(0x1C, &1u16.to_le_bytes());
    }
    dev.mmio_write(0x14, &[0xF]);
}

#[test]
fn capabilities() {
    let sink = Arc::new(Recorder::default());
    let (f, irq) = blk_pci_function(bars(), pin(), Some(sink));
    let mut bus = crate::devices::pci::PciBus::new(vec![(8, 0, f)], Arc::default());
    let mut cfg = |reg: u32, write: Option<u32>| {
        bus.write(0, 4, 0x8000_0000 | 8 << 11 | reg);
        if let Some(v) = write {
            bus.write(4, 4, v);
        }
        bus.read(4, 4)
    };
    assert_ne!(cfg(0x04, None) & 1 << 20, 0, "there is a list");
    let mut at = cfg(0x34, None) & 0xFF;
    let mut kinds = Vec::new();
    while at != 0 {
        let head = cfg(at, None);
        kinds.push((head as u8, if head as u8 == 9 { head >> 24 } else { 0 }));
        if head as u8 == 0x11 {
            assert_eq!(head >> 16, 1, "two vectors");
            assert!(!irq.msix.enabled());
            assert_eq!(cfg(at, Some(0xFFFF_FFFF)), head | 0xC000_0000);
            assert!(irq.msix.enabled());
        } else {
            assert_eq!(cfg(at, Some(0)), head, "read-only");
        }
        at = head >> 8 & 0xFF;
    }
    assert_eq!(kinds, [(0x11, 0), (9, 1), (9, 2), (9, 2), (9, 3), (9, 4)]);
}

/// A blk device with MSI-X on, its interrupts and the control register.
fn modern_blk(
    mem: &Arc<GuestMemory>,
    dir: &std::path::Path,
) -> (VirtioBlk, Arc<Recorder>, Arc<AtomicU32>) {
    let file = dir.join("d.img");
    let disk = match file.exists() {
        true => cardbox_core::disk::open_disk(&file, false).unwrap(),
        false => create_disk(&file, 1 << 20, DiskFormat::Raw).unwrap(),
    };
    let sink = Arc::new(Recorder::default());
    let control = Arc::new(AtomicU32::new(0x8000));
    let irq = Interrupts {
        pin: pin(),
        msix: Msix::new(Some(sink.clone()), control.clone(), 2),
    };
    let dev = VirtioBlk::new(mem.clone(), irq, disk, "CBTEST");
    (dev, sink, control)
}

#[test]
fn modern_blk_with_msix_and_event_index() {
    let dir = tempfile::tempdir().unwrap();
    let mem = Arc::new(GuestMemory::new(4).unwrap());
    let (mut dev, sink, control) = modern_blk(&mem, dir.path());
    let mut bar = dev.mmio();
    assert_eq!(read32(&mut bar, CONFIG), 2048, "capacity");
    // Features the device does not have are refused.
    bar.mmio_write(0x0C, &(1u32 << 27).to_le_bytes());
    bar.mmio_write(0x14, &[0xB]);
    assert_eq!(read32(&mut bar, 0x14) as u8, 0x3);
    start_modern(&mut bar, F_VERSION_1 | F_EVENT_IDX | BLK_F_FLUSH, &[RING]);
    let mut drv = Driver::with_size(RING, 64);
    let used_event = drv.avail() + 4 + 2 * 64;
    let avail_event = drv.used_ring() + 4 + 8 * 64;
    let (hdr, data, status) = (BUF, BUF + 0x100, BUF + 0x2000);
    mem.write(hdr, &[0; 16]);
    mem.write(hdr, &BLK_T_GET_ID.to_le_bytes());
    let chain = [(hdr, 16, false), (data, 20, true), (status, 1, true)];

    drv.post(&mem, &chain);
    dev.write(IO_NOTIFY, 2, 0);
    dev.flush();
    assert!(drv.used(&mem).is_some());
    assert_eq!(sink.vectors(), [0x40], "wanted from index 0 on");
    assert_eq!(dev.read(0x13, 1), 0, "no pin interrupt");
    let mut b = [0u8; 2];
    mem.read(avail_event, &mut b);
    assert_eq!(b, [1, 0], "to be notified at the next one");

    // An interrupt only once index 2 is passed.
    mem.write(used_event, &2u16.to_le_bytes());
    drv.post(&mem, &chain);
    bar.mmio_write(NOTIFY, &[0, 0]);
    dev.flush();
    assert!(sink.vectors().is_empty());
    // Masked: held until the mask goes.
    control.store(0xC000, Ordering::Relaxed);
    drv.post(&mem, &chain);
    dev.write(IO_NOTIFY, 2, 0);
    dev.flush();
    assert!(sink.vectors().is_empty());
    assert_eq!(read32(&mut bar, MSIX_PENDING), 1);

    // The state goes over to another device, the pending interrupt too.
    let mut w = crate::state::StateWriter::new();
    dev.save(&mut w);
    let saved = w.into_bytes();
    drop((dev, bar));
    let (mut dev, sink, _) = modern_blk(&mem, dir.path());
    dev.load(&mut crate::state::StateReader::new(&saved))
        .unwrap();
    mem.write(used_event, &3u16.to_le_bytes());
    drv.post(&mem, &chain);
    dev.write(IO_NOTIFY, 2, 0);
    dev.flush();
    assert_eq!(sink.vectors(), [0x40, 0x40]);
    for _ in 0..3 {
        assert!(drv.used(&mem).is_some());
    }
    assert!(drv.used(&mem).is_none());
    dev.mmio().mmio_write(0x14, &[0]);
    assert_eq!(read32(&mut dev.mmio(), 0x1C), 0, "disabled by the reset");
}

/// A state from before the modern interface: a legacy driver goes on.
#[test]
fn load_old_state() {
    let dir = tempfile::tempdir().unwrap();
    let mem = Arc::new(GuestMemory::new(4).unwrap());
    let (mut dev, _, _) = modern_blk(&mem, dir.path());
    let mut w = crate::state::StateWriter::new();
    w.put(&(BLK_F_FLUSH as u32));
    w.put(&7u8); // status
    w.put(&0u8);
    w.put(&0u16);
    w.put(&((RING >> 12) as u32, 3u16));
    pin().save(&mut w);
    let saved = w.into_bytes();
    dev.load(&mut crate::state::StateReader::new(&saved))
        .unwrap();
    assert_eq!(dev.read(0x08, 4), (RING >> 12) as u32);
    assert_eq!(dev.read(0x12, 1), 7);
    let mut w = crate::state::StateWriter::new();
    dev.save(&mut w);
    assert_eq!(w.into_bytes()[..saved.len()], saved[..]);
}

#[test]
fn modern_net_header() {
    let mem = Arc::new(GuestMemory::new(4).unwrap());
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let sink = Box::new(move |f: &[u8]| tx.send(f.to_vec()).unwrap());
    let irq = net_pci_function(bars(), pin(), None).1;
    let mut dev = VirtioNet::new(mem.clone(), irq, [2, 0, 0, 0, 0, 1], true, sink);
    let (rx_ring, tx_ring) = (RING, RING + 0x10000);
    start_modern(&mut dev, F_VERSION_1, &[rx_ring, tx_ring]);
    mem.write(BUF, &[0; NET_HDR_MODERN]);
    mem.write(BUF + NET_HDR_MODERN as u64, b"FRAME-OUT");
    Driver::with_size(tx_ring, 64).post(&mem, &[(BUF, NET_HDR_MODERN as u32 + 9, false)]);
    PortDevice::write(&mut dev, IO_NOTIFY, 2, 1);
    assert_eq!(rx.try_recv().unwrap(), b"FRAME-OUT");
    assert_eq!(read32(&mut dev, ISR) as u8, 1, "without MSI-X: the pin");
    assert_eq!(read32(&mut dev, ISR) as u8, 0);

    let mut rxd = Driver::with_size(rx_ring, 64);
    rxd.post(&mem, &[(BUF + 0x1000, 2048, true)]);
    assert!(dev.handle().deliver(b"FRAME-IN"));
    assert_eq!(rxd.used(&mem).unwrap().1 as usize, NET_HDR_MODERN + 8);
    let mut got = [0u8; NET_HDR_MODERN + 8];
    mem.read(BUF + 0x1000, &mut got);
    assert_eq!(got[10..12], [1, 0], "one buffer");
    assert_eq!(&got[12..], b"FRAME-IN");
}

#[test]
fn serial_port_of_the_agent() {
    use crate::agent::tests::{message, messages, words};
    use cardbox_core::ClipboardMode;

    const CONTROL_RX: u32 = 2;
    const CONTROL_TX: u32 = 3;
    const RX: u32 = 4;
    const TX: u32 = 5;
    const TIME_RX: u32 = 6;
    let mem = Arc::new(GuestMemory::new(4).unwrap());
    let link = Arc::new(crate::agent::AgentLink::default());
    link.set_mode(ClipboardMode::Bidirectional);
    let new = |link: &Arc<crate::agent::AgentLink>| {
        let irq = console_pci_function(bars(), pin(), None).1;
        VirtioConsole::new(mem.clone(), irq, link.clone())
    };
    let mut dev = new(&link);
    dev.agent(Arc::default()).set_local(true);
    let rings: Vec<u64> = (0..8).map(|q| RING + 0x4000 * q).collect();
    start_modern(&mut dev, F_VERSION_1 | 2, &rings);
    assert_eq!(read32(&mut dev, CONFIG + 4), 4, "ports");
    let mut drivers: Vec<Driver> = rings.iter().map(|&r| Driver::with_size(r, 64)).collect();
    let ring = |dev: &mut VirtioConsole, q: u32| PortDevice::write(dev, IO_NOTIFY, 2, q);
    let write = |dev: &mut VirtioConsole, drivers: &mut [Driver], q: u32, data: &[u8]| {
        mem.write(BUF, data);
        drivers[q as usize].post(&mem, &[(BUF, data.len() as u32, false)]);
        ring(dev, q);
        assert!(drivers[q as usize].used(&mem).is_some());
    };
    let read = |dev: &mut VirtioConsole, drivers: &mut [Driver], q: u32| {
        let at = BUF + 0x10000;
        drivers[q as usize].post(&mem, &[(at, 4096, true)]);
        ring(dev, q);
        let (_, n) = drivers[q as usize].used(&mem)?;
        let mut data = vec![0; n as usize];
        mem.read(at, &mut data);
        Some(data)
    };
    let control = |port: u32, event: u16, value: u16| {
        let mut m = port.to_le_bytes().to_vec();
        m.extend(event.to_le_bytes());
        m.extend(value.to_le_bytes());
        m
    };

    write(&mut dev, &mut drivers, CONTROL_TX, &control(0, 0, 1));
    let add = read(&mut dev, &mut drivers, CONTROL_RX).unwrap();
    assert_eq!(add, control(1, 1, 1), "port 1 exists");
    let add = read(&mut dev, &mut drivers, CONTROL_RX).unwrap();
    assert_eq!(add, control(2, 1, 1), "and port 2");
    write(&mut dev, &mut drivers, CONTROL_TX, &control(1, 3, 1));
    let name = read(&mut dev, &mut drivers, CONTROL_RX).unwrap();
    assert_eq!(&name[8..], crate::agent::PORT_NAME.as_bytes());
    let open = read(&mut dev, &mut drivers, CONTROL_RX).unwrap();
    assert_eq!(open, control(1, 6, 1));

    // The agent opens the port: the two introduce themselves.
    write(&mut dev, &mut drivers, CONTROL_TX, &control(1, 6, 1));
    let hello = read(&mut dev, &mut drivers, RX).unwrap();
    assert_eq!(messages(&hello)[0].0, 6);
    link.offer("dall'host");
    let hello = message(6, &words(&[0, 1 << 5]));
    write(&mut dev, &mut drivers, TX, &hello);
    assert!(link.connected());
    let grab = read(&mut dev, &mut drivers, RX).unwrap();
    assert_eq!(messages(&grab), [(7, words(&[1]))]);

    // The other port tells the time: when it opens, and after a pause.
    write(&mut dev, &mut drivers, CONTROL_TX, &control(2, 3, 1));
    let name = read(&mut dev, &mut drivers, CONTROL_RX).unwrap();
    assert_eq!(&name[8..], super::console::TIME_PORT_NAME.as_bytes());
    let open = read(&mut dev, &mut drivers, CONTROL_RX).unwrap();
    assert_eq!(open, control(2, 6, 1));
    PortDevice::paused_for(&mut dev, Duration::from_secs(9));
    assert!(read(&mut dev, &mut drivers, TIME_RX).is_none(), "not open");
    write(&mut dev, &mut drivers, CONTROL_TX, &control(2, 6, 1));
    let time = |line: Vec<u8>, zone: &str| {
        let line = String::from_utf8(line).unwrap();
        let ms = line.strip_suffix(&format!(" {zone}\n")).expect(&line);
        let now = crate::devices::cmos::shown(zone == "local");
        assert!(now.abs_diff(ms.parse().unwrap()) < 2000, "{line}");
    };
    time(read(&mut dev, &mut drivers, TIME_RX).unwrap(), "local");
    // Of the first two reads, one buffer is left.
    ring(&mut dev, TIME_RX);
    assert!(drivers[TIME_RX as usize].used(&mem).is_none(), "only once");
    PortDevice::paused_for(&mut dev, Duration::from_secs(9));
    let (_, n) = drivers[TIME_RX as usize].used(&mem).unwrap();
    let mut line = vec![0; n as usize];
    mem.read(BUF + 0x10000, &mut line);
    time(line, "local");

    // Half a message, then the state goes over to another machine.
    let ask = message(8, &words(&[1]));
    write(&mut dev, &mut drivers, TX, &ask[..10]);
    let mut w = crate::state::StateWriter::new();
    PortDevice::save(&mut dev, &mut w);
    let link = Arc::new(crate::agent::AgentLink::default());
    link.set_mode(ClipboardMode::ToGuest);
    link.offer("altro");
    let mut dev = new(&link);
    let saved = w.into_bytes();
    // As version 0.4.1 wrote it, without the time.
    let old = &saved[..saved.len() - 1];
    PortDevice::load(&mut dev, &mut crate::state::StateReader::new(old)).unwrap();
    PortDevice::paused_for(&mut dev, Duration::ZERO);
    assert!(read(&mut dev, &mut drivers, TIME_RX).is_none());
    let mut dev = new(&link);
    PortDevice::load(&mut dev, &mut crate::state::StateReader::new(&saved)).unwrap();
    assert!(link.connected());
    PortDevice::paused_for(&mut dev, Duration::ZERO);
    ring(&mut dev, TIME_RX);
    let (_, n) = drivers[TIME_RX as usize].used(&mem).unwrap();
    assert!(n > 10, "the time after the pause");
    write(&mut dev, &mut drivers, TX, &ask[10..]);
    let mut want = words(&[1]);
    want.extend(b"altro");
    let text = read(&mut dev, &mut drivers, RX).unwrap();
    assert_eq!(messages(&text), [(4, want)]);

    // The window passes on a new text by itself, unless paused.
    let paused = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let handle = dev.agent(paused.clone());
    drivers[RX as usize].post(&mem, &[(BUF, 4096, true)]);
    handle.sync();
    assert!(drivers[RX as usize].used(&mem).is_none());
    paused.store(false, Ordering::SeqCst);
    handle.sync();
    assert!(drivers[RX as usize].used(&mem).is_some());
    assert_ne!(read32(&mut dev, ISR) as u8, 0, "with an interrupt");
    dev.mmio_write(0x14, &[0]);
    assert!(!link.connected());
}

#[test]
fn a_file_goes_to_the_guest_through_the_port() {
    use crate::agent::tests::{message, messages, words};
    use cardbox_core::ClipboardMode;

    const CONTROL_TX: u32 = 3;
    const RX: u32 = 4;
    const TX: u32 = 5;
    let mem = Arc::new(GuestMemory::new(4).unwrap());
    let link = Arc::new(crate::agent::AgentLink::default());
    // Files do not need the clipboard to be on.
    link.set_mode(ClipboardMode::Disabled);
    let irq = console_pci_function(bars(), pin(), None).1;
    let mut dev = VirtioConsole::new(mem.clone(), irq, link.clone());
    let rings: Vec<u64> = (0..6).map(|q| RING + 0x4000 * q).collect();
    start_modern(&mut dev, F_VERSION_1 | 2, &rings);
    let mut drivers: Vec<Driver> = rings.iter().map(|&r| Driver::with_size(r, 64)).collect();
    let ring = |dev: &mut VirtioConsole, q: u32| PortDevice::write(dev, IO_NOTIFY, 2, q);
    let write = |dev: &mut VirtioConsole, drivers: &mut [Driver], q: u32, data: &[u8]| {
        mem.write(BUF, data);
        drivers[q as usize].post(&mem, &[(BUF, data.len() as u32, false)]);
        ring(dev, q);
        drivers[q as usize].used(&mem);
    };
    let control = |port: u32, event: u16, value: u16| {
        let mut m = port.to_le_bytes().to_vec();
        m.extend(event.to_le_bytes());
        m.extend(value.to_le_bytes());
        m
    };
    // Reads everything waiting on a queue. Each buffer gets a fresh address,
    // as the device may fill several before they are read (streaming tops them
    // up on other notifies); completed buffers come back in the order posted,
    // so a queue of addresses tells which bytes are which.
    let rx_next = std::cell::Cell::new(BUF + 0x10000);
    let rx_fifo = std::cell::RefCell::new(std::collections::VecDeque::<u64>::new());
    let drain = |dev: &mut VirtioConsole, drivers: &mut [Driver], q: u32| -> Vec<u8> {
        let mut all = Vec::new();
        loop {
            let at = rx_next.get();
            rx_next.set(at + 4096);
            drivers[q as usize].post(&mem, &[(at, 4096, true)]);
            rx_fifo.borrow_mut().push_back(at);
            ring(dev, q);
            let mut progressed = false;
            while let Some((_, n)) = drivers[q as usize].used(&mem) {
                let addr = rx_fifo.borrow_mut().pop_front().unwrap();
                if n > 0 {
                    let mut d = vec![0; n as usize];
                    mem.read(addr, &mut d);
                    all.extend_from_slice(&d);
                    progressed = true;
                }
            }
            if !progressed {
                break;
            }
        }
        all
    };

    // Bring the port up and let the agent connect.
    write(&mut dev, &mut drivers, CONTROL_TX, &control(0, 0, 1));
    write(&mut dev, &mut drivers, CONTROL_TX, &control(1, 3, 1));
    write(&mut dev, &mut drivers, CONTROL_TX, &control(1, 6, 1));
    write(
        &mut dev,
        &mut drivers,
        TX,
        &message(6, &words(&[0, 1 << 5])),
    );
    assert!(link.connected());
    let _ = drain(&mut dev, &mut drivers, RX); // the hello and capabilities

    // A file large enough to cross several receive buffers.
    let bytes: Vec<u8> = (0..10_000u32).map(|i| i as u8).collect();
    link.send_file("relazione.pdf", bytes.clone());
    let handle = dev.agent(Arc::new(std::sync::atomic::AtomicBool::new(false)));
    handle.sync(); // sends the start

    let start = messages(&drain(&mut dev, &mut drivers, RX));
    assert_eq!(start.len(), 1);
    assert_eq!(start[0].0, 10, "file start");
    let meta = std::str::from_utf8(&start[0].1[4..]).unwrap();
    assert!(meta.contains("name=relazione.pdf"), "{meta}");
    assert!(meta.contains("size=10000"), "{meta}");

    // The guest is ready: the bytes stream over, in order.
    write(&mut dev, &mut drivers, TX, &message(11, &words(&[0, 0])));
    let mut got = Vec::new();
    for (kind, d) in messages(&drain(&mut dev, &mut drivers, RX)) {
        assert_eq!(kind, 12, "file data");
        got.extend_from_slice(&d[12..]);
    }
    assert_eq!(got, bytes);
}

#[test]
fn gpu_draws_and_follows_the_window() {
    use super::gpu::*;
    use cardbox_core::Resolution;

    let mem = Arc::new(GuestMemory::new(4).unwrap());
    let size = |width, height| Resolution { width, height };
    let new = || {
        let mut f = crate::devices::pci::std_vga(1 << 20, Arc::new(|_| {}), Arc::new(|_| {}));
        let irq = upgrade_vga(&mut f, Arc::new(|_| {}), pin(), None);
        VirtioGpu::new(mem.clone(), irq, size(1280, 800))
    };
    let mut dev = new();
    let paused = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let screen = dev.handle(paused.clone());
    let rings = [RING, RING + 0x4000];
    start_modern(&mut dev, F_VERSION_1 | 2, &rings);
    let mut drivers = rings.map(|r| Driver::with_size(r, 64));
    let mut run = |dev: &mut VirtioGpu, q: usize, kind: u32, body: &[u32]| -> Vec<u32> {
        let mut c = vec![kind, 1, 7, 0, 0, 0]; // fence 7
        c.extend(body);
        let bytes: Vec<u8> = c.iter().flat_map(|v| v.to_le_bytes()).collect();
        mem.write(BUF, &bytes);
        let answer = BUF + 0x1000;
        drivers[q].post(
            &mem,
            &[(BUF, bytes.len() as u32, false), (answer, 2048, true)],
        );
        dev.mmio_write(NOTIFY, &(q as u32).to_le_bytes());
        let n = loop {
            match drivers[q].used(&mem) {
                Some((_, n)) => break n,
                None => std::thread::yield_now(),
            }
        };
        let mut a = vec![0; n as usize];
        mem.read(answer, &mut a);
        let a: Vec<u32> = a
            .chunks(4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
            .collect();
        assert_eq!(a[1..3], [1, 7], "fence");
        a
    };

    assert_eq!(
        run(&mut dev, 0, GET_DISPLAY_INFO, &[])[6..11],
        [0, 0, 1280, 800, 1]
    );
    assert_eq!(run(&mut dev, 0, GET_EDID, &[0, 0])[6], 128);
    assert_eq!(run(&mut dev, 0, 0x999, &[])[0], 0x1200);

    // A 4x2 image whose memory is in two pieces: 20 and 12 bytes.
    let pixels: Vec<u8> = (0..32).collect();
    mem.write(0x80000, &pixels[..20]);
    mem.write(0x90000, &pixels[20..]);
    assert_eq!(run(&mut dev, 0, CREATE_2D, &[5, 2, 4, 2])[0], OK);
    assert_eq!(run(&mut dev, 0, CREATE_2D, &[6, 2, 9000, 2])[0], 0x1205);
    let backing = [5, 2, 0x80000, 0, 20, 0, 0x90000, 0, 12, 0];
    assert_eq!(run(&mut dev, 0, ATTACH_BACKING, &backing)[0], OK);
    assert_eq!(run(&mut dev, 0, TRANSFER, &[0, 0, 4, 2, 0, 0, 5, 0])[0], OK);
    assert_eq!(
        run(&mut dev, 0, TRANSFER, &[1, 0, 4, 2, 0, 0, 5, 0])[0],
        0x1205
    );
    assert_eq!(screen.frame(), None, "still the VGA");
    assert_eq!(
        run(&mut dev, 0, SET_SCANOUT, &[1, 0, 3, 2, 0, 9])[0],
        ERR_RESOURCE
    );
    assert_eq!(run(&mut dev, 0, SET_SCANOUT, &[1, 0, 3, 2, 0, 5])[0], OK);
    let before = screen.frame().unwrap();
    assert_eq!(run(&mut dev, 0, FLUSH, &[0, 0, 4, 2, 5, 0])[0], OK);
    assert_ne!(screen.frame().unwrap(), before);
    let mut rgb = Vec::new();
    let mode = screen.render(&mut rgb).unwrap();
    assert_eq!((mode.width, mode.height), (3, 2));
    let want = |x: u8| [x + 2, x + 1, x];
    let want: Vec<u8> = [4, 8, 12, 20, 24, 28].into_iter().flat_map(want).collect();
    assert_eq!(rgb, want);

    // A pointer of one pixel, half transparent, over the second one.
    mem.write(0xA0000, &[100, 0, 0, 128]);
    run(&mut dev, 0, CREATE_2D, &[8, 2, 1, 1]);
    run(&mut dev, 0, ATTACH_BACKING, &[8, 1, 0xA0000, 0, 4, 0]);
    run(&mut dev, 0, TRANSFER, &[0, 0, 1, 1, 0, 0, 8, 0]);
    assert_eq!(
        run(&mut dev, 1, UPDATE_CURSOR, &[0, 1, 0, 0, 8, 0, 0, 0])[0],
        OK
    );
    screen.render(&mut rgb).unwrap();
    assert_eq!(rgb[3..6], [4, 4, 103]);

    // The window changes size: the driver hears of it once.
    let events = |dev: &mut VirtioGpu| {
        let mut b = [0; 4];
        dev.mmio_read(CONFIG, &mut b);
        u32::from_le_bytes(b)
    };
    paused.store(true, Ordering::SeqCst);
    assert!(!screen.set_screen(size(1600, 900)));
    paused.store(false, Ordering::SeqCst);
    assert_eq!(events(&mut dev), 0);
    assert!(screen.set_screen(size(1600, 900)));
    assert_eq!(events(&mut dev), 1);
    let mut isr = [0];
    dev.mmio_read(ISR, &mut isr);
    assert_eq!(isr[0] & 2, 2);
    dev.mmio_write(CONFIG + 4, &1u32.to_le_bytes());
    assert_eq!(events(&mut dev), 0);
    assert_eq!(run(&mut dev, 0, GET_DISPLAY_INFO, &[])[8..10], [1600, 900]);

    // The state on another machine: the pixels come from guest memory.
    let mut w = crate::state::StateWriter::new();
    dev.save(&mut w);
    let mut dev = new();
    let screen = dev.handle(paused);
    dev.load(&mut crate::state::StateReader::new(&w.into_bytes()))
        .unwrap();
    let mut again = Vec::new();
    screen.render(&mut again).unwrap();
    assert_eq!(again, rgb);
    assert_eq!(run(&mut dev, 0, GET_DISPLAY_INFO, &[])[8..10], [1600, 900]);

    // A reset gives the screen back to the VGA.
    dev.mmio_write(COMMON + 0x14, &[0]);
    assert_eq!(screen.frame(), None);
}

#[test]
fn fs_serves_requests() {
    let mem = Arc::new(GuestMemory::new(4).unwrap());
    let dir = tempfile::tempdir().unwrap();
    let new = || {
        let (_, irq) = fs_pci_function(Arc::new(|_| {}), pin(), None);
        let folder = cardbox_core::SharedFolder {
            name: "dati".into(),
            path: dir.path().into(),
            read_only: false,
        };
        VirtioFs::new(mem.clone(), irq, vec![folder])
    };
    let mut dev = new();
    let mut tag = [0; 40];
    dev.mmio_read(CONFIG, &mut tag);
    assert_eq!((&tag[..8], tag[36]), (&b"cardbox\0"[..], 1));
    let rings = [RING, RING + 0x4000];
    start_modern(&mut dev, F_VERSION_1, &rings);
    let mut urgent = Driver::with_size(rings[0], 64);
    let mut driver = Driver::with_size(rings[1], 64);
    let answer = BUF + 0x1000;
    let mut look = |dev: &mut VirtioFs| {
        let mut r = Vec::new();
        for v in [45u32, 1, 9, 0, 1, 0, 0, 0, 0, 0] {
            r.extend(v.to_le_bytes());
        }
        r.extend(b"dati\0");
        mem.write(BUF, &r);
        // The header and the name on their own, as Linux does.
        driver.post(
            &mem,
            &[
                (BUF, 40, false),
                (BUF + 40, 5, false),
                (answer, 16, true),
                (answer + 16, 200, true),
            ],
        );
        dev.mmio_write(NOTIFY, &1u32.to_le_bytes());
        loop {
            match driver.used(&mem) {
                Some((_, n)) => break n,
                None => std::thread::yield_now(),
            }
        }
    };
    assert_eq!(look(&mut dev), 16 + 128);
    let mut head = [0; 24];
    mem.read(answer, &mut head);
    assert_eq!(head[..9], [144, 0, 0, 0, 0, 0, 0, 0, 9]);
    assert_eq!(head[16], 2, "the first number after the root");

    // FORGET has no answer.
    let mut r = Vec::new();
    for v in [48u32, 2, 0, 0, 2, 0, 0, 0, 0, 0, 1, 0] {
        r.extend(v.to_le_bytes());
    }
    mem.write(BUF, &r);
    urgent.post(&mem, &[(BUF, 48, false)]);
    dev.mmio_write(NOTIFY, &0u32.to_le_bytes());
    let mut w = crate::state::StateWriter::new();
    dev.save(&mut w); // waits for it
    assert_eq!(urgent.used(&mem).unwrap().1, 0);
    let mut dev = new();
    dev.load(&mut crate::state::StateReader::new(&w.into_bytes()))
        .unwrap();
    look(&mut dev);
    mem.read(answer, &mut head);
    assert_eq!(head[16], 3);
}
