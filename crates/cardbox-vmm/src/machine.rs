//! A virtual PC: RAM, firmware, chipset, devices and one vCPU.

use crate::acpi::{self, AcpiConfig};
use crate::agent::AgentLink;
use crate::audio::AudioPipes;
use crate::backend::{CpuExit, IoHandler, Kicker, Vcpu, create_vcpus, hardware_backend_status};
use crate::cpu::{BootState, Registers};
use crate::devices::acpi_pm::{AcpiPm, PM_BASE, PM_LEN};
use crate::devices::ahci::{self, Ahci, SataDevice};
use crate::devices::ata::{
    AtaChannel, AtaDevice, BusMaster, Cdrom, PRIMARY_CMD, PRIMARY_CTRL, SECONDARY_CMD,
    SECONDARY_CTRL,
};
use crate::devices::chipset::{ChipsetHandle, ChipsetPorts};
use crate::devices::cmos::Cmos;
use crate::devices::debug_exit::{self, DebugExit};
use crate::devices::e1000::{self, E1000};
use crate::devices::flash::Flash;
use crate::devices::fwcfg;
use crate::devices::hda::{self, Hda};
use crate::devices::i8042::I8042;
use crate::devices::ioapic::{IOAPIC_BASE, IOAPIC_SIZE};
use crate::devices::misc::{DebugCon, Ignore, SystemControlA};
use crate::devices::monitor::{self, VgaRegisters};
use crate::devices::pci::{self, PciBus, PciIrq};
use crate::devices::serial::{COM1, Serial};
use crate::devices::tpm::{self, Tpm, TpmCrb};
use crate::devices::usb::UsbDevice;
use crate::devices::usb::tablet::{Tablet, TabletHandle};
use crate::devices::usb::uhci::Uhci;
use crate::devices::vga::{self, GraphicsMode, TextScreen, Vga, Vram};
use crate::devices::virtio::{
    self, AgentHandle, GpuHandle, VirtioBlk, VirtioConsole, VirtioFs, VirtioGpu, VirtioNet,
};
use crate::devices::{IoBus, MmioDevice, Shared};
use crate::firmware;
use crate::memory::{GuestMemory, HIGH_RAM_BASE, VGA_WINDOW, VGA_WINDOW_SIZE};
use crate::net::nat::{self, NatConfig};
use crate::smbios::{self, SmbiosConfig};
use crate::state::{StateIn, StateOut, StateReader, StateWriter};
use crate::{Result, VmmError};
use cardbox_core::disk::{BlockDevice, LiveDisk, LiveDisks, SECTOR_SIZE, open_disk};
use cardbox_core::{
    Accel, BootDevice, Firmware, GraphicsCard, NetAttachment, NicModel, Resolution,
    StorageController, VmConfig, VmManager,
};
use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Bytes waiting to be received by the guest on COM1.
pub type SerialInput = Arc<Mutex<VecDeque<u8>>>;

/// Where a boot sector is loaded and started, as a PC BIOS does.
pub const BOOT_ADDR: u16 = 0x7C00;

pub struct MachineOptions {
    /// Overrides the accelerator chosen in the machine's configuration.
    pub accel: Option<Accel>,
    /// Overrides the firmware chosen in the machine's configuration.
    pub firmware: Option<Firmware>,
    /// File that keeps the UEFI variables (created if missing).
    pub nvram: Option<PathBuf>,
    /// File that keeps the memory of the TPM (created if missing).
    pub tpm: Option<PathBuf>,
    pub serial_out: Box<dyn Write + Send>,
    pub serial_in: SerialInput,
    /// Receives the firmware debug log (port 0x402).
    pub firmware_log: Option<Box<dyn Write + Send>>,
    /// Where internal networks are announced: the machines sharing this
    /// folder can meet. Default: `<home>/.intnet` for registered
    /// machines, else a folder in the temporary directory.
    pub intnet_dir: Option<std::path::PathBuf>,
    /// The other end of the sound card, for whoever plays the sound.
    pub audio: Arc<AudioPipes>,
    /// The clipboard shared with the agent in the guest.
    pub agent: Arc<AgentLink>,
}

impl MachineOptions {
    pub fn new(serial_out: Box<dyn Write + Send>) -> Self {
        MachineOptions {
            accel: None,
            firmware: None,
            nvram: None,
            tpm: None,
            serial_out,
            serial_in: Default::default(),
            firmware_log: None,
            intnet_dir: None,
            audio: Default::default(),
            agent: Default::default(),
        }
    }

    pub fn with_accel(mut self, accel: Accel) -> Self {
        self.accel = Some(accel);
        self
    }

    pub fn with_nvram(mut self, path: PathBuf) -> Self {
        self.nvram = Some(path);
        self
    }

    pub fn with_firmware(mut self, firmware: Firmware) -> Self {
        self.firmware = Some(firmware);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    /// The CPU executed HLT with interrupts disabled.
    Halted,
    /// The guest wrote this code to the debug exit port.
    GuestExit(u8),
    /// Stopped from the host ([`StopHandle::power_off`]).
    PoweredOff,
    /// The guest OS shut down (ACPI soft off).
    GuestPowerOff,
    /// Triple fault: the CPU shut down.
    TripleFault,
    /// The guest asked for a reset (reboot).
    Reset,
    /// The machine state was saved ([`StopHandle::save_state`]) and the
    /// machine stopped.
    Saved,
}

impl std::fmt::Display for StopReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StopReason::Halted => f.write_str("halted"),
            StopReason::GuestExit(c) => write!(f, "guest powered off (exit code {c})"),
            StopReason::PoweredOff => f.write_str("powered off by the host"),
            StopReason::GuestPowerOff => f.write_str("shut down by the guest (ACPI)"),
            StopReason::TripleFault => f.write_str("triple fault"),
            StopReason::Reset => f.write_str("reset requested by the guest"),
            StopReason::Saved => f.write_str("state saved"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RunReport {
    pub reason: StopReason,
    pub registers: Option<Registers>,
    pub backend: &'static str,
    pub elapsed: Duration,
}

/// What the machine does once its state is saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterSave {
    /// Go on running (a snapshot of the running machine).
    Resume,
    /// Stop: the machine resumes later from the saved state.
    Stop,
}

/// Runs while the machine is paused after its state was written, before
/// it resumes (to freeze the disk images that go with the state). It gets
/// the disks, to make the machine go on with other images.
pub type PausedHook = Box<dyn FnOnce(&LiveDisks) -> std::result::Result<(), String> + Send>;

struct SaveRequest {
    path: PathBuf,
    after: AfterSave,
    hook: Option<PausedHook>,
    done: std::sync::mpsc::Sender<Result<()>>,
}

/// Cloneable handle that powers the machine off from any thread.
#[derive(Clone)]
pub struct StopHandle {
    save: Arc<Mutex<Option<SaveRequest>>>,
    save_pending: Arc<AtomicBool>,
    power_off: Arc<AtomicBool>,
    pm: AcpiPm,
    running: Arc<AtomicBool>,
    kicker: Kicker,
    chipset: ChipsetHandle,
}

/// The CD/DVD drive of a running machine.
pub enum CdDrive {
    Ide(Arc<Mutex<AtaChannel>>),
    Sata(ahci::AhciDrive),
}

impl CdDrive {
    /// Inserts an image, or takes the disc out. The guest finds out by
    /// itself. Fails if the machine has no drive.
    pub fn change(&self, image: Option<&Path>) -> std::io::Result<()> {
        let disc = match image {
            Some(p) => Cdrom::open(p)?,
            None => Cdrom::empty(),
        };
        let done = match self {
            CdDrive::Ide(c) => c
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .change_disc(disc),
            CdDrive::Sata(a) => a.change_disc(disc),
        };
        if done {
            Ok(())
        } else {
            Err(std::io::Error::other("the machine has no CD drive"))
        }
    }
}

impl StopHandle {
    pub fn power_off(&self) {
        self.power_off.store(true, Ordering::SeqCst);
        self.chipset.notify();
        // A kick can be lost if it lands just before the vCPU enters the
        // guest, so repeat until the vCPU has returned.
        for _ in 0..400 {
            if !self.running.load(Ordering::SeqCst) {
                break;
            }
            (self.kicker)();
            self.chipset.notify();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Pauses the machine, writes its whole state (memory, processors,
    /// devices) to `path`, runs `hook` and then resumes or stops it. The
    /// receiver gets the outcome. The disks are written out before the
    /// hook runs.
    pub fn save_state(
        &self,
        path: PathBuf,
        after: AfterSave,
        hook: Option<PausedHook>,
    ) -> std::sync::mpsc::Receiver<Result<()>> {
        let (done, rx) = std::sync::mpsc::channel();
        if !self.is_running() {
            let _ = done.send(Err(VmmError::State("the machine is not running".into())));
            return rx;
        }
        let mut slot = self.save.lock().unwrap();
        if slot.is_some() {
            let _ = done.send(Err(VmmError::State("a save is already in progress".into())));
            return rx;
        }
        *slot = Some(SaveRequest {
            path,
            after,
            hook,
            done,
        });
        drop(slot);
        self.save_pending.store(true, Ordering::SeqCst);
        for _ in 0..400 {
            if !self.save_pending.load(Ordering::SeqCst) || !self.is_running() {
                break;
            }
            (self.kicker)();
            self.chipset.notify();
            std::thread::sleep(Duration::from_millis(5));
        }
        rx
    }

    /// Presses the ACPI power button: an ACPI-aware guest shuts down by
    /// itself. Returns false if the guest is not listening for it.
    pub fn acpi_power_button(&self) -> bool {
        self.pm.press_power_button()
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// Whether [`power_off`](Self::power_off) was called.
    pub fn power_off_requested(&self) -> bool {
        self.power_off.load(Ordering::SeqCst)
    }
}

/// While alive, asks the host for 1 ms timer resolution: Windows rounds
/// sleeps and timed waits to 15.6 ms by default, which would deliver the
/// guest's 1 kHz timer interrupt at ~64 Hz.
struct TimerResolution;

impl TimerResolution {
    fn fine() -> Self {
        #[cfg(windows)]
        // SAFETY: plain Win32 call, balanced in Drop.
        unsafe {
            windows::Win32::Media::timeBeginPeriod(1);
        }
        TimerResolution
    }
}

impl Drop for TimerResolution {
    fn drop(&mut self) {
        #[cfg(windows)]
        // SAFETY: balances timeBeginPeriod above.
        unsafe {
            windows::Win32::Media::timeEndPeriod(1);
        }
    }
}

/// Read access to the screen from another thread (the VM window).
#[derive(Clone)]
pub struct Display {
    mem: Arc<GuestMemory>,
    vga: Vga,
    gpu: Option<GpuHandle>,
}

impl Display {
    /// The paravirtual side of the video card, if the machine has it.
    pub fn gpu(&self) -> Option<&GpuHandle> {
        self.gpu.as_ref()
    }

    pub fn text_screen(&self) -> Option<TextScreen> {
        if self.gpu.as_ref().is_some_and(|g| g.frame().is_some()) {
            return None;
        }
        self.vga.text_screen(&self.mem)
    }

    /// In a graphics mode: draws it as RGB into `rgb` and returns the mode.
    pub fn render_graphics(&self, rgb: &mut Vec<u8>) -> Option<GraphicsMode> {
        let gpu = self.gpu.as_ref().and_then(|g| g.render(rgb));
        gpu.or_else(|| self.vga.render(&self.mem, rgb))
    }

    /// The 16 text-mode colours as 0xRRGGBB, and whether bit 7 blinks.
    pub fn text_palette(&self) -> ([u32; 16], bool) {
        let r = self.vga.regs();
        (r.text_palette(), r.blink_enabled())
    }

    /// The guest screen size in pixels.
    pub fn size(&self) -> (usize, usize) {
        if let Some(size) = self.gpu.as_ref().and_then(GpuHandle::size) {
            return size;
        }
        let r = self.vga.regs();
        match r.graphics_mode() {
            Some(m) => (m.width, m.height),
            None => self
                .text_screen()
                .map_or((640, 480), |t| (t.cols * 8, t.rows * 16)),
        }
    }
}

/// Host pointer input: the USB tablet once the guest drives it (absolute
/// positions, so the host pointer needs no capture), otherwise the PS/2
/// mouse with relative motion.
#[derive(Clone)]
pub struct Pointer {
    tablet: TabletHandle,
    /// Access of the USB controller to the machine.
    usb: pci::UhciGate,
    mouse: I8042,
    display: Display,
    /// Last position (0..1) and the sub-pixel motion not sent yet.
    last: Arc<Mutex<Option<(f64, f64, f64, f64)>>>,
}

impl Pointer {
    /// Pointer at (`x`, `y`) in 0..=1 over the guest screen, `buttons` held
    /// (`i8042::MOUSE_*` bits), `wheel` clicks (positive = away from the
    /// user).
    pub fn update(&self, x: f64, y: f64, buttons: u8, wheel: i32) {
        let (x, y) = (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0));
        let mut last = self.last.lock().unwrap();
        if self.absolute() {
            *last = Some((x, y, 0.0, 0.0));
            let s = |v: f64| (v * 0x7FFF as f64).round() as u16;
            self.tablet.update(s(x), s(y), buttons, wheel);
            return;
        }
        let (w, h) = self.display.size();
        let (lx, ly, rx, ry) = last.unwrap_or((x, y, 0.0, 0.0));
        let fx = (x - lx) * w as f64 + rx;
        let fy = (y - ly) * h as f64 + ry;
        let (dx, dy) = (fx.trunc(), fy.trunc());
        *last = Some((x, y, fx - dx, fy - dy));
        self.mouse.push_mouse(dx as i32, dy as i32, -wheel, buttons);
    }

    /// Whether the guest follows the host pointer exactly (USB tablet, on
    /// a controller the guest has not turned off).
    pub fn absolute(&self) -> bool {
        self.tablet.active() && self.usb.bus_master()
    }

    /// Remembers (`x`, `y`) in 0..=1 as the current position without sending
    /// any motion: used after warping the host cursor during mouse capture,
    /// so the jump back to the centre is not forwarded to the guest.
    pub fn warp_to(&self, x: f64, y: f64) {
        *self.last.lock().unwrap() = Some((x.clamp(0.0, 1.0), y.clamp(0.0, 1.0), 0.0, 0.0));
    }
}

#[derive(Clone)]
struct StopFlags {
    power_off: Arc<AtomicBool>,
    guest_off: Arc<AtomicBool>,
    reset: Arc<AtomicBool>,
    exit_code: Arc<AtomicI32>,
    keyboard: I8042,
    /// One vCPU stopped: the others must stop too.
    halt_all: Arc<AtomicBool>,
    /// A save of the machine state is waiting for the vCPUs to stop.
    save_pending: Arc<AtomicBool>,
    save: Arc<Mutex<Option<SaveRequest>>>,
    /// The machine is paused for a save: received frames are dropped.
    paused: Arc<AtomicBool>,
}

impl StopFlags {
    fn any(&self) -> bool {
        self.halt_all.load(Ordering::SeqCst)
            || self.save_pending.load(Ordering::SeqCst)
            || self.stopping()
    }

    /// The machine is being stopped (not just paused).
    fn stopping(&self) -> bool {
        self.power_off.load(Ordering::SeqCst)
            || self.guest_off.load(Ordering::SeqCst)
            || self.reset.load(Ordering::SeqCst)
            || self.exit_code.load(Ordering::SeqCst) >= 0
            || self.keyboard.reset_requested()
    }
}

/// A device in a PCI memory BAR: where it is decoded (u64::MAX: not),
/// its size and the device.
struct MmioRange {
    base: Arc<AtomicU64>,
    size: u64,
    dev: Box<dyn MmioDevice>,
}

/// The devices, shared by the vCPU threads.
struct Monitor {
    bus: IoBus,
    chipset: ChipsetHandle,
    vga: Vga,
    mmio: Vec<MmioRange>,
    /// Memory BARs of devices saved with the port devices.
    mmio_views: Vec<MmioRange>,
    mmio_warned: u32,
}

impl Monitor {
    fn mmio_device(&mut self, addr: u64) -> Option<(&mut Box<dyn MmioDevice>, u64)> {
        let ranges = self.mmio.iter_mut().chain(&mut self.mmio_views);
        ranges.into_iter().find_map(|r| {
            let base = r.base.load(Ordering::Acquire);
            (base != u64::MAX && addr >= base && addr - base < r.size)
                .then(|| (&mut r.dev, addr - base))
        })
    }
}

impl Monitor {
    fn io_in(&mut self, port: u16, size: u8) -> u32 {
        let v = self.bus.read(port, size);
        log::trace!("in  {port:#06x}/{size} -> {v:#x}");
        v
    }

    fn io_out(&mut self, port: u16, size: u8, value: u32) {
        log::trace!("out {port:#06x}/{size} <- {value:#x}");
        self.bus.write(port, size, value)
    }

    fn io_in_bulk(&mut self, port: u16, size: u8, out: &mut [u8]) {
        self.bus.read_bulk(port, size, out);
    }

    fn io_out_bulk(&mut self, port: u16, size: u8, data: &[u8]) {
        self.bus.write_bulk(port, size, data);
    }

    fn mmio_read(&mut self, addr: u64, data: &mut [u8]) {
        if is_vga_window(addr) {
            return self.vga.mmio_read(addr, data);
        }
        if let Some((dev, off)) = self.mmio_device(addr) {
            return dev.mmio_read(off, data);
        }
        if let Some(off) = ioapic_offset(addr) {
            if let Some(io) = &mut self.chipset.lock().ioapic {
                let v = io.mmio_read(off & !3).to_le_bytes();
                let n = data.len().min(4);
                data[..n].copy_from_slice(&v[..n]);
                return;
            }
        }
        if self.mmio_warned < 64 {
            self.mmio_warned += 1;
            log::debug!("MMIO read at {addr:#x} ({} bytes): no device", data.len());
        }
        data.fill(0xFF);
    }

    fn mmio_write(&mut self, addr: u64, data: &[u8]) {
        if is_vga_window(addr) {
            return self.vga.mmio_write(addr, data);
        }
        if let Some((dev, off)) = self.mmio_device(addr) {
            return dev.mmio_write(off, data);
        }
        if let Some(off) = ioapic_offset(addr) {
            let mut c = self.chipset.lock();
            if let Some(io) = &mut c.ioapic {
                let mut v = [0u8; 4];
                let n = data.len().min(4);
                v[..n].copy_from_slice(&data[..n]);
                io.mmio_write(off & !3, u32::from_le_bytes(v));
                return;
            }
        }
        if self.mmio_warned < 64 {
            self.mmio_warned += 1;
            log::debug!("MMIO write at {addr:#x} ({data:02x?}): no device");
        }
    }
}

/// What one vCPU thread sees: the shared devices, behind a lock taken
/// only for device accesses, and the interrupt controllers. The PIC
/// output goes to the bootstrap processor only.
struct CpuIo {
    monitor: Arc<Mutex<Monitor>>,
    flags: StopFlags,
    chipset: ChipsetHandle,
    bsp: bool,
}

impl CpuIo {
    fn monitor(&self) -> std::sync::MutexGuard<'_, Monitor> {
        self.monitor.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl IoHandler for CpuIo {
    fn io_in(&mut self, port: u16, size: u8) -> u32 {
        self.monitor().io_in(port, size)
    }

    fn io_out(&mut self, port: u16, size: u8, value: u32) {
        self.monitor().io_out(port, size, value)
    }

    fn io_in_bulk(&mut self, port: u16, size: u8, out: &mut [u8]) {
        self.monitor().io_in_bulk(port, size, out)
    }

    fn io_out_bulk(&mut self, port: u16, size: u8, data: &[u8]) {
        self.monitor().io_out_bulk(port, size, data)
    }

    fn mmio_read(&mut self, addr: u64, data: &mut [u8]) {
        self.monitor().mmio_read(addr, data)
    }

    fn mmio_write(&mut self, addr: u64, data: &[u8]) {
        self.monitor().mmio_write(addr, data)
    }

    fn should_stop(&self) -> bool {
        self.flags.any()
    }

    fn interrupt_pending(&mut self) -> bool {
        self.bsp && self.chipset.interrupt_pending()
    }

    fn acknowledge_interrupt(&mut self) -> Option<u8> {
        if self.bsp {
            self.chipset.acknowledge()
        } else {
            None
        }
    }

    fn apic_eoi(&mut self, vector: u8) {
        let mut c = self.chipset.lock();
        if let Some(io) = &mut c.ioapic {
            io.eoi(vector);
            // A timer tick held back for this EOI can go now.
            c.update_timers(Instant::now());
        }
        drop(c);
        self.chipset.notify();
    }

    fn wait_for_interrupt(&mut self) {
        let flags = self.flags.clone();
        self.chipset
            .wait(Duration::from_millis(100), || flags.any());
    }
}

/// SeaBIOS's QEMU boot order: device codes (1 floppy, 2 disk, 3 CD) in
/// nibbles, first device lowest (CMOS 0x3D, then the high nibble of 0x38).
fn boot_order_nibbles(order: &[BootDevice]) -> u16 {
    let mut v = 0u16;
    for (i, d) in order.iter().take(3).enumerate() {
        let code = match d {
            BootDevice::Floppy => 1,
            BootDevice::Disk => 2,
            BootDevice::Cdrom => 3,
        };
        v |= code << (4 * i);
    }
    if v == 0 { 0x0023 } else { v }
}

/// The boot order for OVMF: OpenFirmware paths of the attached disks (by
/// slot) and of the CD drive, as QEMU names them.
fn uefi_boot_order(cfg: &VmConfig, disks: &[u8], cdrom: bool) -> Vec<String> {
    let path = |slot: u8| match cfg.storage {
        StorageController::Sata => {
            format!("/pci@i0cf8/pci8086,2922@{AHCI_DEV:x}/drive@{slot}/disk@0")
        }
        StorageController::Virtio if slot != 2 => format!(
            "/pci@i0cf8/scsi@{:x}/disk@0,0",
            VIRTIO_BLK_DEV + virtio_index(slot)
        ),
        _ => format!("/pci@i0cf8/ide@1,1/drive@{}/disk@{}", slot / 2, slot % 2),
    };
    let mut slots = Vec::new();
    for d in &cfg.boot_order {
        match d {
            BootDevice::Disk => slots.extend(disks.iter().filter(|s| **s != 2)),
            BootDevice::Cdrom if cdrom => slots.push(2),
            _ => {}
        }
    }
    slots.into_iter().map(path).collect()
}

/// PCI slot of the AHCI controller and of the first virtio-blk disk.
const AHCI_DEV: u8 = 7;
/// PCI slot of the sound card.
const HDA_DEV: u8 = 11;
const AGENT_DEV: u8 = 12;
const FS_DEV: u8 = 13;
const VIRTIO_BLK_DEV: u8 = 8;

/// Disk slots 0, 1 and 3 are virtio-blk devices 0, 1 and 2.
fn virtio_index(slot: u8) -> u8 {
    if slot > 1 { slot - 1 } else { slot }
}

/// The legacy VGA window traps while the card is in a planar mode.
fn is_vga_window(addr: u64) -> bool {
    (VGA_WINDOW..VGA_WINDOW + VGA_WINDOW_SIZE).contains(&addr)
}

fn ioapic_offset(addr: u64) -> Option<u64> {
    (IOAPIC_BASE..IOAPIC_BASE + IOAPIC_SIZE)
        .contains(&addr)
        .then(|| addr - IOAPIC_BASE)
}

pub struct Machine {
    mem: Arc<GuestMemory>,
    /// The bootstrap processor first.
    vcpus: Vec<Box<dyn Vcpu>>,
    monitor: Arc<Mutex<Monitor>>,
    flags: StopFlags,
    chipset: ChipsetHandle,
    running: Arc<AtomicBool>,
    vga: Vga,
    firmware: Firmware,
    serial: Serial,
    pm: AcpiPm,
    tablet: TabletHandle,
    /// Access of the USB controller to the machine.
    usb: pci::UhciGate,
    /// The images behind the disks, if opened by [`Machine::from_config`].
    disks: LiveDisks,
    cd_drive: Arc<CdDrive>,
    agent: Option<AgentHandle>,
    gpu: Option<GpuHandle>,
}

/// Opens the disks attached to a machine (by slot).
pub fn open_disks(manager: &VmManager, cfg: &VmConfig) -> Result<LiveDisks> {
    manager.check_disks(cfg)?;
    cfg.disks
        .iter()
        .map(|d| {
            let path = manager.resolve_disk(cfg, &d.path);
            open_disk(&path, false)
                .map(|disk| (d.slot, LiveDisk::new(disk)))
                .map_err(|e| match e {
                    cardbox_core::Error::Io(io) => {
                        VmmError::NotBootable(format!("{}: {io}", path.display()))
                    }
                    e => e.into(),
                })
        })
        .collect()
}

/// Which firmware will actually be used.
fn resolve_firmware(firmware: Firmware, accel: Accel) -> Firmware {
    match (firmware, accel) {
        (Firmware::Auto, Accel::Interp) => Firmware::Direct,
        (Firmware::Auto, Accel::Hw) => Firmware::Bios,
        (Firmware::Auto, Accel::Auto) => {
            if hardware_backend_status().1.is_ok() {
                Firmware::Bios
            } else {
                Firmware::Direct
            }
        }
        (f, _) => f,
    }
}

impl Machine {
    /// Builds the machine. `cdrom` goes in the secondary IDE master.
    pub fn new(
        cfg: &VmConfig,
        disks: Vec<(u8, Box<dyn BlockDevice>)>,
        cdrom: Option<Cdrom>,
        opts: MachineOptions,
    ) -> Result<Self> {
        cfg.validate()?;
        let accel = opts.accel.unwrap_or(cfg.accel);
        let firmware = resolve_firmware(opts.firmware.unwrap_or(cfg.firmware), accel);
        let mut mem = GuestMemory::new(cfg.memory_mb)?;

        let mut disk_slots: Vec<u8> = disks.iter().map(|d| d.0).collect();
        disk_slots.sort_unstable();
        let mut master = None;
        let mut slave = None;
        let mut secondary_slave = None;
        for (slot, disk) in disks {
            match slot {
                0 => master = Some(disk),
                1 => slave = Some(disk),
                _ => secondary_slave = Some(disk),
            }
        }

        let mut nvram = None;
        let boot = match firmware {
            Firmware::Direct => {
                let boot = master.as_mut().ok_or_else(|| {
                    VmmError::NotBootable("no disk attached to slot 0 (primary master)".into())
                })?;
                let mut sector = [0u8; SECTOR_SIZE];
                boot.read_sectors(0, &mut sector)?;
                if sector[510..512] != [0x55, 0xAA] {
                    return Err(VmmError::NotBootable(
                        "the disk in slot 0 has no boot signature (55 AA)".into(),
                    ));
                }
                mem.write(BOOT_ADDR as u64, &sector);
                BootState::real_mode(0, BOOT_ADDR, BOOT_ADDR, 0x0080)
            }
            Firmware::Uefi | Firmware::Uefi32 => {
                let code = if firmware == Firmware::Uefi {
                    firmware::OVMF_CODE
                } else {
                    firmware::OVMF_CODE_IA32
                };
                let file = opts.nvram.as_deref();
                nvram = Some(firmware::load_uefi(&mut mem, code, file, cfg.secure_boot)?);
                BootState::reset()
            }
            _ => {
                firmware::load_bios(&mut mem, firmware::SEABIOS)?;
                BootState::reset()
            }
        };
        // A BAR is a power of two: 1-256 MB, rounded up.
        let vram_size = (cfg.display.vram_mb.clamp(1, 256) << 20).next_power_of_two();
        let vram = mem.add_movable(vram_size as u64)?;
        let mem = Arc::new(mem);
        let mut vcpus = create_vcpus(accel, mem.clone(), cfg.cpus.clamp(1, 64))?;
        let cpus = vcpus.len() as u8;
        // The bootstrap processor starts at the reset vector; the others
        // wait for the startup IPIs the firmware sends.
        vcpus[0].set_boot_state(&boot)?;
        let apic_sink = vcpus[0].apic_sink();

        let chipset = ChipsetHandle::new();
        let keyboard = I8042::new(chipset.clone());
        let vga = Vga::with_vram(Vram::new(mem.clone(), vram));
        let flags = StopFlags {
            power_off: Arc::new(AtomicBool::new(false)),
            guest_off: Arc::new(AtomicBool::new(false)),
            reset: Arc::new(AtomicBool::new(false)),
            exit_code: Arc::new(AtomicI32::new(-1)),
            keyboard: keyboard.clone(),
            halt_all: Arc::new(AtomicBool::new(false)),
            save_pending: Arc::new(AtomicBool::new(false)),
            save: Arc::new(Mutex::new(None)),
            paused: Arc::new(AtomicBool::new(false)),
        };

        let mut bus = IoBus::new();
        let cs = bus.add(Box::new(ChipsetPorts(chipset.clone())));
        for (base, len) in [(0x20, 2), (0xA0, 2), (0x40, 4), (0x61, 1), (0x4D0, 2)] {
            bus.map_at(cs, base, len, base);
        }

        let mut cmos = Cmos::new(chipset.clone());
        cmos.set_local(cfg.local_clock());
        let high = mem.ram_bytes() - mem.low_ram_bytes();
        cmos.set_memory(mem.low_ram_bytes(), high);
        cmos.set(0x14, 0x06); // equipment: FPU, PS/2 mouse, EGA/VGA
        cmos.set(0x5F, cpus - 1);
        // Boot order for SeaBIOS: nibbles 1=floppy 2=hdd 3=cdrom.
        let has_cd = cdrom.as_ref().is_some_and(|cd| !cd.is_empty());
        let cdrom = cdrom.or_else(|| cfg.has_cd_drive().then(Cdrom::empty));
        let order = boot_order_nibbles(&cfg.boot_order);
        cmos.set(0x3D, (order & 0xFF) as u8);
        cmos.set(0x38, ((order >> 4) & 0xF0) as u8 | 0x01); // + skip the floppy signature check
        let id = bus.add(Box::new(cmos));
        bus.map(id, 0x70, 2);

        let kb = bus.add(Box::new(keyboard.clone()));
        bus.map_at(kb, 0x60, 1, 0);
        bus.map_at(kb, 0x64, 1, 4);

        let id = bus.add(Box::new(SystemControlA::new(flags.reset.clone())));
        bus.map(id, 0x92, 1);
        let id = match opts.firmware_log {
            Some(log) => bus.add(Box::new(DebugCon::new(log))),
            // Not 0xE9: the firmware sees no console and skips its log.
            None => bus.add(Box::new(Ignore(0xFF))),
        };
        bus.map(id, DebugCon::PORT, 1);
        // Written by firmware but not emulated: POST codes, DMA controllers
        // and page registers, the FPU error port.
        let id = bus.add(Box::new(Ignore(0)));
        for (base, len) in [(0x00, 0x10), (0x80, 0x10), (0xC0, 0x20), (0xF0, 2)] {
            bus.map(id, base, len);
        }

        let uefi = firmware.is_uefi();
        let tpm = cfg.tpm && firmware != Firmware::Direct;
        // On a laptop host, give the guest a battery and AC adapter.
        let battery = firmware != Firmware::Direct && crate::devices::battery::host_has_battery();
        if firmware != Firmware::Direct {
            let acpi = AcpiConfig {
                low_ram_end: mem.low_ram_bytes(),
                apic: apic_sink.is_some(),
                cpus,
                tpm,
                battery,
            };
            let mut fw = if uefi {
                let order = uefi_boot_order(cfg, &disk_slots, has_cd);
                firmware::fw_cfg_uefi(mem.ram_bytes(), &order, &acpi)
            } else {
                firmware::fw_cfg(mem.ram_bytes(), has_cd, &acpi)
            };
            smbios::install(
                &mut fw,
                &SmbiosConfig {
                    uuid: *cfg.uuid.as_bytes(),
                    uefi,
                    cpus,
                    low_ram: mem.low_ram_bytes(),
                    high_ram: high,
                },
            );
            let id = bus.add(Box::new(fw));
            bus.map(id, fwcfg::SELECTOR_PORT, 2);
        }

        let ide_bm = Arc::new(AtomicU32::new(0));
        let mut pci = PciBus::new(pci::i440fx_piix3(ide_bm.clone()), flags.reset.clone());
        if uefi {
            pci.add(1, 3, pci::piix4_pm(PM_BASE));
        }
        let fb_mem = mem.clone();
        let (monitor_base, monitor_bar) = e1000::bar_address();
        let mut video = pci::std_vga(
            vram_size,
            Arc::new(move |gpa| {
                fb_mem.relocate(vram, gpa);
            }),
            monitor_bar,
        );
        let resolution = cfg.display.resolution.unwrap_or(Resolution::DEFAULT);
        let gpu = (cfg.display.card == GraphicsCard::Virtio).then(|| {
            let (base, bar) = e1000::bar_address();
            let irq = PciIrq::new(pci.pirq_routing(), chipset.clone(), 2, 0);
            let irq = virtio::upgrade_vga(&mut video, bar, irq, apic_sink.clone());
            (base, VirtioGpu::new(mem.clone(), irq, resolution))
        });
        let gpu_handle = gpu.as_ref().map(|(_, g)| g.handle(flags.paused.clone()));
        pci.add(2, 0, video);
        let uhci_base = Arc::new(AtomicU32::new(0));
        let uhci_gate = pci::UhciGate::default();
        pci.add(1, 2, pci::piix3_uhci(uhci_base.clone(), &uhci_gate));
        let tablet = TabletHandle::default();
        let uhci = Uhci::new(
            mem.clone(),
            PciIrq::new(pci.pirq_routing(), chipset.clone(), 1, 3),
            uhci_gate.clone(),
            flags.paused.clone(),
            [
                cfg.usb_tablet
                    .then(|| Box::new(Tablet::new(tablet.clone())) as Box<dyn UsbDevice>),
                None,
            ],
        );
        // Network cards (Intel 82540EM or virtio-net) in slots 3-6.
        let mut mmio = Vec::new();
        let mut mmio_views = Vec::new();
        if let Some(nv) = nvram {
            mmio.push(MmioRange {
                base: Arc::new(AtomicU64::new(nv.gpa)),
                size: nv.size,
                dev: Box::new(Flash::new(mem.clone(), nv.region, nv.gpa, nv.file)),
            });
        }
        for (i, n) in cfg.network.iter().enumerate().filter(|(_, n)| n.enabled) {
            let dev = 3 + i as u8;
            let mac = n
                .mac_bytes()
                .unwrap_or([0x52, 0x54, 0x00, 0x12, 0x34, 0x56 + i as u8]);
            let io_base = Arc::new(AtomicU32::new(0));
            let irq = PciIrq::new(pci.pirq_routing(), chipset.clone(), dev, 0);
            let linked = n.attachment != NetAttachment::None;
            let (to_net, from_guest) = std::sync::mpsc::channel::<Vec<u8>>();
            let sink = Box::new(move |f: &[u8]| {
                let _ = to_net.send(f.to_vec());
            });
            let deliver: nat::Deliver = match n.model {
                NicModel::E1000 => {
                    let (base, bar) = e1000::bar_address();
                    pci.add(dev, 0, e1000::pci_function(bar, io_base.clone()));
                    let card = E1000::new(mem.clone(), irq, mac, linked, sink);
                    let handle = card.handle();
                    let id = bus.add(Box::new(card.clone()));
                    bus.map_dynamic(id, e1000::IO_SIZE as u16, io_base);
                    mmio.push(MmioRange {
                        base,
                        size: e1000::MMIO_SIZE,
                        dev: Box::new(card),
                    });
                    let paused = flags.paused.clone();
                    // Dropped while paused for a save; the card stays.
                    Box::new(move |f: &[u8]| paused.load(Ordering::SeqCst) || handle.deliver(f))
                }
                NicModel::Virtio => {
                    let (base, mmio) = e1000::bar_address();
                    let bars = virtio::Bars {
                        io: io_base.clone(),
                        mmio,
                    };
                    let (f, irq) = virtio::net_pci_function(bars, irq, apic_sink.clone());
                    pci.add(dev, 0, f);
                    let card = VirtioNet::new(mem.clone(), irq, mac, linked, sink);
                    let handle = card.handle();
                    mmio_views.push(MmioRange {
                        base,
                        size: virtio::MMIO_SIZE as u64,
                        dev: Box::new(card.clone()),
                    });
                    let id = bus.add(Box::new(card));
                    bus.map_dynamic(id, virtio::IO_SIZE as u16, io_base);
                    let paused = flags.paused.clone();
                    // Dropped while paused for a save; the card stays.
                    Box::new(move |f: &[u8]| paused.load(Ordering::SeqCst) || handle.deliver(f))
                }
            };
            let net_dir = || {
                opts.intnet_dir
                    .clone()
                    .unwrap_or_else(|| std::env::temp_dir().join("cardbox-intnet"))
            };
            let r = match n.attachment {
                NetAttachment::Nat => nat::spawn(
                    NatConfig {
                        index: i as u8,
                        guest_mac: mac,
                        forwards: n.port_forwards.clone(),
                        guest_ip: None,
                        subnet: None,
                    },
                    from_guest,
                    deliver,
                ),
                NetAttachment::Internal => {
                    crate::net::intnet::spawn(&net_dir(), &n.internal_network, from_guest, deliver)
                }
                NetAttachment::NatNetwork => crate::net::natnet::spawn(
                    &net_dir(),
                    &n.internal_network,
                    mac,
                    n.port_forwards.clone(),
                    from_guest,
                    deliver,
                ),
                NetAttachment::HostOnly => crate::net::hostnet::spawn(
                    &net_dir(),
                    &n.internal_network,
                    crate::net::hostnet::Kind::HostOnly,
                    mac,
                    from_guest,
                    deliver,
                ),
                NetAttachment::Bridged => crate::net::hostnet::spawn(
                    &net_dir(),
                    &n.internal_network,
                    crate::net::hostnet::Kind::Bridged,
                    mac,
                    from_guest,
                    deliver,
                ),
                NetAttachment::None => Ok(()),
            };
            if let Err(e) = r {
                log::warn!("network adapter {}: cannot connect it: {e}", i + 1);
            }
        }
        // SATA: an AHCI controller in slot 7 takes the disks and the CD
        // drive, one port per slot; the IDE channels stay empty.
        let mut cd_drive = None;
        let (master, slave, cdrom, secondary_slave) = if cfg.storage == StorageController::Sata {
            let (base, sink) = e1000::bar_address();
            pci.add(AHCI_DEV, 0, ahci::pci_function(sink));
            let irq = PciIrq::new(pci.pirq_routing(), chipset.clone(), AHCI_DEV, 0);
            let ahci = Ahci::new(
                mem.clone(),
                irq,
                [
                    master.map(SataDevice::Disk),
                    slave.map(SataDevice::Disk),
                    cdrom.map(SataDevice::Cdrom),
                    secondary_slave.map(SataDevice::Disk),
                ],
            );
            cd_drive = Some(CdDrive::Sata(ahci.drive()));
            mmio.push(MmioRange {
                base,
                size: ahci::ABAR_SIZE as u64,
                dev: Box::new(ahci),
            });
            (None, None, None, None)
        } else if cfg.storage == StorageController::Virtio {
            // virtio: one virtio-blk device per disk in slots 8-10; the
            // CD drive stays on the secondary IDE channel.
            for (n, disk) in [master, slave, secondary_slave].into_iter().enumerate() {
                let Some(disk) = disk else { continue };
                let dev = VIRTIO_BLK_DEV + n as u8;
                let io_base = Arc::new(AtomicU32::new(0));
                let (base, mmio) = e1000::bar_address();
                let bars = virtio::Bars {
                    io: io_base.clone(),
                    mmio,
                };
                let irq = PciIrq::new(pci.pirq_routing(), chipset.clone(), dev, 0);
                let (f, irq) = virtio::blk_pci_function(bars, irq, apic_sink.clone());
                pci.add(dev, 0, f);
                let blk = VirtioBlk::new(mem.clone(), irq, disk, &format!("CBVD{n}"));
                mmio_views.push(MmioRange {
                    base,
                    size: virtio::MMIO_SIZE as u64,
                    dev: Box::new(blk.mmio()),
                });
                let id = bus.add(Box::new(blk));
                bus.map_dynamic(id, virtio::IO_SIZE as u16, io_base);
            }
            (None, None, cdrom, None)
        } else {
            (master, slave, cdrom, secondary_slave)
        };
        if cfg.audio {
            let (base, sink) = e1000::bar_address();
            pci.add(HDA_DEV, 0, hda::pci_function(sink));
            mmio.push(MmioRange {
                base,
                size: hda::MMIO_SIZE,
                dev: Box::new(Hda::new(
                    mem.clone(),
                    PciIrq::new(pci.pirq_routing(), chipset.clone(), HDA_DEV, 0),
                    opts.audio.clone(),
                    cfg.audio_input,
                    flags.paused.clone(),
                )),
            });
        }
        // Only added when asked for: the saved
        // states of older machines do not know it.
        let agent = cfg.guest_agent.then(|| {
            let io_base = Arc::new(AtomicU32::new(0));
            let (base, mmio) = e1000::bar_address();
            let bars = virtio::Bars {
                io: io_base.clone(),
                mmio,
            };
            let irq = PciIrq::new(pci.pirq_routing(), chipset.clone(), AGENT_DEV, 0);
            let (f, irq) = virtio::console_pci_function(bars, irq, apic_sink.clone());
            pci.add(AGENT_DEV, 0, f);
            let console = VirtioConsole::new(mem.clone(), irq, opts.agent.clone());
            let handle = console.agent(flags.paused.clone());
            mmio_views.push(MmioRange {
                base,
                size: virtio::MMIO_SIZE as u64,
                dev: Box::new(console.clone()),
            });
            let id = bus.add(Box::new(console));
            bus.map_dynamic(id, virtio::IO_SIZE as u16, io_base);
            handle
        });
        // The same goes for the shared folders.
        if !cfg.shared_folders.is_empty() {
            let (base, bar) = e1000::bar_address();
            let irq = PciIrq::new(pci.pirq_routing(), chipset.clone(), FS_DEV, 0);
            let (f, irq) = virtio::fs_pci_function(bar, irq, apic_sink.clone());
            pci.add(FS_DEV, 0, f);
            mmio.push(MmioRange {
                base,
                size: virtio::MMIO_SIZE as u64,
                dev: Box::new(VirtioFs::new(mem.clone(), irq, cfg.shared_folders.clone())),
            });
        }
        if tpm {
            let what = opts.tpm.as_deref().unwrap_or(Path::new("TPM"));
            let tpm = Tpm::new(opts.tpm.clone())
                .map_err(|e| VmmError::Backend(format!("{}: {e}", what.display())))?;
            mmio.push(MmioRange {
                base: Arc::new(AtomicU64::new(tpm::BASE)),
                size: tpm::SIZE,
                dev: Box::new(TpmCrb::new(tpm)),
            });
        }
        mmio.push(MmioRange {
            base: monitor_base,
            size: monitor::SIZE as u64,
            dev: Box::new(VgaRegisters::new(vga.clone(), resolution)),
        });
        if let Some((base, gpu)) = gpu {
            mmio.push(MmioRange {
                base,
                size: virtio::MMIO_SIZE as u64,
                dev: Box::new(gpu),
            });
        }
        let id = bus.add(Box::new(pci));
        bus.map(id, pci::CONFIG_ADDRESS, 8);
        let id = bus.add(Box::new(uhci));
        bus.map_dynamic(id, 32, uhci_base);

        let id = bus.add(Box::new(vga.clone()));
        bus.map_at(id, 0x3B0, 0x30, 0x3B0);
        bus.map_at(id, vga::DISPI_PORT, 3, vga::DISPI_PORT);

        let serial = Serial::with_irq(opts.serial_out, opts.serial_in, Some(chipset.clone()));
        let id = bus.add(Box::new(serial.clone()));
        bus.map(id, COM1, 8);

        let primary = AtaChannel::new(
            master.map(AtaDevice::Disk),
            slave.map(AtaDevice::Disk),
            14,
            Some(chipset.clone()),
        )
        .with_dma(mem.clone())
        .threaded();
        let secondary = AtaChannel::new(
            cdrom.map(AtaDevice::Cdrom),
            secondary_slave.map(AtaDevice::Disk),
            15,
            Some(chipset.clone()),
        )
        .with_dma(mem.clone())
        .threaded();
        let id = bus.add(Box::new(Shared(primary.clone())));
        bus.map(id, PRIMARY_CMD, 8);
        bus.map_at(id, PRIMARY_CTRL, 1, 8);
        let id = bus.add(Box::new(Shared(secondary.clone())));
        bus.map(id, SECONDARY_CMD, 8);
        bus.map_at(id, SECONDARY_CTRL, 1, 8);
        let cd_drive = cd_drive.unwrap_or_else(|| CdDrive::Ide(secondary.clone()));
        let id = bus.add(Box::new(BusMaster { primary, secondary }));
        bus.map_dynamic(id, 16, ide_bm);

        let pm = AcpiPm::new(
            acpi::SCI_IRQ,
            Some(chipset.clone()),
            flags.guest_off.clone(),
        );
        let id = bus.add(Box::new(pm.clone()));
        bus.map(id, PM_BASE, PM_LEN);

        let id = bus.add(Box::new(DebugExit::new(flags.exit_code.clone())));
        bus.map(id, debug_exit::PORT, 1);

        if battery {
            let id = bus.add(Box::new(crate::devices::battery::Battery::new()));
            bus.map(
                id,
                crate::devices::battery::BASE,
                crate::devices::battery::LEN,
            );
        }

        if let Some(sink) = apic_sink {
            chipset.attach_ioapic(sink);
        }
        log::info!(
            "machine '{}' ready: {cpus} vCPU, {} MB RAM (high {} MB at {:#x}), firmware {firmware}, backend {}",
            cfg.name,
            cfg.memory_mb,
            high >> 20,
            HIGH_RAM_BASE,
            vcpus[0].backend_name()
        );

        Ok(Machine {
            mem,
            vcpus,
            monitor: Arc::new(Mutex::new(Monitor {
                bus,
                chipset: chipset.clone(),
                vga: vga.clone(),
                mmio,
                mmio_views,
                mmio_warned: 0,
            })),
            flags,
            chipset,
            running: Arc::new(AtomicBool::new(false)),
            vga,
            firmware,
            serial,
            pm,
            tablet,
            usb: uhci_gate,
            disks: Vec::new(),
            cd_drive: Arc::new(cd_drive),
            agent,
            gpu: gpu_handle,
        })
    }

    /// Opens the disks and CD image of a registered machine and builds it.
    pub fn from_config(
        manager: &VmManager,
        cfg: &VmConfig,
        mut opts: MachineOptions,
    ) -> Result<Self> {
        if opts.intnet_dir.is_none() {
            opts.intnet_dir = Some(manager.home().join(".intnet"));
        }
        if opts.nvram.is_none() {
            opts.nvram = Some(manager.nvram_path(&cfg.name));
        }
        if opts.tpm.is_none() {
            opts.tpm = Some(manager.tpm_path(&cfg.name));
        }
        let disks = open_disks(manager, cfg)?;
        let cdrom = match &cfg.cdrom {
            Some(p) => {
                let path = manager.resolve_disk(cfg, p);
                Some(
                    Cdrom::open(&path)
                        .map_err(|e| VmmError::NotBootable(format!("{}: {e}", path.display())))?,
                )
            }
            None => None,
        };
        let attached = disks
            .iter()
            .map(|(slot, d)| (*slot, Box::new(d.clone()) as Box<dyn BlockDevice>))
            .collect();
        let mut machine = Self::new(cfg, attached, cdrom, opts)?;
        machine.disks = disks;
        Ok(machine)
    }

    pub fn backend_name(&self) -> &'static str {
        self.vcpus[0].backend_name()
    }

    /// Processors the machine runs (fewer than configured where the
    /// backend cannot run more).
    pub fn cpu_count(&self) -> usize {
        self.vcpus.len()
    }

    /// Kicks every vCPU back to the monitor.
    fn kick_all(&self) -> Kicker {
        let kickers: Vec<Kicker> = self.vcpus.iter().map(|v| v.kicker()).collect();
        Arc::new(move || {
            for k in &kickers {
                k();
            }
        })
    }

    pub fn firmware(&self) -> Firmware {
        self.firmware
    }

    /// Changes the CD while the machine runs.
    pub fn cd_drive(&self) -> Arc<CdDrive> {
        self.cd_drive.clone()
    }

    /// The agent in the guest, if the machine has the port for it.
    pub fn agent(&self) -> Option<AgentHandle> {
        self.agent.clone()
    }

    pub fn stop_handle(&self) -> StopHandle {
        StopHandle {
            save: self.flags.save.clone(),
            save_pending: self.flags.save_pending.clone(),
            power_off: self.flags.power_off.clone(),
            pm: self.pm.clone(),
            running: self.running.clone(),
            kicker: self.kick_all(),
            chipset: self.chipset.clone(),
        }
    }

    pub fn display(&self) -> Display {
        Display {
            mem: self.mem.clone(),
            vga: self.vga.clone(),
            gpu: self.gpu.clone(),
        }
    }

    /// Keyboard input (set-1 scan codes).
    pub fn keyboard(&self) -> I8042 {
        self.flags.keyboard.clone()
    }

    pub fn pointer(&self) -> Pointer {
        Pointer {
            tablet: self.tablet.clone(),
            usb: self.usb.clone(),
            mouse: self.flags.keyboard.clone(),
            display: self.display(),
            last: Default::default(),
        }
    }

    /// Wakes the vCPU when a timer fires or a device raises an interrupt
    /// while the guest is running (hardware backends only run guest code
    /// until the next exit).
    fn start_ticker(&self) -> (Arc<AtomicBool>, JoinHandle<()>) {
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let chipset = self.chipset.clone();
        // PIC interrupts go to the bootstrap processor.
        let kicker = self.vcpus[0].kicker();
        // The backends trace the state of the processors when kicked.
        let trace = log::log_enabled!(log::Level::Trace).then(|| self.kick_all());
        let serial = self.serial.clone();
        let handle = std::thread::Builder::new()
            .name("cardbox-timer".into())
            .spawn(move || {
                let mut traced = Instant::now();
                while !s.load(Ordering::SeqCst) {
                    match &trace {
                        Some(kick_all) if traced.elapsed() > Duration::from_secs(3) => {
                            traced = Instant::now();
                            kick_all();
                        }
                        _ => {}
                    }
                    serial.poll(); // host input may have arrived
                    if chipset.interrupt_pending() {
                        kicker();
                        std::thread::sleep(Duration::from_micros(500));
                    } else {
                        chipset.wait(Duration::from_millis(20), || s.load(Ordering::SeqCst));
                    }
                }
            })
            .expect("cannot start the timer thread");
        (stop, handle)
    }

    /// Runs every vCPU, the bootstrap processor on this thread, until one
    /// stops; then stops the others. Returns the exit that ended the run.
    fn run_vcpus(&mut self) -> Result<CpuExit> {
        let kick_all = self.kick_all();
        let io = |bsp| CpuIo {
            monitor: self.monitor.clone(),
            flags: self.flags.clone(),
            chipset: self.chipset.clone(),
            bsp,
        };
        let mut bsp_io = io(true);
        let ap_ios: Vec<CpuIo> = (1..self.vcpus.len()).map(|_| io(false)).collect();
        let halt_all = self.flags.halt_all.clone();
        halt_all.store(false, Ordering::SeqCst);
        let (bsp, aps) = self.vcpus.split_first_mut().expect("at least one vCPU");
        let (first, others) = std::thread::scope(|sc| {
            let handles: Vec<_> = aps
                .iter_mut()
                .zip(ap_ios)
                .enumerate()
                .map(|(i, (vcpu, mut io))| {
                    let halt_all = halt_all.clone();
                    let kick_all = kick_all.clone();
                    std::thread::Builder::new()
                        .name(format!("cardbox-vcpu{}", i + 1))
                        .spawn_scoped(sc, move || {
                            let r = vcpu.run(&mut io);
                            halt_all.store(true, Ordering::SeqCst);
                            kick_all();
                            r
                        })
                        .expect("cannot start a vCPU thread")
                })
                .collect();
            let first = bsp.run(&mut bsp_io);
            halt_all.store(true, Ordering::SeqCst);
            // A kick can land just before a vCPU enters the guest: repeat
            // until all have returned.
            while !handles.iter().all(|h| h.is_finished()) {
                kick_all();
                std::thread::sleep(Duration::from_millis(2));
            }
            let others: Vec<Result<CpuExit>> = handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err(VmmError::Backend("vCPU thread panicked".into())))
                })
                .collect();
            (first, others)
        });
        halt_all.store(false, Ordering::SeqCst);
        // The exit that ended the run: an error, else whatever was not just
        // the stop request the others received.
        let all = std::iter::once(first).chain(others).collect::<Vec<_>>();
        if let Some(e) = all.iter().position(|r| r.is_err()) {
            return all.into_iter().nth(e).unwrap();
        }
        let exits: Vec<CpuExit> = all.into_iter().map(|r| r.unwrap()).collect();
        Ok(exits
            .iter()
            .find(|e| **e != CpuExit::StopRequested)
            .cloned()
            .unwrap_or(CpuExit::StopRequested))
    }

    /// With the vCPUs stopped: writes the disks out, the state to `path`
    /// (through a temporary file), and runs the hook.
    fn save_paused(&mut self, path: &Path, hook: Option<PausedHook>) -> Result<()> {
        let started = self.pause_time();
        let r = (|| {
            {
                let mut m = self.monitor.lock().unwrap_or_else(|e| e.into_inner());
                for d in m.bus.devices_mut() {
                    d.flush();
                }
                for r in &mut m.mmio {
                    r.dev.flush();
                }
            }
            let tmp = path.with_extension("tmp");
            let file = std::fs::File::create(&tmp)?;
            let w = self.write_state(std::io::BufWriter::with_capacity(1 << 20, file), started);
            let w = match w {
                Ok(w) => w,
                Err(e) => {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(e);
                }
            };
            w.into_inner()
                .map_err(|e| VmmError::Io(e.into_error()))?
                .sync_all()?;
            std::fs::rename(&tmp, path)?;
            log::info!(
                "machine state saved to {} in {:.1} s",
                path.display(),
                started.elapsed().as_secs_f64()
            );
            if let Some(hook) = hook {
                hook(&self.disks).map_err(VmmError::State)?;
            }
            Ok(())
        })();
        self.resume_time(started);
        r
    }

    /// Stops all the clocks of the guest, at the returned moment. Linux
    /// gives up on the time stamp counter if it drifts by a fraction of a
    /// millisecond from the ACPI timer.
    fn pause_time(&mut self) -> Instant {
        self.flags.paused.store(true, Ordering::SeqCst);
        for v in &mut self.vcpus {
            v.pause_clock();
        }
        let now = Instant::now();
        self.chipset.pause(now);
        now
    }

    fn resume_time(&mut self, paused: Instant) {
        {
            let mut m = self.monitor.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            for v in &mut self.vcpus {
                v.resume_clock();
            }
            let time = now - paused;
            for d in m.bus.devices_mut() {
                d.paused_for(time);
            }
            for r in &mut m.mmio {
                r.dev.paused_for(time);
            }
        }
        self.flags.paused.store(false, Ordering::SeqCst);
    }

    fn write_state<W: std::io::Write>(&mut self, w: W, now: Instant) -> Result<W> {
        let mut out = StateOut::new(w)?;
        let regions: Vec<u64> = self.mem.regions().iter().map(|r| r.size).collect();
        let mut info = StateWriter::new();
        info.put(&(self.vcpus.len() as u32));
        info.put(&regions);
        out.section("machine", &info.into_bytes())?;
        // First the processors and the devices, with their timers, then the
        // memory, which takes long. In the file they come after it: loading
        // it takes long as well.
        let mut state = Vec::new();
        for (i, v) in self.vcpus.iter_mut().enumerate() {
            state.push((format!("cpu.{i}"), v.save_state()?));
        }
        let mut m = self.monitor.lock().unwrap_or_else(|e| e.into_inner());
        for (i, d) in m.bus.devices_mut().enumerate() {
            let mut w = StateWriter::at(now);
            d.save(&mut w);
            state.push((format!("dev.port.{i}"), w.into_bytes()));
        }
        for (i, r) in m.mmio.iter_mut().enumerate() {
            let mut w = StateWriter::at(now);
            r.dev.save(&mut w);
            state.push((format!("dev.mmio.{i}"), w.into_bytes()));
        }
        drop(m);
        for (i, r) in self.mem.regions().iter().enumerate() {
            // SAFETY: the vCPUs are stopped; the region is r.size bytes.
            let bytes = unsafe { std::slice::from_raw_parts(r.host_ptr(), r.size as usize) };
            out.memory_compressed(&format!("memz.{i}"), bytes)?;
        }
        for (name, data) in state {
            out.section(&name, &data)?;
        }
        Ok(out.finish()?)
    }

    /// Restores a state written by [`StopHandle::save_state`] into this
    /// freshly built machine (same configuration), before [`run`](Self::run).
    pub fn restore_state(&mut self, path: &Path) -> Result<()> {
        let file = std::fs::File::open(path)?;
        let mut input = StateIn::new(std::io::BufReader::with_capacity(1 << 20, file))?;
        let mismatch = |what: &str| {
            VmmError::State(format!(
                "the saved state does not match the machine ({what} changed since it was saved)"
            ))
        };
        let mut seen = std::collections::HashSet::new();
        // Loaded one after the other, all go on from the same moment.
        let paused = self.pause_time();
        while let Some(name) = input.next_section()? {
            let index = |prefix: &str| -> Option<usize> { name.strip_prefix(prefix)?.parse().ok() };
            if name == "machine" {
                let data = input.data()?;
                let mut r = StateReader::new(&data);
                if r.get::<u32>()? as usize != self.vcpus.len() {
                    return Err(mismatch("the processor count"));
                }
                let regions: Vec<u64> = r.get()?;
                let now: Vec<u64> = self.mem.regions().iter().map(|r| r.size).collect();
                if regions != now {
                    return Err(mismatch("the memory or video memory size"));
                }
            } else if let Some(i) = index("memz.").or_else(|| index("mem.")) {
                let r = self
                    .mem
                    .regions()
                    .get(i)
                    .ok_or_else(|| mismatch("the memory"))?;
                // SAFETY: the machine has not started; r.size bytes.
                let bytes =
                    unsafe { std::slice::from_raw_parts_mut(r.host_ptr(), r.size as usize) };
                if name.starts_with("memz.") {
                    input.memory_compressed(bytes)?;
                } else {
                    input.memory(bytes)?;
                }
            } else if let Some(i) = index("cpu.") {
                let data = input.data()?;
                self.vcpus
                    .get_mut(i)
                    .ok_or_else(|| mismatch("the processor count"))?
                    .load_state(&data)?;
            } else if let Some(i) = index("dev.port.") {
                let data = input.data()?;
                let mut m = self.monitor.lock().unwrap_or_else(|e| e.into_inner());
                let d = m
                    .bus
                    .devices_mut()
                    .nth(i)
                    .ok_or_else(|| mismatch("the devices"))?;
                d.load(&mut StateReader::at(&data, paused))?;
            } else if let Some(i) = index("dev.mmio.") {
                let data = input.data()?;
                let mut m = self.monitor.lock().unwrap_or_else(|e| e.into_inner());
                let r = m.mmio.get_mut(i).ok_or_else(|| mismatch("the devices"))?;
                r.dev.load(&mut StateReader::at(&data, paused))?;
            } else {
                log::debug!("saved state: section {name} ignored");
                continue;
            }
            seen.insert(name);
        }
        let m = self.monitor.lock().unwrap_or_else(|e| e.into_inner());
        let devices = m.bus.devices_len();
        let mmio = m.mmio.len();
        drop(m);
        let complete = seen.contains("machine")
            && (0..self.mem.regions().len())
                .all(|i| seen.contains(&format!("memz.{i}")) || seen.contains(&format!("mem.{i}")))
            && (0..self.vcpus.len()).all(|i| seen.contains(&format!("cpu.{i}")))
            && (0..devices).all(|i| seen.contains(&format!("dev.port.{i}")))
            && (0..mmio).all(|i| seen.contains(&format!("dev.mmio.{i}")));
        if !complete {
            return Err(mismatch("the devices"));
        }
        self.resume_time(paused);
        self.chipset.notify();
        log::info!("machine state restored from {}", path.display());
        Ok(())
    }

    /// Runs the guest until it stops. Blocks the calling thread.
    pub fn run(&mut self) -> Result<RunReport> {
        let start = Instant::now();
        let _timer_resolution = TimerResolution::fine();
        self.running.store(true, Ordering::SeqCst);
        let (ticker_stop, ticker) = self.start_ticker();
        let mut saved = false;
        let result = loop {
            let r = self.run_vcpus();
            if !self.flags.save_pending.load(Ordering::SeqCst) {
                break r;
            }
            let req = self.flags.save.lock().unwrap().take();
            self.flags.save_pending.store(false, Ordering::SeqCst);
            let Some(req) = req else { break r };
            if !matches!(r, Ok(CpuExit::StopRequested)) || self.flags.stopping() {
                let _ = req.done.send(Err(VmmError::State(
                    "the machine stopped before the save".into(),
                )));
                break r;
            }
            let outcome = self.save_paused(&req.path, req.hook);
            let stop = outcome.is_ok() && req.after == AfterSave::Stop;
            let _ = req.done.send(outcome);
            if stop {
                saved = true;
                break r;
            }
        };
        ticker_stop.store(true, Ordering::SeqCst);
        self.chipset.notify();
        let _ = ticker.join();
        self.running.store(false, Ordering::SeqCst);
        let exit = result?;
        let flags = &self.flags;
        let code = flags.exit_code.load(Ordering::SeqCst);
        let reason = if saved {
            StopReason::Saved
        } else if code >= 0 {
            StopReason::GuestExit(code as u8)
        } else if flags.power_off.load(Ordering::SeqCst) {
            StopReason::PoweredOff
        } else if flags.guest_off.load(Ordering::SeqCst) {
            StopReason::GuestPowerOff
        } else if flags.reset.load(Ordering::SeqCst) || flags.keyboard.take_reset_request() {
            StopReason::Reset
        } else {
            match exit {
                CpuExit::Halted => StopReason::Halted,
                CpuExit::StopRequested => StopReason::PoweredOff,
                CpuExit::Shutdown => StopReason::TripleFault,
            }
        };
        Ok(RunReport {
            reason,
            registers: self.vcpus[0].registers().ok(),
            backend: self.vcpus[0].backend_name(),
            elapsed: start.elapsed(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uefi_boot_order_paths() {
        let mut cfg = VmConfig::new("t");
        cfg.boot_order = vec![BootDevice::Cdrom, BootDevice::Floppy, BootDevice::Disk];
        let ide = "/pci@i0cf8/ide@1,1/drive@";
        assert_eq!(
            uefi_boot_order(&cfg, &[0, 1, 3], true),
            ["1/disk@0", "0/disk@0", "0/disk@1", "1/disk@1"].map(|p| format!("{ide}{p}"))
        );
        cfg.storage = StorageController::Virtio;
        assert_eq!(
            uefi_boot_order(&cfg, &[0, 3], true),
            [
                format!("{ide}1/disk@0"),
                "/pci@i0cf8/scsi@8/disk@0,0".into(),
                "/pci@i0cf8/scsi@a/disk@0,0".into(),
            ]
        );
        cfg.storage = StorageController::Sata;
        assert_eq!(
            uefi_boot_order(&cfg, &[3], false),
            ["/pci@i0cf8/pci8086,2922@7/drive@3/disk@0"]
        );
    }
}
