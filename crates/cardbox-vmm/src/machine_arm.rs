//! ARM64 machine for Apple Silicon hosts, in the style of QEMU's `virt`
//! board: RAM at 1 GiB, a PL011 serial port, a GICv3, PSCI and virtio devices
//! on PCI Express. It boots a Linux kernel directly, described by a device tree,
//! or UEFI firmware, which describes it to the guest with ACPI tables.
//!
//! It is a separate machine rather than a wrapper of [`Machine`]
//! (crate::Machine), which is a PC: chipset, port I/O and firmware have no
//! counterpart here. What can be shared (guest memory, the device traits) is.

mod acpi;
mod fdt;
pub mod viewer;

use crate::audio::AudioPipes;
use crate::backend::hvf_arm::{
    ArmBus, ArmExit, ArmKicker, ArmMemory, ArmVcpu, ArmVm, GicLayout, HostPages, host_counter,
    send_msi, set_spi,
};
use crate::devices::MmioDevice;
use crate::devices::arm::fwcfg::{self, FwCfgMmio};
use crate::devices::arm::hda;
use crate::devices::arm::keyboard::{Keyboard, KeyboardHandle};
use crate::devices::arm::nor::NorFlash;
use crate::devices::arm::nvme::{self, nvme};
use crate::devices::arm::pcie::{self, PcieRoot};
use crate::devices::arm::pl011::Pl011;
use crate::devices::arm::pl031::Pl031;
use crate::devices::arm::ramfb::RamFb;
use crate::devices::arm::tpm::{self, ArmTpm};
use crate::devices::arm::usb_cdrom::UsbCdrom;
use crate::devices::arm::usb_net::UsbNet;
use crate::devices::arm::xhci::{self, Speed, XhciHandle};
use crate::devices::ata::Cdrom;
use crate::devices::chipset::ChipsetHandle;
use crate::devices::fwcfg::FwCfg;
use crate::devices::pci::{PciFunction, PciIrq, PirqRouting};
use crate::devices::tpm::Tpm;
use crate::devices::usb::UsbDevice;
use crate::devices::usb::tablet::{Tablet, TabletHandle};
use crate::devices::virtio::{self, GpuHandle, VirtioBlk, VirtioGpu, VirtioNet};
use crate::net::nat::{self, NatConfig};
use crate::{Result, VmmError};
use cardbox_core::Resolution;
use cardbox_core::disk::open_disk;
use fdt::FdtWriter;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Barrier, Condvar, Mutex, MutexGuard, Weak};

/// The flash chips of the firmware: its code, where the processor starts,
/// and its variables.
const CODE_BASE: u64 = 0;
const VARS_BASE: u64 = 0x0400_0000;
const VARS_END: u64 = VARS_BASE + FLASH_SIZE;
/// What the device tree says; the images fill only the beginning.
const FLASH_SIZE: u64 = 0x0400_0000;
const GICD_BASE: u64 = 0x0800_0000;
const GICD_SIZE: u64 = 0x1_0000;
const MSI_BASE: u64 = 0x0802_0000;
const MSI_SIZE: u64 = 0x1_0000;
const UART_BASE: u64 = 0x0900_0000;
const UART_END: u64 = UART_BASE + UART_SIZE;
const UART_SIZE: u64 = 0x1000;
const RTC_BASE: u64 = 0x0901_0000;
const RTC_END: u64 = RTC_BASE + RTC_SIZE;
const RTC_SIZE: u64 = 0x1000;
const FW_CFG_BASE: u64 = 0x0902_0000;
const FW_CFG_END: u64 = FW_CFG_BASE + fwcfg::SIZE;
const TPM_BASE: u64 = 0x0903_0000;
const TPM_END: u64 = TPM_BASE + tpm::SIZE;
/// Apple's redistributor region is 32 MiB, too large for its place on the
/// `virt` board (it would cover the serial port).
const GICR_BASE: u64 = 0x1000_0000;
const PCI_MEMORY_BASE: u64 = 0x2000_0000;
const PCI_IO_BASE: u64 = 0x3EFF_0000;
const PCI_IO_END: u64 = PCI_IO_BASE + pcie::IO_WINDOW_SIZE;
/// The first port the guest may assign: an I/O BAR at 0 counts as unassigned.
/// It is a multiple of all the page sizes a guest may use on Apple Silicon.
const PCI_FIRST_PORT: u32 = 0x4000;
const PCI_ECAM_BASE: u64 = 0x3F00_0000;
const PCI_ECAM_END: u64 = PCI_ECAM_BASE + pcie::ECAM_SIZE;
pub const RAM_BASE: u64 = 0x4000_0000;

/// Shared interrupts are numbered from 32 in the GIC, from 0 in the tree.
const SPI_BASE: u32 = 32;
const UART_SPI: u32 = 1;
const RTC_SPI: u32 = 2;
const AUDIO_SPI: u32 = 3;
/// Interrupt numbers for the messages of PCI devices.
const FIRST_MESSAGE: u32 = 64;
const MESSAGE_COUNT: u32 = 128;

/// The device tree goes first, then the kernel.
const KERNEL_BASE: u64 = RAM_BASE + ALIGN_2M;
const ALIGN_2M: u64 = 2 << 20;

/// PCI slots: the network card, then the disks.
const NET_DEV: u8 = 1;
const GPU_DEV: u8 = 16;
const USB_DEV: u8 = 17;
const AUDIO_DEV: u8 = 18;
const DISK_DEV: u8 = 2;

pub const MAX_CPUS: u8 = 8;
pub const MAX_DISKS: usize = 8;

pub struct ArmDisk {
    pub path: PathBuf,
    /// On a [`ArmDevices::Standard`] machine, a disc in the CD drive: there
    /// can be one.
    pub read_only: bool,
}

/// The devices of the machine.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ArmDevices {
    /// Disks and screen are virtio: the fastest, for Linux.
    #[default]
    Virtio,
    /// Disks are NVMe, CD drive and network card are USB and the screen is the
    /// one of the firmware: for Windows, which has no virtio drivers.
    Standard,
}

pub enum ArmBoot {
    Linux {
        /// An uncompressed ARM64 `Image`.
        kernel: Vec<u8>,
        initrd: Option<Vec<u8>>,
        cmdline: String,
    },
    /// Firmware that finds a boot loader on the disks.
    Uefi {
        code: Vec<u8>,
        /// The variables: read, then updated as the guest changes them.
        vars: PathBuf,
        /// The disks (their positions in `disks`) in the order to try.
        order: Vec<usize>,
    },
}

pub struct ArmConfig {
    pub ram_mb: u32,
    pub cpus: u8,
    pub boot: ArmBoot,
    pub devices: ArmDevices,
    pub disks: Vec<ArmDisk>,
    /// A network card behind the NAT, with this address.
    pub nat: Option<[u8; 6]>,
    /// A video card with a monitor of this size, a keyboard and a pointer.
    pub screen: Option<Resolution>,
    /// A TPM 2.0, only with UEFI: the file that keeps its memory (created if
    /// missing).
    pub tpm: Option<PathBuf>,
    /// A sound card.
    pub audio: Option<ArmAudio>,
    /// The clock shows the local time of the host rather than UTC.
    pub local_clock: bool,
}

#[derive(Clone)]
pub struct ArmAudio {
    pub pipes: Arc<AudioPipes>,
    /// The guest hears the microphone.
    pub microphone: bool,
}

impl ArmConfig {
    /// One processor, 1 GiB of RAM, no disks and no network.
    pub fn new(boot: ArmBoot) -> Self {
        ArmConfig {
            ram_mb: 1024,
            cpus: 1,
            boot,
            devices: ArmDevices::default(),
            disks: Vec::new(),
            nat: None,
            screen: None,
            tpm: None,
            audio: None,
            local_clock: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArmStop {
    PowerOff,
    Reset,
    /// Through an [`ArmStopHandle`].
    Stopped,
}

#[derive(Clone, Copy)]
enum Power {
    Off,
    /// Turned on by another processor: entry point and argument.
    Starting(u64, u64),
    On,
}

struct Cpu {
    kicker: Mutex<Option<ArmKicker>>,
    power: Mutex<Power>,
    changed: Condvar,
}

struct Shared {
    uart: Mutex<Pl011>,
    rtc: Mutex<Pl031>,
    vars: Option<Mutex<NorFlash>>,
    fw_cfg: Option<Mutex<FwCfgMmio>>,
    tpm: Option<Mutex<ArmTpm>>,
    pci: PcieRoot,
    screen: Option<ArmScreen>,
    cpus: Vec<Cpu>,
    stop: AtomicBool,
    result: Mutex<Option<Result<ArmStop>>>,
}

impl Shared {
    fn stopping(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Stops every processor; the first result counts.
    fn finish(&self, result: Result<ArmStop>) {
        self.result.lock().unwrap().get_or_insert(result);
        self.stop.store(true, Ordering::SeqCst);
        for cpu in &self.cpus {
            // Under the lock, or a processor about to wait would miss it.
            let _power = cpu.power.lock().unwrap();
            cpu.changed.notify_all();
            if let Some(k) = &*cpu.kicker.lock().unwrap() {
                k.kick();
            }
        }
    }

    fn uart(&self) -> MutexGuard<'_, Pl011> {
        self.uart.lock().unwrap()
    }
}

/// The keyboard side of the serial console.
#[derive(Clone)]
pub struct ArmSerialInput(Weak<Shared>);

impl ArmSerialInput {
    /// Discarded once the machine is gone.
    pub fn send(&self, data: &[u8]) {
        if let Some(s) = self.0.upgrade() {
            s.uart().receive(data);
        }
    }
}

#[derive(Clone)]
pub struct ArmStopHandle(Weak<Shared>);

impl ArmStopHandle {
    pub fn stop(&self) {
        if let Some(s) = self.0.upgrade() {
            s.finish(Ok(ArmStop::Stopped));
        }
    }
}

pub struct ArmMachine {
    // Dropped first: the devices use the VM.
    shared: Arc<Shared>,
    vm: ArmVm,
}

impl ArmMachine {
    /// `console` receives what the guest writes to its serial port.
    pub fn new(config: &ArmConfig, console: Box<dyn Write + Send>) -> Result<Self> {
        if !(1..=MAX_CPUS).contains(&config.cpus) || config.disks.len() > MAX_DISKS {
            return Err(VmmError::Backend(format!(
                "an ARM machine has 1 to {MAX_CPUS} processors and up to {MAX_DISKS} disks"
            )));
        }
        let standard = config.devices == ArmDevices::Standard;
        if standard && config.disks.iter().filter(|d| d.read_only).count() > 1 {
            return Err(VmmError::Backend("there is only one CD drive".into()));
        }
        let mem = ArmMemory::new(RAM_BASE, (config.ram_mb as u64) << 20)?;
        let (entry, initrd) = match &config.boot {
            ArmBoot::Linux { kernel, initrd, .. } => load_linux(&mem, kernel, initrd.as_deref())?,
            ArmBoot::Uefi { .. } => (CODE_BASE, None),
        };
        let mut vm = ArmVm::new(mem)?;
        let gicr_size = vm.create_gic(&GicLayout {
            distributor: GICD_BASE,
            redistributors: GICR_BASE,
            messages: MSI_BASE,
            first_message: FIRST_MESSAGE,
            message_count: MESSAGE_COUNT,
        })?;
        let vars = match &config.boot {
            ArmBoot::Uefi { code, vars, .. } => Some(Mutex::new(load_uefi(&mut vm, code, vars)?)),
            ArmBoot::Linux { .. } => None,
        };
        let tree = device_tree(config, initrd, gicr_size)?;
        if tree.len() as u64 > ALIGN_2M {
            return Err(VmmError::Backend("the device tree is too large".into()));
        }
        vm.memory().load_image(RAM_BASE, &tree)?;
        let uart = Pl011::new(
            console,
            Box::new(|level| set_spi(SPI_BASE + UART_SPI, level)),
        );
        let cpus = (0..config.cpus).map(|_| Cpu {
            kicker: Mutex::new(None),
            power: Mutex::new(Power::Off),
            changed: Condvar::new(),
        });
        let tpm = match &config.tpm {
            Some(file) => {
                let tpm = Tpm::new(Some(file.clone()))
                    .map_err(|e| VmmError::Backend(format!("{}: {e}", file.display())))?;
                Some(ArmTpm::new(tpm, TPM_BASE as u32))
            }
            None => None,
        };
        // The firmware draws on the screen in memory until, if ever, the guest
        // drives the video card.
        let ramfb = (standard && config.screen.is_some()).then(|| RamFb::new(vm.memory().shared()));
        let (pci, screen) = pci_devices(config, vm.memory(), ramfb.clone())?;
        let shared = Shared {
            uart: Mutex::new(uart),
            rtc: Mutex::new(Pl031::new(config.local_clock)),
            vars,
            fw_cfg: fw_cfg(config, vm.memory(), gicr_size, ramfb).map(Mutex::new),
            tpm: tpm.map(Mutex::new),
            pci,
            screen,
            cpus: cpus.collect(),
            stop: AtomicBool::new(false),
            result: Mutex::new(None),
        };
        *shared.cpus[0].power.lock().unwrap() = Power::Starting(entry, RAM_BASE);
        Ok(ArmMachine {
            vm,
            shared: Arc::new(shared),
        })
    }

    pub fn serial_input(&self) -> ArmSerialInput {
        ArmSerialInput(Arc::downgrade(&self.shared))
    }

    pub fn screen(&self) -> Option<ArmScreen> {
        self.shared.screen.clone()
    }

    pub fn stop_handle(&self) -> ArmStopHandle {
        ArmStopHandle(Arc::downgrade(&self.shared))
    }

    /// Runs the machine until it stops, the first processor on the calling
    /// thread. To reset it, create it again.
    pub fn run(self) -> Result<ArmStop> {
        let origin = host_counter();
        let shared = &*self.shared;
        // The GIC wants every processor to exist before the first one runs.
        let created = Barrier::new(shared.cpus.len());
        let run = |index: usize| {
            let _guard = StopOnPanic(shared);
            let cpu = self.vm.create_vcpu(index as u8);
            created.wait();
            let r = cpu.and_then(|cpu| run_cpu(shared, index, cpu, origin));
            if let Err(e) = r {
                shared.finish(Err(e));
            }
        };
        std::thread::scope(|scope| {
            for index in 1..shared.cpus.len() {
                let run = &run;
                scope.spawn(move || run(index));
            }
            run(0);
        });
        let result = shared.result.lock().unwrap().take();
        result.unwrap_or(Ok(ArmStop::Stopped))
    }
}

/// A processor thread that panics must not leave the others running.
struct StopOnPanic<'a>(&'a Shared);

impl Drop for StopOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.finish(Ok(ArmStop::Stopped));
        }
    }
}

/// Runs processor `index`, each time it is turned on, until the machine stops.
fn run_cpu(shared: &Shared, index: usize, mut cpu: ArmVcpu, origin: u64) -> Result<()> {
    let state = &shared.cpus[index];
    cpu.set_counter_origin(origin)?;
    *state.kicker.lock().unwrap() = Some(cpu.kicker());
    let mut bus = Bus(shared);
    loop {
        let mut power = state.power.lock().unwrap();
        let (entry, argument) = loop {
            if shared.stopping() {
                return Ok(());
            }
            if let Power::Starting(entry, argument) = *power {
                break (entry, argument);
            }
            power = state.changed.wait(power).unwrap();
        };
        *power = Power::On;
        drop(power);
        cpu.set_boot_state(entry, argument)?;
        loop {
            if shared.stopping() {
                return Ok(());
            }
            match cpu.run(&mut bus)? {
                ArmExit::Hypercall { .. } => match psci(shared, &mut cpu)? {
                    Psci::Return => {}
                    Psci::CpuOff => {
                        *state.power.lock().unwrap() = Power::Off;
                        break;
                    }
                    Psci::Stop(stop) => shared.finish(Ok(stop)),
                },
                // With its GIC, macOS waits for interrupts in the kernel.
                ArmExit::WaitForInterrupt => std::thread::yield_now(),
                // The GIC delivers the timer; kicks are for `stopping`.
                ArmExit::VirtualTimer | ArmExit::Kicked => {}
            }
        }
    }
}

/// Disks and network card, the same devices as in a PC, then what goes with
/// the screen.
fn pci_devices(
    config: &ArmConfig,
    mem: &ArmMemory,
    ramfb: Option<RamFb>,
) -> Result<(PcieRoot, Option<ArmScreen>)> {
    let mut root = PcieRoot::new();
    let sink = pcie::message_sink(|intid| send_msi(MSI_BASE, intid));
    // The devices also want an interrupt pin, which leads nowhere: drivers
    // use messages, and firmware does not use interrupts.
    let pin = |dev| PciIrq::new(PirqRouting::default(), ChipsetHandle::new(), dev, 0);
    let bars = || {
        let io = Arc::new(AtomicU32::new(0));
        let (memory, mmio) = pcie::memory_bar();
        (
            virtio::Bars {
                io: io.clone(),
                mmio,
            },
            io,
            memory,
        )
    };
    let (io_size, mmio_size) = (virtio::IO_SIZE as u16, virtio::MMIO_SIZE as u64);

    let standard = config.devices == ArmDevices::Standard;
    let network = |mac| {
        let (to_net, from_guest) = std::sync::mpsc::channel::<Vec<u8>>();
        let send = Box::new(move |f: &[u8]| {
            let _ = to_net.send(f.to_vec());
        });
        let nat = NatConfig {
            index: 0,
            guest_mac: mac,
            forwards: Vec::new(),
            guest_ip: None,
            subnet: None,
        };
        (send, from_guest, nat)
    };
    if let Some(mac) = config.nat.filter(|_| !standard) {
        let (bars, io, memory) = bars();
        let (f, irq) = virtio::net_pci_function(bars, pin(NET_DEV), Some(sink.clone()));
        root.add_function(NET_DEV, f);
        let (send, from_guest, nat) = network(mac);
        let card = VirtioNet::new(mem.shared(), irq, mac, true, send);
        let handle = card.handle();
        root.add_memory(memory, mmio_size, Box::new(card.clone()));
        root.add_io(io, io_size, Box::new(card));
        nat::spawn(nat, from_guest, Box::new(move |f| handle.deliver(f)))?;
    }

    let mut usb: Vec<(Speed, Box<dyn UsbDevice>)> = Vec::new();
    for (n, disk) in config.disks.iter().enumerate() {
        let dev = DISK_DEV + n as u8;
        if standard && disk.read_only {
            let drive = UsbCdrom::new(Cdrom::open(&disk.path)?);
            usb.push((Speed::High, Box::new(drive)));
            continue;
        }
        let image = open_disk(&disk.path, disk.read_only)?;
        if standard {
            let (memory, bar) = pcie::memory_bar();
            let (f, disk) = nvme(mem.shared(), bar, sink.clone(), image, &format!("CBVD{n}"));
            root.add_function(dev, f);
            root.add_memory(memory, nvme::MMIO_SIZE as u64, Box::new(disk));
            continue;
        }
        let (bars, io, memory) = bars();
        let (f, irq) = virtio::blk_pci_function(bars, pin(dev), Some(sink.clone()));
        root.add_function(dev, f);
        let blk = VirtioBlk::new(mem.shared(), irq, image, &format!("CBVD{n}"));
        root.add_memory(memory, mmio_size, Box::new(blk.mmio()));
        root.add_io(io, io_size, Box::new(blk));
    }

    if let Some(a) = &config.audio {
        let (memory, bar) = pcie::memory_bar();
        let (f, card) = hda::hda(
            mem.shared(),
            AUDIO_DEV,
            bar,
            sink.clone(),
            Box::new(|level| set_spi(SPI_BASE + AUDIO_SPI, level)),
            a.pipes.clone(),
            a.microphone,
        );
        root.add_function(AUDIO_DEV, f);
        root.add_memory(memory, hda::MMIO_SIZE, Box::new(card));
    }

    let mut screen = None;
    if let Some(size) = config.screen {
        let gpu = ramfb.is_none().then(|| {
            let (memory, mmio) = pcie::memory_bar();
            // The card is the virtio side of the PC's, without its VGA.
            let mut f = PciFunction::new(0x1AF4, 0x1050, 1, 0x03_80_00, 0);
            let irq = virtio::upgrade_vga(&mut f, mmio, pin(GPU_DEV), Some(sink.clone()));
            let gpu = VirtioGpu::new(mem.shared(), irq, size);
            let handle = gpu.handle(Arc::default());
            root.add_function(GPU_DEV, f);
            root.add_memory(memory, mmio_size, Box::new(gpu));
            handle
        });
        let s = screen.insert(ArmScreen {
            gpu,
            ramfb,
            tablet: TabletHandle::default(),
            keyboard: KeyboardHandle::default(),
            usb: None,
        });
        let keyboard = Keyboard::new(s.keyboard.clone());
        usb.push((Speed::Full, Box::new(keyboard)));
        usb.push((Speed::Full, Box::new(Tablet::new(s.tablet.clone()))));
    }
    let usb_network = config.nat.filter(|_| standard).map(|mac| {
        let (send, from_guest, nat) = network(mac);
        let card = UsbNet::new(mac, send);
        let handle = card.handle();
        usb.push((Speed::High, Box::new(card)));
        (handle, from_guest, nat)
    });
    if !usb.is_empty() {
        let (memory, bar) = pcie::memory_bar();
        let (f, registers, handle) = xhci::xhci(mem.shared(), bar, sink, usb);
        root.add_function(USB_DEV, f);
        root.add_memory(memory, xhci::MMIO_SIZE as u64, Box::new(registers));
        if let Some(s) = &mut screen {
            s.usb = Some(handle.clone());
        }
        if let Some((card, from_guest, nat)) = usb_network {
            let deliver = move |f: &[u8]| {
                let there = card.deliver(f);
                handle.poll();
                there
            };
            nat::spawn(nat, from_guest, Box::new(deliver))?;
        }
    }
    Ok((root, screen))
}

/// The screen, the keyboard and the pointer, from any thread.
#[derive(Clone)]
pub struct ArmScreen {
    gpu: Option<GpuHandle>,
    ramfb: Option<RamFb>,
    tablet: TabletHandle,
    keyboard: KeyboardHandle,
    usb: Option<XhciHandle>,
}

impl ArmScreen {
    /// Draws the screen as RGB; returns its width and height, or None while
    /// the guest shows nothing.
    pub fn render(&self, rgb: &mut Vec<u8>) -> Option<(usize, usize)> {
        if let Some(ramfb) = &self.ramfb {
            return ramfb.render(rgb);
        }
        let mode = self.gpu.as_ref()?.render(rgb)?;
        Some((mode.width, mode.height))
    }

    /// PC scan codes, set 1.
    pub fn push_scancodes(&self, codes: &[u8]) {
        self.keyboard.push_scancodes(codes);
        self.changed();
    }

    /// Pointer at (`x`, `y`) in 0..=1 over the screen, `buttons` held (bit 0
    /// left, 1 right, 2 middle), `wheel` clicks (positive = away from the
    /// user).
    pub fn pointer(&self, x: f64, y: f64, buttons: u8, wheel: i32) {
        let scale = |v: f64| (v.clamp(0.0, 1.0) * 0x7FFF as f64).round() as u16;
        self.tablet.update(scale(x), scale(y), buttons, wheel);
        self.changed();
    }

    /// The guest has a driver for the pointer.
    pub fn follows_pointer(&self) -> bool {
        self.tablet.active()
    }

    fn changed(&self) {
        if let Some(usb) = &self.usb {
            usb.poll();
        }
    }
}

struct Bus<'a>(&'a Shared);

impl ArmBus for Bus<'_> {
    fn mmio_read(&mut self, addr: u64, size: u8) -> u64 {
        let mut bytes = [0; 8];
        let data = &mut bytes[..size as usize];
        let pci = &self.0.pci;
        match addr {
            VARS_BASE..VARS_END => {
                if let Some(vars) = &self.0.vars {
                    vars.lock().unwrap().mmio_read(addr - VARS_BASE, data);
                }
            }
            UART_BASE..UART_END => self.0.uart().mmio_read(addr - UART_BASE, data),
            RTC_BASE..RTC_END => {
                let mut rtc = self.0.rtc.lock().unwrap();
                rtc.mmio_read(addr - RTC_BASE, data);
            }
            FW_CFG_BASE..FW_CFG_END => {
                if let Some(fw_cfg) = &self.0.fw_cfg {
                    let mut fw_cfg = fw_cfg.lock().unwrap();
                    fw_cfg.mmio_read(addr - FW_CFG_BASE, data);
                }
            }
            TPM_BASE..TPM_END => {
                if let Some(tpm) = &self.0.tpm {
                    tpm.lock().unwrap().mmio_read(addr - TPM_BASE, data);
                }
            }
            PCI_MEMORY_BASE..PCI_IO_BASE => pci.memory_read(addr, data),
            PCI_IO_BASE..PCI_IO_END => pci.io_read((addr - PCI_IO_BASE) as u16, data),
            PCI_ECAM_BASE..PCI_ECAM_END => pci.config_read(addr - PCI_ECAM_BASE, data),
            _ => log::debug!("read of {size} bytes at {addr:#x}: no device"),
        }
        u64::from_le_bytes(bytes)
    }

    fn mmio_write(&mut self, addr: u64, size: u8, value: u64) {
        let bytes = value.to_le_bytes();
        let data = &bytes[..size as usize];
        let pci = &self.0.pci;
        match addr {
            VARS_BASE..VARS_END => {
                if let Some(vars) = &self.0.vars {
                    vars.lock().unwrap().mmio_write(addr - VARS_BASE, data);
                }
            }
            UART_BASE..UART_END => self.0.uart().mmio_write(addr - UART_BASE, data),
            RTC_BASE..RTC_END => {
                let mut rtc = self.0.rtc.lock().unwrap();
                rtc.mmio_write(addr - RTC_BASE, data);
            }
            FW_CFG_BASE..FW_CFG_END => {
                if let Some(fw_cfg) = &self.0.fw_cfg {
                    let mut fw_cfg = fw_cfg.lock().unwrap();
                    fw_cfg.mmio_write(addr - FW_CFG_BASE, data);
                }
            }
            TPM_BASE..TPM_END => {
                if let Some(tpm) = &self.0.tpm {
                    tpm.lock().unwrap().mmio_write(addr - TPM_BASE, data);
                }
            }
            PCI_MEMORY_BASE..PCI_IO_BASE => pci.memory_write(addr, data),
            PCI_IO_BASE..PCI_IO_END => pci.io_write((addr - PCI_IO_BASE) as u16, data),
            PCI_ECAM_BASE..PCI_ECAM_END => pci.config_write(addr - PCI_ECAM_BASE, data),
            _ => log::debug!("write of {size} bytes at {addr:#x}: no device"),
        }
    }
}

enum Psci {
    Return,
    CpuOff,
    Stop(ArmStop),
}

/// Power State Coordination Interface: power control through hypercalls.
fn psci(shared: &Shared, cpu: &mut ArmVcpu) -> Result<Psci> {
    const VERSION: u32 = 0x8400_0000;
    const CPU_OFF: u32 = 0x8400_0002;
    const CPU_ON: u32 = 0xC400_0003;
    const AFFINITY_INFO: u32 = 0xC400_0004;
    const MIGRATE_INFO_TYPE: u32 = 0x8400_0006;
    const SYSTEM_OFF: u32 = 0x8400_0008;
    const SYSTEM_RESET: u32 = 0x8400_0009;
    const FEATURES: u32 = 0x8400_000A;
    const NOT_SUPPORTED: i64 = -1;
    const INVALID_PARAMETERS: i64 = -2;
    const ALREADY_ON: i64 = -4;
    let function = cpu.x(0)? as u32;
    let target = cpu.x(1)?;
    let result = match function {
        VERSION => 1 << 16,     // 1.0
        MIGRATE_INFO_TYPE => 2, // no trusted OS to migrate
        SYSTEM_OFF => return Ok(Psci::Stop(ArmStop::PowerOff)),
        SYSTEM_RESET => return Ok(Psci::Stop(ArmStop::Reset)),
        CPU_OFF => return Ok(Psci::CpuOff),
        CPU_ON => match shared.cpus.get(target as usize) {
            None => INVALID_PARAMETERS,
            Some(other) => {
                let mut power = other.power.lock().unwrap();
                if matches!(*power, Power::Off) {
                    *power = Power::Starting(cpu.x(2)?, cpu.x(3)?);
                    other.changed.notify_all();
                    0
                } else {
                    ALREADY_ON
                }
            }
        },
        AFFINITY_INFO => match shared.cpus.get(target as usize) {
            None => INVALID_PARAMETERS,
            Some(other) => match *other.power.lock().unwrap() {
                Power::On => 0,
                Power::Off => 1,
                Power::Starting(..) => 2,
            },
        },
        FEATURES => match target as u32 {
            VERSION | CPU_OFF | CPU_ON | AFFINITY_INFO | MIGRATE_INFO_TYPE | SYSTEM_OFF
            | SYSTEM_RESET | FEATURES => 0,
            _ => NOT_SUPPORTED,
        },
        _ => {
            log::debug!("hypercall {function:#x} not supported");
            NOT_SUPPORTED
        }
    };
    cpu.set_x(0, result as u64)?;
    Ok(Psci::Return)
}

/// Puts a kernel in memory; returns its entry point and where the initrd is.
fn load_linux(
    mem: &ArmMemory,
    kernel: &[u8],
    initrd: Option<&[u8]>,
) -> Result<(u64, Option<(u64, u64)>)> {
    let (text_offset, image_size) = parse_kernel(kernel)?;
    let entry = KERNEL_BASE + text_offset;
    mem.load_image(entry, kernel)?;
    let Some(data) = initrd else {
        return Ok((entry, None));
    };
    let start = (entry + image_size).next_multiple_of(ALIGN_2M);
    mem.load_image(start, data)?;
    Ok((entry, Some((start, start + data.len() as u64))))
}

/// Maps the two flash chips; returns the one with the variables.
fn load_uefi(vm: &mut ArmVm, code: &[u8], vars: &Path) -> Result<NorFlash> {
    let fail = |e: std::io::Error| VmmError::Backend(format!("{}: {e}", vars.display()));
    let image = std::fs::read(vars).map_err(fail)?;
    // "_FVH", the signature of an edk2 firmware volume.
    let is_volume = |b: &[u8]| b.get(40..44) == Some(b"_FVH");
    if code.is_empty() || code.len() as u64 > FLASH_SIZE {
        return Err(VmmError::NotBootable("invalid UEFI firmware".into()));
    }
    if !is_volume(&image) || image.len() as u64 > FLASH_SIZE {
        return Err(VmmError::NotBootable(format!(
            "{} does not hold UEFI variables",
            vars.display()
        )));
    }
    vm.add_rom(CODE_BASE, Arc::new(HostPages::new(code)?))?;
    let pages = Arc::new(HostPages::new(&image)?);
    let view = vm.add_rom(VARS_BASE, pages.clone())?;
    let file = std::fs::File::options()
        .write(true)
        .open(vars)
        .map_err(fail)?;
    let show = move |visible| {
        if let Err(e) = view.show(visible) {
            log::error!("UEFI variables: {e}");
        }
    };
    Ok(NorFlash::new(pages, Box::new(show), Some(file)))
}

/// Tells the firmware which disks to try, in what order, and gives it the
/// ACPI tables.
fn fw_cfg(
    config: &ArmConfig,
    mem: &ArmMemory,
    gicr_size: u64,
    ramfb: Option<RamFb>,
) -> Option<FwCfgMmio> {
    let ArmBoot::Uefi { order, .. } = &config.boot else {
        return None;
    };
    let mut f = FwCfg::new((config.ram_mb as u64) << 20, config.cpus as u16);
    // Open Firmware paths, as QEMU writes them.
    let mut list: String = order
        .iter()
        .map(|&n| {
            let dev = DISK_DEV as usize + n;
            match config.devices {
                ArmDevices::Virtio => format!("/pci@i0cf8/scsi@{dev:x}/disk@0,0\n"),
                // The CD drive is in the first port.
                ArmDevices::Standard if config.disks[n].read_only => {
                    format!("/pci@i0cf8/usb@{USB_DEV:x}/storage@1/channel@0/disk@0,0\n")
                }
                ArmDevices::Standard => {
                    format!("/pci@i0cf8/pci1b36,0010@{dev:x}/namespace@1,0\n")
                }
            }
        })
        .collect();
    list.push('\0');
    f.add_file("bootorder", list.into_bytes());
    acpi::install(&mut f, config, gicr_size);
    Some(FwCfgMmio::new(f, mem.shared(), ramfb))
}

/// The load offset and the memory size (larger than the file) of a kernel.
fn parse_kernel(image: &[u8]) -> Result<(u64, u64)> {
    let field = |at: usize| {
        image
            .get(at..at + 8)
            .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
    };
    if image.get(56..60) != Some(b"ARM\x64") {
        let hint = if image.starts_with(&[0x1F, 0x8B]) {
            " (it is compressed with gzip)"
        } else {
            ""
        };
        return Err(VmmError::NotBootable(format!(
            "the kernel is not an ARM64 Linux Image{hint}"
        )));
    }
    let (offset, size) = (field(8).unwrap(), field(16).unwrap());
    let size = size.max(image.len() as u64);
    // Real values are a few MiB; this keeps the sums above from overflowing.
    if offset > 1 << 32 || size > 1 << 32 {
        return Err(VmmError::NotBootable("invalid ARM64 kernel header".into()));
    }
    Ok((offset, size))
}

fn device_tree(config: &ArmConfig, initrd: Option<(u64, u64)>, gicr_size: u64) -> Result<Vec<u8>> {
    const GIC: u32 = 1;
    const CLOCK: u32 = 2;
    const MESSAGES: u32 = 3;
    const SPI: u32 = 0;
    const PPI: u32 = 1;
    const LEVEL_HIGH: u32 = 4;
    let mut t = FdtWriter::new();
    t.strs("compatible", &["linux,dummy-virt"]);
    t.strs("model", &["CardBox ARM"]);
    t.u32s("#address-cells", &[2]);
    t.u32s("#size-cells", &[2]);
    t.u32s("interrupt-parent", &[GIC]);

    let uart = format!("/pl011@{UART_BASE:x}");
    t.begin("chosen");
    if let ArmBoot::Linux { cmdline, .. } = &config.boot {
        t.strs("bootargs", &[cmdline]);
    }
    t.strs("stdout-path", &[&uart]);
    // Randomness for the first moments of the guest.
    let mut seed = [0; 40];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut seed)?;
    t.bytes("kaslr-seed", &seed[..8]);
    t.bytes("rng-seed", &seed[8..]);
    if let Some((start, end)) = initrd {
        t.u64s("linux,initrd-start", &[start]);
        t.u64s("linux,initrd-end", &[end]);
    }
    t.end();

    t.begin(&format!("memory@{RAM_BASE:x}"));
    t.strs("device_type", &["memory"]);
    t.u64s("reg", &[RAM_BASE, (config.ram_mb as u64) << 20]);
    t.end();

    t.begin("cpus");
    t.u32s("#address-cells", &[1]);
    t.u32s("#size-cells", &[0]);
    for n in 0..config.cpus {
        t.begin(&format!("cpu@{n}"));
        t.strs("device_type", &["cpu"]);
        t.strs("compatible", &["arm,armv8"]);
        t.strs("enable-method", &["psci"]);
        t.u32s("reg", &[n as u32]);
        t.end();
    }
    t.end();

    t.begin("psci");
    t.strs("compatible", &["arm,psci-1.0", "arm,psci-0.2"]);
    t.strs("method", &["hvc"]);
    t.end();

    t.begin("timer");
    t.strs("compatible", &["arm,armv8-timer"]);
    t.flag("always-on");
    // Secure, non-secure, virtual and hypervisor timers.
    let timers = [13, 14, 11, 10].map(|n| [PPI, n, LEVEL_HIGH]);
    t.u32s("interrupts", timers.as_flattened());
    t.end();

    t.begin(&format!("intc@{GICD_BASE:x}"));
    t.strs("compatible", &["arm,gic-v3"]);
    t.flag("interrupt-controller");
    t.u32s("#interrupt-cells", &[3]);
    t.u64s("reg", &[GICD_BASE, GICD_SIZE, GICR_BASE, gicr_size]);
    t.u32s("phandle", &[GIC]);
    t.u32s("#address-cells", &[2]);
    t.u32s("#size-cells", &[2]);
    t.flag("ranges");
    t.begin(&format!("v2m@{MSI_BASE:x}"));
    t.strs("compatible", &["arm,gic-v2m-frame"]);
    t.flag("msi-controller");
    t.u64s("reg", &[MSI_BASE, MSI_SIZE]);
    t.u32s("arm,msi-base-spi", &[FIRST_MESSAGE]);
    t.u32s("arm,msi-num-spis", &[MESSAGE_COUNT]);
    t.u32s("phandle", &[MESSAGES]);
    t.end();
    t.end();

    t.begin(&format!("pcie@{PCI_ECAM_BASE:x}"));
    t.strs("compatible", &["pci-host-ecam-generic"]);
    t.strs("device_type", &["pci"]);
    t.u32s("#address-cells", &[3]);
    t.u32s("#size-cells", &[2]);
    t.u32s("bus-range", &[0, 0]);
    t.u64s("reg", &[PCI_ECAM_BASE, pcie::ECAM_SIZE]);
    // Kind and PCI address (three cells), address here, size.
    let (io, memory) = (PCI_IO_BASE as u32, PCI_MEMORY_BASE as u32);
    let first = PCI_FIRST_PORT;
    let ports = pcie::IO_WINDOW_SIZE as u32 - first;
    let ranges = [
        [0x0100_0000, 0, first, 0, io + first, 0, ports],
        [0x0200_0000, 0, memory, 0, memory, 0, io - memory],
    ];
    t.u32s("ranges", ranges.as_flattened());
    t.u32s("msi-parent", &[MESSAGES]);
    t.flag("dma-coherent");
    t.end();

    t.begin("apb-pclk");
    t.strs("compatible", &["fixed-clock"]);
    t.u32s("#clock-cells", &[0]);
    t.u32s("clock-frequency", &[24_000_000]);
    t.u32s("phandle", &[CLOCK]);
    t.end();

    t.begin(&uart[1..]);
    t.strs("compatible", &["arm,pl011", "arm,primecell"]);
    t.u64s("reg", &[UART_BASE, UART_SIZE]);
    t.u32s("interrupts", &[SPI, UART_SPI, LEVEL_HIGH]);
    t.u32s("clocks", &[CLOCK, CLOCK]);
    t.strs("clock-names", &["uartclk", "apb_pclk"]);
    t.end();

    t.begin(&format!("pl031@{RTC_BASE:x}"));
    t.strs("compatible", &["arm,pl031", "arm,primecell"]);
    t.u64s("reg", &[RTC_BASE, RTC_SIZE]);
    t.u32s("interrupts", &[SPI, RTC_SPI, LEVEL_HIGH]);
    t.u32s("clocks", &[CLOCK]);
    t.strs("clock-names", &["apb_pclk"]);
    t.end();

    if matches!(config.boot, ArmBoot::Uefi { .. }) {
        if config.tpm.is_some() {
            // The name of another interface, the only one the firmware looks
            // for: then it asks the TPM which one it has.
            t.begin(&format!("tpm@{TPM_BASE:x}"));
            t.strs("compatible", &["tcg,tpm-tis-mmio"]);
            t.u64s("reg", &[TPM_BASE, tpm::SIZE]);
            t.end();
        }
        t.begin(&format!("fw-cfg@{FW_CFG_BASE:x}"));
        t.strs("compatible", &["qemu,fw-cfg-mmio"]);
        t.u64s("reg", &[FW_CFG_BASE, fwcfg::SIZE]);
        t.flag("dma-coherent");
        t.end();

        t.begin(&format!("flash@{CODE_BASE:x}"));
        t.strs("compatible", &["cfi-flash"]);
        t.u64s("reg", &[CODE_BASE, FLASH_SIZE, VARS_BASE, FLASH_SIZE]);
        t.u32s("bank-width", &[4]);
        t.end();
    }
    Ok(t.finish())
}
