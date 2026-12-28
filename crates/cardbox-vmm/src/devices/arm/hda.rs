//! The HD Audio card of the PC on ARM machines: its interrupt pin is a line
//! of the GIC, for the driver of Windows, or a message (MSI).

use crate::audio::AudioPipes;
use crate::devices::MmioDevice;
use crate::devices::chipset::ChipsetHandle;
use crate::devices::hda::{self, Hda};
use crate::devices::ioapic::{ApicMessage, ApicSink, LocalApic};
use crate::devices::pci::{BarSink, PciFunction, PciIrq, PirqRouting, pci_irq};
use crate::memory::GuestMemory;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

pub const MMIO_SIZE: u64 = hda::MMIO_SIZE;

/// Of the pin inside its own small chipset; the guest never sees it.
const VECTOR: u8 = 0x40;
const LEVEL: u32 = 1 << 15;

/// Passes the interrupts of the pin on, as the guest wants them.
struct Interrupts {
    /// Message control and data, as the guest wrote them.
    control: Arc<AtomicU32>,
    data: Arc<AtomicU32>,
    sink: ApicSink,
    line: Box<dyn Fn(bool) + Send + Sync>,
    /// The pin is asserted.
    asserted: AtomicBool,
}

impl Interrupts {
    fn messages(&self) -> bool {
        self.control.load(Ordering::Relaxed) & 1 != 0
    }
}

impl LocalApic for Interrupts {
    fn deliver(&self, _: ApicMessage) {
        self.asserted.store(true, Ordering::Relaxed);
        if !self.messages() {
            (self.line)(true);
            return;
        }
        let data = self.data.load(Ordering::Relaxed);
        self.sink.deliver(ApicMessage {
            vector: data as u8,
            delivery_mode: (data >> 8) as u8 & 7,
            destination: 0,
            logical: false,
            level_triggered: false,
        });
    }
}

pub struct ArmHda {
    card: Hda,
    /// Holds the I/O APIC the pin of the card is connected to.
    chipset: ChipsetHandle,
    interrupts: Arc<Interrupts>,
}

/// The PCI function of slot `dev` and its registers. `line` drives the
/// interrupt pin.
pub fn hda(
    mem: Arc<GuestMemory>,
    dev: u8,
    bar: BarSink,
    sink: ApicSink,
    line: Box<dyn Fn(bool) + Send + Sync>,
    pipes: Arc<AudioPipes>,
    mic: bool,
) -> (PciFunction, ArmHda) {
    let mut f = hda::pci_function(bar);
    // Drivers use registers of Intel's cards at 0x40-0x4F, where the first
    // capability goes: a vendor's own one, with "HD Audio mode" set, fills it.
    f.add_capability(0x09, &[0x10; 14]);
    let mut message = [0; 12];
    message[0] = 0x80; // 64-bit addresses
    let at = f.add_capability(0x05, &message);
    f.allow_writes(at + 2, 1); // enable
    f.allow_writes(at + 4, 0xFC);
    for n in 5..14 {
        f.allow_writes(at + n, 0xFF);
    }
    let interrupts = Arc::new(Interrupts {
        control: Arc::default(),
        data: Arc::default(),
        sink,
        line,
        asserted: AtomicBool::new(false),
    });
    f.mirror16(at + 2, interrupts.control.clone());
    f.mirror16(at + 12, interrupts.data.clone());

    let chipset = ChipsetHandle::new();
    chipset.attach_ioapic(interrupts.clone());
    if let Some(io) = &mut chipset.lock().ioapic {
        io.mmio_write(0x00, 0x10 + 2 * pci_irq(dev, 0) as u32);
        io.mmio_write(0x10, LEVEL | VECTOR as u32);
    }
    let irq = PciIrq::new(PirqRouting::default(), chipset.clone(), dev, 0);
    let card = Hda::new(mem, irq, pipes, mic, Arc::default());
    let hda = ArmHda {
        card,
        chipset,
        interrupts,
    };
    (f, hda)
}

impl MmioDevice for ArmHda {
    fn mmio_read(&mut self, offset: u64, data: &mut [u8]) {
        self.card.mmio_read(offset, data);
    }

    /// The guest's handler writes to the registers to clear what it served.
    /// If something else still waits, another message must follow.
    fn mmio_write(&mut self, offset: u64, data: &[u8]) {
        self.card.mmio_write(offset, data);
        // The lock keeps the thread of the card from raising the pin meanwhile.
        let mut chipset = self.chipset.lock();
        let was = self.interrupts.asserted.swap(false, Ordering::Relaxed);
        if let Some(io) = &mut chipset.ioapic {
            io.eoi(VECTOR); // delivers again if the pin is still asserted
        }
        if was && !self.interrupts.asserted.load(Ordering::Relaxed) {
            (self.interrupts.line)(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::PortDevice;
    use crate::devices::pci::PciBus;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Sent(Mutex<Vec<(u8, u8)>>);
    impl LocalApic for Sent {
        fn deliver(&self, m: ApicMessage) {
            self.0.lock().unwrap().push((m.vector, m.delivery_mode));
        }
    }

    #[test]
    fn interrupts_are_messages() {
        let mem = Arc::new(GuestMemory::new(1).unwrap());
        let sent = Arc::new(Sent::default());
        let bar = Arc::new(|_| {});
        let line = Arc::new(AtomicBool::new(false));
        let set = line.clone();
        let set = Box::new(move |v| set.store(v, Ordering::Relaxed));
        let (f, mut card) = hda(mem, 18, bar, sent.clone(), set, Arc::default(), false);
        let mut bus = PciBus::new(vec![(18, 0, f)], Arc::default());
        let mut config = |off: u32, value: Option<u16>| {
            bus.write(0, 4, 0x8000_0000 | 18 << 11 | off & !3);
            if let Some(v) = value {
                bus.write(4 + (off & 3) as u16, 2, v as u32);
            }
            bus.read(4 + (off & 3) as u16, 2) as u16
        };
        assert_eq!(config(0x34, None), 0x40);
        assert_eq!(config(0x40, None) & 0xFF, 0x09);
        assert_eq!(config(0x50, None), 0x05);
        config(0x5C, Some(0x0145));

        // An answer of the codec raises an interrupt: the immediate command
        // registers do not, so the ring is used.
        let write = |card: &mut ArmHda, at: u64, v: u32| card.mmio_write(at, &v.to_le_bytes());
        write(&mut card, 0x08, 1); // out of reset
        write(&mut card, 0x20, 1 << 31 | 1 << 30);
        let ask = |card: &mut ArmHda, n: u16| {
            card.mmio_write(0x48, &n.to_le_bytes());
        };
        write(&mut card, 0x40, 0x1000);
        write(&mut card, 0x50, 0x2000);
        card.mmio_write(0x5A, &1u16.to_le_bytes());
        card.mmio_write(0x4C, &[2]);
        card.mmio_write(0x5C, &[3]);
        ask(&mut card, 1);
        assert!(sent.0.lock().unwrap().is_empty(), "messages are off");
        assert!(line.load(Ordering::Relaxed), "the pin is used");
        card.mmio_write(0x5D, &[1]);
        assert!(!line.load(Ordering::Relaxed), "served");
        ask(&mut card, 2);

        // Turned on: the next register written finds the interrupt waiting.
        config(0x52, Some(1));
        card.mmio_write(0x5C, &[3]);
        let first = sent.0.lock().unwrap().len();
        assert!(first > 0);
        line.store(false, Ordering::Relaxed);
        assert_eq!(sent.0.lock().unwrap()[0], (0x45, 1));
        // Served: silence until the next answer.
        card.mmio_write(0x5D, &[1]);
        let served = sent.0.lock().unwrap().len();
        card.mmio_write(0x5C, &[3]);
        assert_eq!(sent.0.lock().unwrap().len(), served);
        ask(&mut card, 3);
        assert!(sent.0.lock().unwrap().len() > served);
    }
}
