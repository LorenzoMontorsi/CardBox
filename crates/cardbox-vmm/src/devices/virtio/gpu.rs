//! virtio-gpu, 2D only, as the paravirtual side of the VGA card: the guest
//! draws in its own memory and says what changed, and hears from the host
//! which size the screen should have.
//!
//! The PCI function is still a VGA for firmware and systems without the
//! driver; the registers of virtio are in BAR4, with no legacy interface.

use super::queue::{Chain, Queue};
use super::{Device, Interrupts, MmioDevice, STATUS_DRIVER_OK, Transport, resets};
use crate::devices::ioapic::ApicSink;
use crate::devices::monitor::edid;
use crate::devices::pci::{BarSink, PciFunction, PciIrq};
use crate::devices::vga::GraphicsMode;
use crate::memory::GuestMemory;
use cardbox_core::Resolution;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;

const QUEUES: usize = 2;
const CONTROL: usize = 0;
const CURSOR: usize = 1;

const F_EDID: u64 = 1 << 1;
const EVENT_DISPLAY: u32 = 1;
const FLAG_FENCE: u32 = 1;

pub(super) const GET_DISPLAY_INFO: u32 = 0x100;
pub(super) const CREATE_2D: u32 = 0x101;
const UNREF: u32 = 0x102;
pub(super) const SET_SCANOUT: u32 = 0x103;
pub(super) const FLUSH: u32 = 0x104;
pub(super) const TRANSFER: u32 = 0x105;
pub(super) const ATTACH_BACKING: u32 = 0x106;
const DETACH_BACKING: u32 = 0x107;
pub(super) const GET_EDID: u32 = 0x10A;
pub(super) const UPDATE_CURSOR: u32 = 0x300;
const MOVE_CURSOR: u32 = 0x301;

pub(super) const OK: u32 = 0x1100;
const OK_DISPLAY_INFO: u32 = 0x1101;
const OK_EDID: u32 = 0x1104;
const ERR_UNSPEC: u32 = 0x1200;
const ERR_MEMORY: u32 = 0x1201;
const ERR_SCANOUT: u32 = 0x1202;
pub(super) const ERR_RESOURCE: u32 = 0x1203;
const ERR_PARAMETER: u32 = 0x1205;

const HEADER: usize = 24;
const MAX_SIDE: u32 = 8192;
/// Host memory for the images of a guest.
const MAX_BYTES: usize = 256 << 20;
const MAX_IMAGES: usize = 4096;

/// Adds the virtio side to the PCI function of the VGA.
/// PCI vendor and device of the VGA once upgraded to virtio-gpu.
pub const VIRTIO_VGA_ID: (u16, u16) = (0x1AF4, 0x1050);

pub fn upgrade_vga(
    f: &mut PciFunction,
    mmio: BarSink,
    pin: PciIrq,
    sink: Option<ApicSink>,
) -> Interrupts {
    f.set16(0x00, VIRTIO_VGA_ID.0);
    f.set16(0x02, VIRTIO_VGA_ID.1);
    f.set8(0x08, 1); // revision: modern interface only
    f.set8(0x3D, 1); // INTA#
    super::add_interface(f, QUEUES as u16, None, mmio, pin, sink)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct Rect {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

impl Rect {
    fn inside(&self, w: u32, h: u32) -> bool {
        let fits = |at: u32, n: u32, all: u32| at.checked_add(n).is_some_and(|end| end <= all);
        fits(self.x, self.w, w) && fits(self.y, self.h, h)
    }
}

/// An image of the guest: 4 bytes a pixel, kept on the host.
struct ImageData {
    format: u32,
    w: u32,
    h: u32,
    pixels: Vec<u8>,
    /// Where it is in guest memory: (offset in the image, address, bytes).
    backing: Vec<(u64, u64, u32)>,
}

impl ImageData {
    /// Copies the rows of `r` from guest memory, where they start at
    /// `offset`.
    fn transfer(&mut self, r: Rect, offset: u64, mem: &GuestMemory) {
        let stride = self.w as usize * 4;
        let (left, len) = (r.x as usize * 4, r.w as usize * 4);
        if len == stride {
            // Whole rows are one run.
            let start = r.y as usize * stride;
            let end = start + r.h as usize * stride;
            read_backing(&self.backing, offset, &mut self.pixels[start..end], mem);
            return;
        }
        for row in 0..r.h as usize {
            let at = (r.y as usize + row) * stride + left;
            let from = offset + (row * stride) as u64;
            read_backing(&self.backing, from, &mut self.pixels[at..at + len], mem);
        }
    }

    /// Positions of red, green and blue in a pixel; the fourth byte is the
    /// alpha, or nothing.
    fn layout(&self) -> [usize; 3] {
        match self.format {
            1 | 2 => [2, 1, 0],
            3 | 4 => [1, 2, 3],
            67 | 134 => [0, 1, 2],
            _ => [3, 2, 1], // 68, 121
        }
    }
}

fn read_backing(backing: &[(u64, u64, u32)], mut at: u64, out: &mut [u8], mem: &GuestMemory) {
    let mut i = backing.partition_point(|(start, _, len)| start + *len as u64 <= at);
    let mut done = 0;
    while done < out.len() {
        let Some((start, addr, len)) = backing.get(i) else {
            return;
        };
        let skip = at - start;
        let n = ((*len as u64 - skip) as usize).min(out.len() - done);
        mem.read(addr + skip, &mut out[done..done + n]);
        done += n;
        at += n as u64;
        i += 1;
    }
}

#[derive(Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
struct Pointer {
    image: u32,
    x: i32,
    y: i32,
}

/// What the guest has drawn.
#[derive(Default)]
struct Gpu {
    images: HashMap<u32, ImageData>,
    bytes: usize,
    /// The driver runs the screen, no more the VGA.
    active: bool,
    /// The image on the screen (0: none) and the part shown.
    shown: (u32, Rect),
    pointer: Pointer,
    /// Changes with what is to be seen.
    frame: u64,
}

fn word(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4)
        .map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()))
}

fn rect(b: &[u8], at: usize) -> Rect {
    Rect {
        x: word(b, at),
        y: word(b, at + 4),
        w: word(b, at + 8),
        h: word(b, at + 12),
    }
}

impl Gpu {
    /// Runs one command; returns the bytes written to the guest.
    fn request(&mut self, chain: &Chain, screen: Resolution, mem: &GuestMemory) -> usize {
        let c = chain.readable(mem);
        let mut data = Vec::new();
        let kind = if c.len() < HEADER {
            ERR_UNSPEC
        } else {
            self.command(&c, screen, mem, &mut data)
        };
        if kind >= ERR_UNSPEC {
            log::debug!("virtio-gpu: command {:#x} failed: {kind:#x}", word(&c, 0));
        }
        let mut reply = vec![0; HEADER];
        reply[..4].copy_from_slice(&kind.to_le_bytes());
        if word(&c, 4) & FLAG_FENCE != 0 {
            reply[4] = FLAG_FENCE as u8;
            reply[8..HEADER].copy_from_slice(&c[8..HEADER]); // fence and context
        }
        reply.extend(data);
        reply.truncate(chain.writable_len());
        chain.write(mem, &reply)
    }

    fn command(
        &mut self,
        c: &[u8],
        screen: Resolution,
        mem: &GuestMemory,
        reply: &mut Vec<u8>,
    ) -> u32 {
        match word(c, 0) {
            GET_DISPLAY_INFO => {
                reply.resize(16 * 24, 0);
                let size = [screen.width as u32, screen.height as u32, 1];
                for (i, v) in size.iter().enumerate() {
                    reply[8 + 4 * i..12 + 4 * i].copy_from_slice(&v.to_le_bytes());
                }
                OK_DISPLAY_INFO
            }
            GET_EDID => {
                if word(c, 24) != 0 {
                    return ERR_SCANOUT;
                }
                let e = edid(screen);
                reply.extend((e.len() as u32).to_le_bytes());
                reply.extend([0; 4]);
                reply.extend(e);
                reply.resize(8 + 1024, 0);
                OK_EDID
            }
            CREATE_2D => self.create(word(c, 24), word(c, 28), word(c, 32), word(c, 36)),
            UNREF => match self.images.remove(&word(c, 24)) {
                Some(image) => {
                    self.bytes -= image.pixels.len();
                    if self.shown.0 == word(c, 24) {
                        self.shown.0 = 0;
                        self.frame += 1;
                    }
                    OK
                }
                None => ERR_RESOURCE,
            },
            SET_SCANOUT => {
                let (r, scanout, id) = (rect(c, 24), word(c, 40), word(c, 44));
                if scanout != 0 {
                    return ERR_SCANOUT;
                }
                if id != 0 {
                    let Some(image) = self.images.get(&id) else {
                        return ERR_RESOURCE;
                    };
                    if r.w == 0 || r.h == 0 || !r.inside(image.w, image.h) {
                        return ERR_PARAMETER;
                    }
                }
                if !self.active {
                    log::info!("virtio-gpu: the driver of the guest runs the screen");
                }
                self.active = true;
                if self.shown != (id, r) {
                    log::debug!("virtio-gpu: image {id} on the screen, {}x{}", r.w, r.h);
                    self.shown = (id, r);
                    self.frame += 1;
                }
                OK
            }
            FLUSH => {
                let id = word(c, 40);
                if !self.images.contains_key(&id) {
                    return ERR_RESOURCE;
                }
                if self.shown.0 == id {
                    self.frame += 1;
                }
                OK
            }
            TRANSFER => {
                let (r, id) = (rect(c, 24), word(c, 48));
                let offset = word(c, 40) as u64 | (word(c, 44) as u64) << 32;
                let Some(image) = self.images.get_mut(&id) else {
                    return ERR_RESOURCE;
                };
                if !r.inside(image.w, image.h) || offset > MAX_BYTES as u64 {
                    return ERR_PARAMETER;
                }
                image.transfer(r, offset, mem);
                OK
            }
            ATTACH_BACKING => {
                let Some(image) = self.images.get_mut(&word(c, 24)) else {
                    return ERR_RESOURCE;
                };
                let entries = c[32.min(c.len())..].chunks_exact(16);
                if entries.len() < word(c, 28) as usize {
                    return ERR_PARAMETER;
                }
                let mut at = 0;
                image.backing.clear();
                for e in entries.take(word(c, 28) as usize) {
                    let addr = u64::from_le_bytes(e[..8].try_into().unwrap());
                    let len = word(e, 8);
                    if addr.checked_add(len as u64).is_none() {
                        image.backing.clear();
                        return ERR_PARAMETER;
                    }
                    image.backing.push((at, addr, len));
                    at += len as u64;
                }
                OK
            }
            DETACH_BACKING => match self.images.get_mut(&word(c, 24)) {
                Some(image) => {
                    image.backing.clear();
                    OK
                }
                None => ERR_RESOURCE,
            },
            kind @ (UPDATE_CURSOR | MOVE_CURSOR) => {
                self.pointer.x = word(c, 28) as i32;
                self.pointer.y = word(c, 32) as i32;
                if kind == UPDATE_CURSOR {
                    self.pointer.image = word(c, 40);
                }
                self.frame += 1;
                OK
            }
            _ => ERR_UNSPEC,
        }
    }

    fn create(&mut self, id: u32, format: u32, w: u32, h: u32) -> u32 {
        if id == 0 || self.images.contains_key(&id) {
            return ERR_RESOURCE;
        }
        let known = matches!(format, 1..=4 | 67 | 68 | 121 | 134);
        if !known || !(1..=MAX_SIDE).contains(&w) || !(1..=MAX_SIDE).contains(&h) {
            return ERR_PARAMETER;
        }
        let bytes = w as usize * h as usize * 4;
        if self.bytes + bytes > MAX_BYTES || self.images.len() >= MAX_IMAGES {
            return ERR_MEMORY;
        }
        self.bytes += bytes;
        let image = ImageData {
            format,
            w,
            h,
            pixels: vec![0; bytes],
            backing: Vec::new(),
        };
        self.images.insert(id, image);
        OK
    }

    /// Draws the screen as RGB.
    fn render(&self, out: &mut Vec<u8>) -> Option<GraphicsMode> {
        if !self.active {
            return None;
        }
        out.clear();
        let (id, r) = self.shown;
        let Some(image) = self.images.get(&id) else {
            // Switched off.
            let (w, h) = (r.w.max(640) as usize, r.h.max(480) as usize);
            out.resize(w * h * 3, 0);
            return Some(GraphicsMode::on_host(w, h));
        };
        let (w, h) = (r.w as usize, r.h as usize);
        let [red, green, blue] = image.layout();
        let stride = image.w as usize * 4;
        out.resize(w * h * 3, 0);
        for (row, line) in out.chunks_exact_mut(w * 3).enumerate() {
            let from = (r.y as usize + row) * stride + r.x as usize * 4;
            let pixels = image.pixels[from..from + w * 4].chunks_exact(4);
            for (o, p) in line.chunks_exact_mut(3).zip(pixels) {
                o.copy_from_slice(&[p[red], p[green], p[blue]]);
            }
        }
        self.draw_pointer(out, w, h);
        Some(GraphicsMode::on_host(w, h))
    }

    fn draw_pointer(&self, out: &mut [u8], w: usize, h: usize) {
        let Some(image) = self.images.get(&self.pointer.image) else {
            return;
        };
        // Linux gives pointers with alpha a format without.
        let rgb = image.layout();
        let alpha = 6 - rgb.iter().sum::<usize>();
        for (i, p) in image.pixels.chunks_exact(4).enumerate() {
            let x = self.pointer.x as i64 + i as i64 % image.w as i64;
            let y = self.pointer.y as i64 + i as i64 / image.w as i64;
            if !(0..w as i64).contains(&x) || !(0..h as i64).contains(&y) {
                continue;
            }
            // Colours come multiplied by the alpha already.
            let rest = 255 - p[alpha] as u32;
            let at = (y as usize * w + x as usize) * 3;
            for (o, c) in out[at..at + 3].iter_mut().zip(rgb) {
                *o = (p[c] as u32 + *o as u32 * rest / 255).min(255) as u8;
            }
        }
    }
}

/// The queue side; commands run on a thread of the device.
struct Front {
    /// The size the host wants for the screen.
    screen: Resolution,
    events: u32,
    /// Queues notified since they were last found empty.
    pending: bool,
    busy: bool,
    stop: bool,
}

impl Device for Front {
    fn features(&self) -> u64 {
        F_EDID
    }

    fn queues(&self) -> usize {
        QUEUES
    }

    fn config(&self) -> Vec<u8> {
        // Events, events to clear, screens, 3D capability sets.
        [self.events, 0, 1, 0]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect()
    }

    fn write_config(&mut self, at: usize, value: u32) {
        if at == 4 {
            self.events &= !value;
        }
    }

    fn notify(&mut self, _q: usize, _queues: &mut [Queue], _mem: &GuestMemory) -> bool {
        self.pending = true;
        false // the thread raises the interrupts
    }

    fn reset(&mut self) {
        self.pending = false;
        self.events = 0;
    }
}

struct Shared {
    transport: Mutex<Transport<Front>>,
    /// Taken after `transport`, or alone.
    gpu: Mutex<Gpu>,
    notified: Condvar,
    /// A command ended.
    ended: Condvar,
}

impl Shared {
    fn transport(&self) -> MutexGuard<'_, Transport<Front>> {
        self.transport.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn gpu(&self) -> MutexGuard<'_, Gpu> {
        self.gpu.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait(&self, until: impl Fn(&Front) -> bool) -> MutexGuard<'_, Transport<Front>> {
        self.ended
            .wait_while(self.transport(), |t| !until(&t.dev))
            .unwrap_or_else(|e| e.into_inner())
    }

    fn run(&self) {
        let mut guard = self.transport();
        while !guard.dev.stop {
            if !guard.dev.pending {
                guard = self.notified.wait(guard).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            let t = &mut *guard;
            let next = [CURSOR, CONTROL]
                .into_iter()
                .find_map(|q| Some((q, t.queues[q].pop(&t.mem)?)));
            let Some((q, chain)) = next else {
                t.dev.pending = false;
                self.ended.notify_all();
                continue;
            };
            t.dev.busy = true;
            let (mem, screen) = (t.mem.clone(), t.dev.screen);
            drop(guard);
            let n = self.gpu().request(&chain, screen, &mem);
            guard = self.transport();
            guard.dev.busy = false;
            guard.queues[q].push(&mem, chain.head, n as u32);
            guard.interrupt(q);
            self.ended.notify_all();
        }
    }
}

/// The virtio side of the video card: its BAR4.
pub struct VirtioGpu {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

/// Reaches the screen from another thread.
#[derive(Clone)]
pub struct GpuHandle {
    shared: Weak<Shared>,
    paused: Arc<AtomicBool>,
}

impl VirtioGpu {
    pub fn new(mem: Arc<GuestMemory>, irq: Interrupts, screen: Resolution) -> Self {
        let front = Front {
            screen,
            events: 0,
            pending: false,
            busy: false,
            stop: false,
        };
        let shared = Arc::new(Shared {
            transport: Mutex::new(Transport::new(mem, irq, front)),
            gpu: Mutex::default(),
            notified: Condvar::new(),
            ended: Condvar::new(),
        });
        let run = shared.clone();
        let thread = std::thread::Builder::new()
            .name("cardbox-virtio-gpu".into())
            .spawn(move || run.run())
            .expect("cannot start the video thread");
        VirtioGpu {
            shared,
            thread: Some(thread),
        }
    }

    pub fn handle(&self, paused: Arc<AtomicBool>) -> GpuHandle {
        GpuHandle {
            shared: Arc::downgrade(&self.shared),
            paused,
        }
    }

    fn drain(&self) -> MutexGuard<'_, Transport<Front>> {
        self.shared.wait(|d| !d.pending && !d.busy)
    }
}

impl Drop for VirtioGpu {
    fn drop(&mut self) {
        self.shared.transport().dev.stop = true;
        self.shared.notified.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl GpuHandle {
    /// A number that changes with the picture, while the driver of the
    /// guest runs the screen.
    pub fn frame(&self) -> Option<u64> {
        let shared = self.shared.upgrade()?;
        let gpu = shared.gpu();
        gpu.active.then_some(gpu.frame)
    }

    pub fn render(&self, rgb: &mut Vec<u8>) -> Option<GraphicsMode> {
        self.shared.upgrade()?.gpu().render(rgb)
    }

    /// Size of the picture, while the driver of the guest runs the screen.
    pub fn size(&self) -> Option<(usize, usize)> {
        let shared = self.shared.upgrade()?;
        let gpu = shared.gpu();
        let (_, r) = gpu.shown;
        gpu.active.then_some((r.w as usize, r.h as usize))
    }

    /// Asks the guest for another size. False: not now, the machine is
    /// paused.
    pub fn set_screen(&self, size: Resolution) -> bool {
        let Some(shared) = self.shared.upgrade() else {
            return false;
        };
        let mut t = shared.transport();
        if self.paused.load(Ordering::SeqCst) {
            return false;
        }
        if t.dev.screen != size {
            log::debug!("virtio-gpu: the screen should be {size}");
            t.dev.screen = size;
            if t.status & STATUS_DRIVER_OK != 0 {
                t.dev.events |= EVENT_DISPLAY;
                t.config_changed();
            }
        }
        true
    }
}

impl MmioDevice for VirtioGpu {
    // The pixels are not saved: they are read again from guest memory.
    fn save(&mut self, w: &mut crate::state::StateWriter) {
        let t = self.drain();
        t.save(w);
        w.put(&(t.dev.screen, t.dev.events));
        let gpu = self.shared.gpu();
        crate::save_fields!(w, gpu; active, shown, pointer);
        w.put(&(gpu.images.len() as u32));
        for (id, i) in &gpu.images {
            w.put(&(*id, i.format, i.w, i.h));
            w.put(&i.backing);
        }
    }

    fn load(&mut self, r: &mut crate::state::StateReader) -> crate::Result<()> {
        let mut t = self.drain();
        t.load(r)?;
        (t.dev.screen, t.dev.events) = r.get()?;
        let mut gpu = self.shared.gpu();
        *gpu = Gpu::default();
        crate::load_fields!(r, gpu; active, shown, pointer);
        for _ in 0..r.get::<u32>()? {
            let (id, format, w, h) = r.get()?;
            if gpu.create(id, format, w, h) != OK {
                return Err(crate::VmmError::State("a wrong image".into()));
            }
            let image = gpu.images.get_mut(&id).unwrap();
            image.backing = r.get()?;
            image.transfer(Rect { x: 0, y: 0, w, h }, 0, &t.mem);
        }
        let (id, shown) = gpu.shown;
        if gpu
            .images
            .get(&id)
            .is_some_and(|i| !shown.inside(i.w, i.h) || shown.w == 0)
        {
            return Err(crate::VmmError::State("a wrong screen".into()));
        }
        Ok(())
    }

    fn mmio_read(&mut self, offset: u64, data: &mut [u8]) {
        self.shared.transport().mmio_read(offset, data)
    }

    fn mmio_write(&mut self, offset: u64, data: &[u8]) {
        let mut t = self.shared.transport();
        if resets(offset, data) {
            // Over when the status reads 0: wait for the command that is
            // using guest memory.
            t.dev.pending = false;
            drop(t);
            t = self.shared.wait(|d| !d.busy);
            let mut gpu = self.shared.gpu();
            let frame = gpu.frame + 1;
            *gpu = Gpu {
                frame,
                ..Gpu::default()
            };
        }
        t.mmio_write(offset, data);
        if t.dev.pending {
            self.shared.notified.notify_all();
        }
    }
}
