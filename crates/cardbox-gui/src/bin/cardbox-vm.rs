//! `cardbox-vm`: runs one virtual machine in a window (the CardBox
//! equivalent of VirtualBoxVM). The guest's text screen is drawn with the
//! VGA BIOS font, graphics modes (VGA 256 colours, VBE) from the video
//! memory, and the keyboard is forwarded as PS/2 scan codes.
//!
//! COM1 goes to stdout and stdin feeds it, so the manager's console tab
//! keeps working when it starts machines through this program.
//!
//! Usage: `cardbox-vm [--home DIR] [--firmware-log FILE] [--type SECONDS:TEXT]... [--attach] <machine>`

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use anyhow::{bail, Context, Result};
use cardbox_core::{ClipboardMode, GraphicsCard, Resolution, VmManager};
use cardbox_vmm::devices::i8042::{I8042, MOUSE_LEFT, MOUSE_MIDDLE, MOUSE_RIGHT};
use cardbox_vmm::remote::ViewerClient;
use cardbox_vmm::{
    AfterSave, AgentHandle, AgentLink, CdDrive, Display, GpuHandle, Machine2, MachineOptions,
    PausedHook, Pointer, SerialInput, StopHandle, StopReason,
};
use lang::{tr, ts};
use physical_keys::PhysicalKeys;
use slint::winit_030::winit::dpi::PhysicalPosition;
use slint::winit_030::winit::event::{ElementState, WindowEvent};
use slint::winit_030::winit::keyboard::{KeyCode, PhysicalKey};
use slint::winit_030::winit::window::CursorGrabMode;
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::{
    CloseRequestResponse, ComponentHandle, Image, Rgb8Pixel, SharedPixelBuffer, Timer, TimerMode,
};
use std::cell::Cell;
use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Writes to the console of the manager, if it is still there: `eprintln!`
/// panics once it has been closed, and the machine would end with its window
/// open on the last picture, instead of restarting or closing.
macro_rules! say {
    ($($text:tt)*) => {{
        let _ = writeln!(std::io::stderr(), $($text)*);
    }};
}

#[path = "../bmp.rs"]
mod bmp;
#[path = "../host_audio.rs"]
mod host_audio;
#[path = "../lang.rs"]
mod lang;
#[path = "../physical_keys.rs"]
mod physical_keys;

slint::include_modules!();

/// Handles of the machine that is currently running (rebuilt on reset).
#[derive(Default)]
struct Current {
    display: Option<Display>,
    keyboard: Option<I8042>,
    pointer: Option<Pointer>,
    stop: Option<StopHandle>,
    cd_drive: Option<Arc<CdDrive>>,
    agent: Option<AgentHandle>,
    /// The same for every machine: the clipboard outlives a reset.
    link: Arc<AgentLink>,
    /// Name of the disc in the CD drive.
    disc: String,
    backend: &'static str,
    firmware: String,
    finished: Option<String>,
    /// A save or snapshot is running.
    busy: bool,
    /// Shown in the status bar for a few seconds.
    notice: Option<(String, Instant)>,
    /// With --attach: the machine runs in another process (started without
    /// a window) and this window only shows it.
    remote: Option<Arc<ViewerClient>>,
}

impl Current {
    fn notify(&mut self, text: String) {
        self.notice = Some((text, Instant::now()));
    }

    fn push_keys(&self, codes: &[u8]) {
        if let Some(k) = &self.keyboard {
            k.push_scancodes(codes);
        } else if let Some(r) = &self.remote {
            r.push_scancodes(codes);
        }
    }

    fn point(&self, x: f64, y: f64, buttons: u8, wheel: i32) {
        if let Some(p) = &self.pointer {
            p.update(x, y, buttons, wheel);
        } else if let Some(r) = &self.remote {
            r.pointer(x, y, buttons, wheel);
        }
    }

    fn warp_to(&self, x: f64, y: f64) {
        if let Some(p) = &self.pointer {
            p.warp_to(x, y);
        } else if let Some(r) = &self.remote {
            r.warp_to(x, y);
        }
    }

    fn absolute(&self) -> bool {
        match (&self.pointer, &self.remote) {
            (Some(p), _) => p.absolute(),
            (None, Some(r)) => r.absolute(),
            _ => false,
        }
    }
}

type Shared = Arc<Mutex<Current>>;

struct Args {
    home: Option<PathBuf>,
    firmware_log: Option<PathBuf>,
    /// Keys to type after a delay in seconds.
    typed: Vec<(f64, Vec<Vec<u8>>)>,
    vm: String,
    /// Show a machine already running without a window.
    attach: bool,
}

fn parse_args() -> Result<Args> {
    let mut home = std::env::var_os("CARDBOX_HOME").map(PathBuf::from);
    let mut firmware_log = None;
    let mut typed = Vec::new();
    let mut vm = None;
    let mut attach = false;
    let mut it = std::env::args_os().skip(1);
    while let Some(a) = it.next() {
        match a.to_str() {
            Some("--attach") => attach = true,
            Some("--home") => home = Some(it.next().context("--home needs a folder")?.into()),
            Some("--firmware-log") => {
                firmware_log = Some(it.next().context("--firmware-log needs a file")?.into())
            }
            Some("--type") => {
                let t = it.next().context("--type needs SECONDS:TEXT")?;
                let (delay, text) = t
                    .to_str()
                    .and_then(|t| t.split_once(':'))
                    .and_then(|(d, text)| Some((d.trim().parse::<f64>().ok()?, text)))
                    .filter(|(d, _)| (0.0..1e6).contains(d))
                    .with_context(|| format!("--type {t:?}: expected SECONDS:TEXT"))?;
                let keys =
                    cardbox_vmm::devices::keymap::type_text(text).map_err(anyhow::Error::msg)?;
                typed.push((delay, keys));
            }
            Some("-h" | "--help") => {
                println!(
                    "usage: cardbox-vm [--home DIR] [--firmware-log FILE] [--type SECONDS:TEXT]... [--attach] <machine>"
                );
                std::process::exit(0);
            }
            _ if vm.is_none() => vm = Some(a.to_string_lossy().into_owned()),
            _ => bail!("unexpected argument {a:?}"),
        }
    }
    Ok(Args {
        home,
        firmware_log,
        typed,
        attach,
        vm: vm.context("give the name of the machine to start")?,
    })
}

/// Runs the machine until it powers off; a guest reset restarts it.
fn machine_thread(
    manager: VmManager,
    name: String,
    args_log: Option<PathBuf>,
    shared: Shared,
    input: SerialInput,
) {
    let result = (|| -> Result<String> {
        let mut cfg = manager.get(&name)?;
        let _lock = manager.lock(&cfg.name)?;
        let audio = host_audio::start();
        loop {
            let mut opts = MachineOptions::new(Box::new(std::io::stdout()));
            opts.serial_in = input.clone();
            opts.audio = audio.clone();
            opts.agent = {
                let mut c = shared.lock().unwrap();
                c.disc = cfg.cdrom.as_deref().map(disc_name).unwrap_or_default();
                c.link.clone()
            };
            opts.agent.set_mode(cfg.clipboard);
            if let Some(p) = &args_log {
                opts.firmware_log = Some(Box::new(
                    std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(p)?,
                ));
            }
            let mut machine = Machine2::from_config(&manager, &cfg, opts)?;
            let saved = manager.saved_state_path(&cfg.name);
            let resumed = saved.is_file();
            if resumed {
                machine.restore_state(&saved).with_context(|| {
                    ts!("impossibile riprendere lo stato salvato (scartalo dal manager per riavviare da zero)", "cannot resume the saved state (discard it from the manager to start from scratch)")
                })?;
                // The disks move on from here: the state is used once.
                std::fs::remove_file(&saved)?;
            }
            say!(
                "[cardbox] {} '{}' (backend {}, firmware {})",
                if resumed { "resuming" } else { "starting" },
                cfg.name,
                machine.backend_name(),
                machine.firmware()
            );
            {
                let mut c = shared.lock().unwrap();
                c.display = Some(machine.display());
                c.keyboard = Some(machine.keyboard());
                c.pointer = Some(machine.pointer());
                c.stop = Some(machine.stop_handle());
                c.cd_drive = Some(machine.cd_drive());
                c.agent = machine.agent();
                c.backend = machine.backend_name();
                c.firmware = machine.firmware().to_string();
            }
            let report = machine.run()?;
            std::io::stdout().flush().ok();
            say!(
                "[cardbox] '{}' stopped: {} after {:.2?}",
                cfg.name, report.reason, report.elapsed
            );
            let host_stop = shared
                .lock()
                .unwrap()
                .stop
                .as_ref()
                .is_some_and(|s| s.power_off_requested());
            match report.reason {
                StopReason::Reset if !host_stop => {
                    say!("[cardbox] restarting '{}'", cfg.name);
                    // A snapshot may have changed the disk images, or the
                    // user the CD.
                    cfg = manager.get(&name)?;
                    continue;
                }
                StopReason::Saved => return Ok("SAVED".into()),
                r => return Ok(r.to_string()),
            }
        }
    })();
    let msg = match result {
        Ok(reason) if reason == "SAVED" => ts!(
            "Stato della macchina salvato.",
            "State of the machine saved."
        )
        .to_string(),
        Ok(reason) => tr!("Macchina spenta: {reason}.", "Machine off: {reason}."),
        Err(e) => {
            say!("error: {e:#}");
            tr!("Errore: {e:#}", "Error: {e:#}")
        }
    };
    shared.lock().unwrap().finished = Some(msg);
    let _ = slint::invoke_from_event_loop(|| {});
}

/// Draws the guest screen: text with the 8x16 VGA font, or a graphics
/// mode converted to RGB by the VGA device.
struct Renderer {
    font: Vec<u8>,
    last: Option<(Vec<u16>, Option<(usize, usize)>, bool, [u32; 16])>,
    /// The last graphics frame shown: (width, height, RGB).
    last_frame: Option<(usize, usize, Vec<u8>)>,
    /// Its number, if virtio-gpu drew it.
    drawn: Option<u64>,
    frame: Vec<u8>,
    start: Instant,
}

impl Renderer {
    /// Some(Some(image)) when the screen changed, Some(None) in a mode
    /// that cannot be shown, None when nothing changed.
    fn render(&mut self, display: &Display) -> Option<Option<Image>> {
        let Some(screen) = display.text_screen() else {
            self.last = None;
            return self.render_graphics(display);
        };
        self.last_frame = None;
        let (palette, blink_enabled) = display.text_palette();
        let blink_phase = (self.start.elapsed().as_millis() / 270) % 2 == 0;
        let key = (screen.cells.clone(), screen.cursor, blink_phase, palette);
        if self.last.as_ref() == Some(&key) {
            return None; // unchanged
        }
        self.last = Some(key);
        let (w, h) = (screen.cols * 8, screen.rows * 16);
        let mut buf = SharedPixelBuffer::<Rgb8Pixel>::new(w as u32, h as u32);
        let px = buf.make_mut_slice();
        let rgb = |c: u32| Rgb8Pixel::new((c >> 16) as u8, (c >> 8) as u8, c as u8);
        for row in 0..screen.rows {
            for col in 0..screen.cols {
                let cell = screen.cells[row * screen.cols + col];
                let ch = (cell & 0xFF) as usize;
                let attr = (cell >> 8) as u8;
                let fg = rgb(palette[(attr & 0x0F) as usize]);
                let (bg_index, blink) = if blink_enabled {
                    (attr >> 4 & 7, attr & 0x80 != 0)
                } else {
                    (attr >> 4, false)
                };
                let bg = rgb(palette[bg_index as usize]);
                let hidden = blink && !blink_phase;
                let cursor_here = screen.cursor == Some((col, row)) && blink_phase;
                for y in 0..16 {
                    let bits = self.font.get(ch * 16 + y).copied().unwrap_or(0);
                    let line = &mut px[(row * 16 + y) * w + col * 8..][..8];
                    for (x, p) in line.iter_mut().enumerate() {
                        let on = (bits >> (7 - x)) & 1 != 0 && !hidden;
                        *p = if on || (cursor_here && y >= 14) {
                            fg
                        } else {
                            bg
                        };
                    }
                }
            }
        }
        Some(Some(Image::from_rgb8(buf)))
    }

    fn render_graphics(&mut self, display: &Display) -> Option<Option<Image>> {
        // The driver of virtio-gpu says when something changed.
        let drawn = display.gpu().and_then(|g| g.frame());
        if drawn.is_some() && drawn == self.drawn && self.last_frame.is_some() {
            return None;
        }
        self.drawn = drawn;
        let Some(mode) = display.render_graphics(&mut self.frame) else {
            self.last_frame = None;
            return Some(None);
        };
        let (w, h) = (mode.width, mode.height);
        if let Some((lw, lh, last)) = &self.last_frame {
            if (*lw, *lh) == (w, h) && *last == self.frame {
                return None;
            }
        }
        let mut buf = SharedPixelBuffer::<Rgb8Pixel>::new(w as u32, h as u32);
        buf.make_mut_bytes().copy_from_slice(&self.frame);
        match &mut self.last_frame {
            Some((lw, lh, last)) => {
                (*lw, *lh) = (w, h);
                last.clear();
                last.extend_from_slice(&self.frame);
            }
            None => self.last_frame = Some((w, h, self.frame.clone())),
        }
        Some(Some(Image::from_rgb8(buf)))
    }
}

/// Logical pixels of wheel motion per wheel click.
const WHEEL_STEP: f32 = 40.0;

#[derive(Default)]
struct MouseState {
    /// Last position over the guest screen, 0..1 (None: outside it).
    pos: Option<(f64, f64)>,
    buttons: u8,
    wheel_accum: f32,
}

impl MouseState {
    fn send(&self, shared: &Shared, wheel: i32) {
        let Some((x, y)) = self.pos else { return };
        shared.lock().unwrap().point(x, y, self.buttons, wheel);
    }
}

/// Makes the resolution of the guest follow the window.
struct Follow {
    /// Size of the screen area last seen, and since when.
    area: (u32, u32),
    since: Instant,
}

/// The resolution for a screen area of `area` physical pixels. Some drivers
/// want a width multiple of 8.
fn resolution_for(area: (u32, u32)) -> Resolution {
    Resolution {
        width: area.0.clamp(640, 3840) as u16 & !7,
        height: area.1.clamp(480, 2160) as u16,
    }
}

/// Whether a picture of `size` fills `area` but for a few pixels.
fn fills(size: (u32, u32), area: (u32, u32)) -> bool {
    let near = |a: u32, s: u32| a >= s && a - s < 8;
    near(area.0, size.0) && near(area.1, size.1)
}

/// Gives the window the size that shows `r` pixel by pixel, or what fits
/// in the monitor. False: the window is not on a monitor yet.
fn fit_window(ui: &VmWindow, r: Resolution) -> bool {
    let monitor = ui
        .window()
        .with_winit_window(|w| w.current_monitor().map(|m| m.size()))
        .flatten();
    let Some(monitor) = monitor.filter(|m| m.width > 0) else {
        return false;
    };
    let k = ui.window().scale_factor();
    let now = ui.window().size();
    let header = now.height as f32 - ui.get_screen_height() * k;
    let room = (
        monitor.width as f32 * 0.9,
        monitor.height as f32 * 0.85 - header,
    );
    let (w, h) = (r.width as f32, r.height as f32);
    let scale = (room.0 / w).min(room.1 / h).min(1.0);
    ui.window().set_size(slint::PhysicalSize::new(
        (w * scale) as u32,
        (h * scale + header).round() as u32,
    ));
    true
}

impl Follow {
    fn new() -> Self {
        Follow {
            area: (0, 0),
            since: Instant::now(),
        }
    }

    /// Called often. Waits for the window to keep its size for a moment:
    /// every change makes the guest redraw everything.
    fn update(&mut self, area: (u32, u32), gpu: &GpuHandle) {
        if area != self.area {
            self.area = area;
            self.since = Instant::now();
        }
        if self.since.elapsed() >= Duration::from_millis(300) && area.0 > 0 {
            // Nothing happens if it is the size already asked for.
            gpu.set_screen(resolution_for(area));
        }
    }
}

/// Captures or releases the host pointer for the guest's relative (PS/2)
/// mouse: confines and hides the cursor, or frees it again.
fn set_capture(ui: &VmWindow, on: bool) {
    ui.window().with_winit_window(|w| {
        if on {
            let _ = w
                .set_cursor_grab(CursorGrabMode::Confined)
                .or_else(|_| w.set_cursor_grab(CursorGrabMode::Locked));
            w.set_cursor_visible(false);
        } else {
            let _ = w.set_cursor_grab(CursorGrabMode::None);
            w.set_cursor_visible(true);
        }
    });
    ui.set_captured(on);
}

/// Where (`x`, `y`) falls on an image of `size` drawn with `image-fit:
/// contain`, or pixel by pixel if `exact`, in an area, all in physical
/// pixels: as fractions of the image (None outside).
fn image_position(
    (x, y): (f32, f32),
    area: (f32, f32),
    size: (usize, usize),
    exact: bool,
) -> Option<(f64, f64)> {
    let (iw, ih) = (size.0.max(1) as f32, size.1.max(1) as f32);
    let scale = if exact {
        1.0
    } else {
        (area.0 / iw).min(area.1 / ih)
    };
    if scale <= 0.0 {
        return None;
    }
    let (dw, dh) = (iw * scale, ih * scale);
    let (ox, oy) = ((area.0 - dw) / 2.0, (area.1 - dh) / 2.0);
    let (fx, fy) = ((x - ox) / dw, (y - oy) / dh);
    ((-0.02..=1.02).contains(&fx) && (-0.02..=1.02).contains(&fy))
        .then(|| (fx.clamp(0.0, 1.0) as f64, fy.clamp(0.0, 1.0) as f64))
}

/// PC/AT scan code set 1 for a Slint key text: (code, extended).
fn scancode(text: &str) -> Option<(u8, bool, bool)> {
    use slint::platform::Key;
    let mut chars = text.chars();
    let c = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    let special: &[(Key, u8, bool)] = &[
        (Key::Escape, 0x01, false),
        (Key::Backspace, 0x0E, false),
        (Key::Tab, 0x0F, false),
        (Key::Return, 0x1C, false),
        (Key::Control, 0x1D, false),
        (Key::ControlR, 0x1D, true),
        (Key::Shift, 0x2A, false),
        (Key::ShiftR, 0x36, false),
        (Key::Alt, 0x38, false),
        (Key::AltGr, 0x38, true),
        (Key::Space, 0x39, false),
        (Key::CapsLock, 0x3A, false),
        (Key::F1, 0x3B, false),
        (Key::F2, 0x3C, false),
        (Key::F3, 0x3D, false),
        (Key::F4, 0x3E, false),
        (Key::F5, 0x3F, false),
        (Key::F6, 0x40, false),
        (Key::F7, 0x41, false),
        (Key::F8, 0x42, false),
        (Key::F9, 0x43, false),
        (Key::F10, 0x44, false),
        (Key::F11, 0x57, false),
        (Key::F12, 0x58, false),
        (Key::Home, 0x47, true),
        (Key::UpArrow, 0x48, true),
        (Key::PageUp, 0x49, true),
        (Key::LeftArrow, 0x4B, true),
        (Key::RightArrow, 0x4D, true),
        (Key::End, 0x4F, true),
        (Key::DownArrow, 0x50, true),
        (Key::PageDown, 0x51, true),
        (Key::Insert, 0x52, true),
        (Key::Delete, 0x53, true),
        (Key::Meta, 0x5B, true),
    ];
    for &(k, code, ext) in special {
        if char::from(k) == c {
            return Some((code, ext, false));
        }
    }
    // Printable characters, US layout: (unshifted, shifted) per key.
    const KEYS: &[(u8, char, char)] = &[
        (0x02, '1', '!'),
        (0x03, '2', '@'),
        (0x04, '3', '#'),
        (0x05, '4', '$'),
        (0x06, '5', '%'),
        (0x07, '6', '^'),
        (0x08, '7', '&'),
        (0x09, '8', '*'),
        (0x0A, '9', '('),
        (0x0B, '0', ')'),
        (0x0C, '-', '_'),
        (0x0D, '=', '+'),
        (0x1A, '[', '{'),
        (0x1B, ']', '}'),
        (0x27, ';', ':'),
        (0x28, '\'', '"'),
        (0x29, '`', '~'),
        (0x2B, '\\', '|'),
        (0x33, ',', '<'),
        (0x34, '.', '>'),
        (0x35, '/', '?'),
    ];
    const LETTERS: &[u8; 26] = &[
        0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, 0x31, 0x18,
        0x19, 0x10, 0x13, 0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C,
    ];
    if c.is_ascii_lowercase() {
        return Some((LETTERS[(c as u8 - b'a') as usize], false, false));
    }
    if c.is_ascii_uppercase() {
        return Some((LETTERS[(c as u8 - b'A') as usize], false, true));
    }
    // Ctrl+letter arrives as a control character.
    if (1..=26).contains(&(c as u32)) && c != '\t' && c != '\r' && c != '\u{8}' {
        return Some((LETTERS[c as usize - 1], false, false));
    }
    KEYS.iter().find_map(|&(code, lo, hi)| {
        (c == lo)
            .then_some((code, false, false))
            .or((c == hi).then_some((code, false, true)))
    })
}

/// Converts host key events to guest scan codes. The host keyboard layout
/// is already applied to the text Slint delivers, so characters are typed
/// with the shift state they need on the guest's US layout.
#[derive(Default)]
struct KeyboardState {
    shift: bool,
    tapped: HashSet<String>,
}

impl KeyboardState {
    fn event(&mut self, text: &str, pressed: bool) -> Vec<u8> {
        let Some((code, ext, needs_shift)) = scancode(text) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let key = |out: &mut Vec<u8>, code: u8, ext: bool, down: bool| {
            if ext {
                out.push(0xE0);
            }
            out.push(if down { code } else { code | 0x80 });
        };
        let is_shift = code == 0x2A || code == 0x36;
        if is_shift {
            self.shift = pressed;
            key(&mut out, code, ext, pressed);
            return out;
        }
        let printable = !ext
            && text
                .chars()
                .next()
                .is_some_and(|c| !c.is_control() && c != ' ');
        if printable && needs_shift != self.shift {
            // Type it as a whole with the right shift state.
            if pressed {
                key(&mut out, 0x2A, false, needs_shift);
                key(&mut out, code, false, true);
                key(&mut out, code, false, false);
                key(&mut out, 0x2A, false, self.shift);
                self.tapped.insert(text.to_string());
            }
            return out;
        }
        if !pressed && self.tapped.remove(text) {
            return out;
        }
        key(&mut out, code, ext, pressed);
        out
    }
}

/// Snapshot of the running machine, named "Snapshot N": its state is
/// written while it is paused, then it goes on with new differential
/// disks. Returns the name.
fn live_snapshot(stop: &StopHandle, home: &std::path::Path, vm: &str) -> Result<String> {
    let manager = VmManager::new(home)?;
    let taken: HashSet<String> = manager
        .get(vm)?
        .snapshots
        .into_iter()
        .map(|s| s.name)
        .collect();
    let name = (1..)
        .map(|n| format!("Snapshot {n}"))
        .find(|n| !taken.contains(n))
        .unwrap();
    let (mut info, state) = manager.begin_snapshot(vm, &name, "")?;
    info.running = true;
    let (home, vm_name, done) = (home.to_path_buf(), vm.to_string(), info.clone());
    let hook: PausedHook = Box::new(move |disks| {
        let m = VmManager::new(home).map_err(|e| e.to_string())?;
        m.finish_snapshot(&vm_name, &done, Some(disks))
            .map_err(|e| e.to_string())
    });
    let r = stop
        .save_state(state, AfterSave::Resume, Some(hook))
        .recv()
        .context(ts!("la macchina si è fermata", "the machine has stopped"))?;
    if r.is_err() {
        manager.abandon_snapshot(vm, &info);
    }
    r?;
    Ok(name)
}

/// How the disc in the drive is called in the menu.
fn disc_name(image: &Path) -> String {
    if cardbox_additions::is_additions(image) {
        return "Guest Additions".into();
    }
    let name = image.file_name().unwrap_or(image.as_os_str());
    name.to_string_lossy().into_owned()
}

/// Changes the CD of the running machine, and in its definition.
fn change_disc(shared: &Shared, manager: &VmManager, vm: &str, image: Option<PathBuf>) {
    let result = (|| -> Result<String> {
        let drive = shared.lock().unwrap().cd_drive.clone();
        drive
            .context(ts!(
                "la macchina non è ancora partita",
                "the machine has not started yet"
            ))?
            .change(image.as_deref())?;
        let mut cfg = manager.get(vm)?;
        cfg.cdrom = image.clone();
        manager.save(&cfg)?;
        let name = image.as_deref().map(disc_name).unwrap_or_default();
        shared.lock().unwrap().disc = name.clone();
        Ok(match name.as_str() {
            "" => ts!("CD espulso.", "CD ejected.").into(),
            name => tr!("CD inserito: {name}.", "CD inserted: {name}."),
        })
    })();
    shared.lock().unwrap().notify(match result {
        Ok(done) => done,
        Err(e) => tr!(
            "Impossibile cambiare il CD: {e:#}",
            "Cannot change the CD: {e:#}"
        ),
    });
}

/// A fingerprint of some pixels, to tell one picture from another without
/// keeping it all. FNV-1a over the size and the bytes.
fn picture_key(width: usize, height: usize, rgba: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for b in width
        .to_le_bytes()
        .iter()
        .chain(height.to_le_bytes().iter())
        .chain(rgba)
    {
        h = (h ^ *b as u64).wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// Moves copied text and pictures between the clipboard of the host and the
/// guest.
struct HostClipboard {
    clipboard: Option<arboard::Clipboard>,
    /// What text the clipboard held when last seen: it is news only once.
    last: Option<String>,
    /// The fingerprint of the last picture seen or set, to the same end.
    last_image: Option<u64>,
    mode: ClipboardMode,
    /// Look at the clipboard again.
    look: bool,
    again: OfferAgain,
}

/// An agent starts while its system is still signing the user in, and Windows
/// empties the clipboard then: what was offered at once is lost. It is
/// offered again a few times, unless something is copied in the guest.
#[derive(Default)]
struct OfferAgain {
    since: Option<Instant>,
    done: usize,
}

impl OfferAgain {
    const AFTER: [Duration; 3] = [
        Duration::from_secs(5),
        Duration::from_secs(15),
        Duration::from_secs(45),
    ];

    /// Called often while an agent is connected: whether it is time.
    fn due(&mut self, now: Instant) -> bool {
        let since = *self.since.get_or_insert(now);
        let due = Self::AFTER
            .get(self.done)
            .is_some_and(|&after| now.duration_since(since) >= after);
        self.done += due as usize;
        due
    }

    fn stop(&mut self) {
        self.done = Self::AFTER.len();
    }
}

impl HostClipboard {
    fn new() -> Self {
        HostClipboard {
            clipboard: None,
            last: None,
            last_image: None,
            mode: ClipboardMode::Disabled,
            look: true,
            again: OfferAgain::default(),
        }
    }

    /// Called often. `focused`: the window has the keyboard; only then the
    /// guest hears of what the host has copied.
    fn update(&mut self, link: &AgentLink, agent: &AgentHandle, focused: bool) {
        // A file dropped on the window goes to the guest even with the
        // clipboard off, so start it before anything the clipboard mode gates.
        if link.pending() {
            agent.sync();
        }
        let mode = link.mode();
        if mode != self.mode {
            self.mode = mode;
            self.look = true;
            self.last = None;
            self.last_image = None;
        }
        if mode == ClipboardMode::Disabled || !link.connected() {
            // An agent that comes back must hear again.
            self.look = true;
            self.last = None;
            self.last_image = None;
            self.again = OfferAgain::default();
            return;
        }
        if self.again.due(Instant::now()) {
            self.look = true;
            self.last = None;
            self.last_image = None;
        }
        if self.clipboard.is_none() {
            self.clipboard = arboard::Clipboard::new()
                .inspect_err(|e| log::warn!("clipboard: {e}"))
                .ok();
        }
        let Some(clipboard) = &mut self.clipboard else {
            return;
        };
        // Something copied in the guest goes onto the host clipboard.
        if let Some(text) = link.take_received() {
            self.again.stop();
            match clipboard.set_text(text.clone()) {
                Ok(()) => {
                    self.last = Some(text);
                    self.last_image = None;
                }
                Err(e) => log::warn!("clipboard: {e}"),
            }
        }
        if let Some(bmp) = link.take_received_image() {
            self.again.stop();
            if let Some((w, h, rgba)) = bmp::decode(&bmp) {
                let key = picture_key(w as usize, h as usize, &rgba);
                let image = arboard::ImageData {
                    width: w as usize,
                    height: h as usize,
                    bytes: rgba.into(),
                };
                match clipboard.set_image(image) {
                    Ok(()) => {
                        self.last_image = Some(key);
                        self.last = None;
                    }
                    Err(e) => log::warn!("clipboard: {e}"),
                }
            }
        }
        // Something copied on the host is offered to the guest. Text wins
        // when both are there; most things on the clipboard are one or
        // the other. Nothing there is not an error.
        if self.look && focused && mode.to_guest() {
            self.look = false;
            if let Some(text) = clipboard.get_text().ok().filter(|t| !t.is_empty()) {
                if self.last.as_ref() != Some(&text) {
                    link.offer(&text);
                    self.last = Some(text);
                    self.last_image = None;
                }
            } else if let Ok(image) = clipboard.get_image() {
                let key = picture_key(image.width, image.height, &image.bytes);
                if self.last_image != Some(key) {
                    let bmp = bmp::encode(image.width as u32, image.height as u32, &image.bytes);
                    link.offer_image(&bmp);
                    self.last_image = Some(key);
                    self.last = None;
                }
            }
        }
        if link.pending() {
            agent.sync();
        }
    }
}

/// A file was dropped on the window: read it off the UI thread and hand it to
/// the guest agent, which saves it in the guest (the Downloads folder). Only
/// host to guest: dragging a file out of the guest is not supported.
fn drop_file_to_guest(shared: &Shared, path: PathBuf) {
    let shared = shared.clone();
    std::thread::spawn(move || {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file")
            .to_string();
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                log::warn!("dropped file: {e}");
                return;
            }
        };
        if meta.is_dir() {
            let msg = ts!(
                "Le cartelle non si trascinano: usa le cartelle condivise.",
                "Folders cannot be dropped: use the shared folders."
            )
            .to_string();
            return shared.lock().unwrap().notify(msg);
        }
        let link = shared.lock().unwrap().link.clone();
        if !link.connected() {
            let msg = ts!(
                "Per ricevere i file trascinati servono le Guest Additions.",
                "Dropped files need the Guest Additions in the machine."
            )
            .to_string();
            return shared.lock().unwrap().notify(msg);
        }
        // The file is read from disk as it is sent, a piece at a time, so even
        // an ISO of several gigabytes never has to fit in memory.
        link.send_file_on_disk(&name, path, meta.len());
        shared.lock().unwrap().notify(tr!(
            "Invio «{name}» al guest…",
            "Sending “{name}” to the guest…"
        ));
    });
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let args = parse_args()?;
    let manager = match &args.home {
        Some(h) => VmManager::new(h)?,
        None => VmManager::from_env()?,
    };
    let cfg = manager.get(&args.vm)?;
    let manager_home = VmManager::new(manager.home())?;

    let input: SerialInput = Default::default();
    {
        let input = input.clone();
        std::thread::spawn(move || {
            let mut stdin = std::io::stdin();
            let mut buf = [0u8; 256];
            while let Ok(n) = stdin.read(&mut buf) {
                if n == 0 {
                    break;
                }
                input.lock().unwrap().extend(&buf[..n]);
            }
        });
    }

    let shared: Shared = Default::default();
    lang::load(manager_home.home());
    let ui = VmWindow::new()?;
    // The name of cardbox.desktop: a Wayland desktop finds the icon by it.
    // Only once there is a window, and before it is shown.
    slint::set_xdg_app_id("cardbox")?;
    lang::apply();
    ui.set_vm_name(cfg.name.clone().into());
    ui.set_message(ts!("Avvio in corso...", "Starting...").into());

    let thread = if args.attach {
        let client = ViewerClient::connect(&manager.vm_dir(&cfg.name), Duration::from_millis(40))
            .with_context(|| {
            tr!(
                "'{}' non è in esecuzione senza finestra",
                "'{}' is not running without a window",
                cfg.name
            )
        })?;
        let mut c = shared.lock().unwrap();
        c.remote = Some(client);
        c.backend = "senza finestra";
        None
    } else {
        let shared = shared.clone();
        let name = cfg.name.clone();
        let log = args.firmware_log.clone();
        Some(
            std::thread::Builder::new()
                .name("cardbox-vcpu".into())
                .spawn(move || machine_thread(manager, name, log, shared, input))?,
        )
    };

    for (delay, keys) in args.typed {
        let shared = shared.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs_f64(delay));
            for k in keys {
                shared.lock().unwrap().push_keys(&k);
                std::thread::sleep(Duration::from_millis(40));
            }
        });
    }

    // Keys go to the guest as physical keys, before Slint sees them; the
    // text of the key is the fallback for those without a scan code.
    let sent = Rc::new(Cell::new(false));
    let focused = Rc::new(Cell::new(false));
    // Copying happens elsewhere: the clipboard may differ on return.
    let returned = Rc::new(Cell::new(false));
    // The host pointer is captured for the guest's relative (PS/2) mouse.
    let captured = Rc::new(Cell::new(false));
    {
        let (shared, sent, weak) = (shared.clone(), sent.clone(), ui.as_weak());
        let (window_focused, returned, captured) =
            (focused.clone(), returned.clone(), captured.clone());
        let mut keys = PhysicalKeys::default();
        ui.window().on_winit_window_event(move |_, event| {
            if let WindowEvent::Focused(on) = event {
                window_focused.set(*on);
                returned.set(returned.get() || *on);
                if !*on && captured.get() {
                    if let Some(ui) = weak.upgrade() {
                        set_capture(&ui, false);
                    }
                    captured.set(false);
                }
            }
            if let WindowEvent::DroppedFile(path) = event {
                drop_file_to_guest(&shared, path.clone());
                return EventResult::Propagate;
            }
            let codes = match event {
                WindowEvent::Focused(false) => keys.release_all(),
                WindowEvent::ModifiersChanged(m) if !m.state().super_key() => keys.release_super(),
                WindowEvent::KeyboardInput {
                    event,
                    is_synthetic,
                    ..
                } => {
                    sent.set(false);
                    let pressed = event.state == ElementState::Pressed;
                    let focused = weak.upgrade().is_some_and(|ui| ui.get_screen_focused());
                    let PhysicalKey::Code(key) = event.physical_key else {
                        return EventResult::Propagate;
                    };
                    // Keys held while the window gets the focus were not
                    // meant for the guest, not even as text.
                    if pressed && *is_synthetic {
                        keys.held(key);
                        sent.set(true);
                        return EventResult::Propagate;
                    }
                    if pressed && !focused {
                        return EventResult::Propagate;
                    }
                    if key == KeyCode::KeyF && pressed && keys.is_down(KeyCode::ControlRight) {
                        // The window's own shortcut.
                        sent.set(true);
                        return EventResult::Propagate;
                    }
                    // Host key + Delete sends Ctrl+Alt+Del to the guest, which
                    // the host would otherwise keep for itself.
                    if key == KeyCode::Delete && pressed && keys.is_down(KeyCode::ControlRight) {
                        shared
                            .lock()
                            .unwrap()
                            .push_keys(&[0x1D, 0x38, 0xE0, 0x53, 0xE0, 0xD3, 0xB8, 0x9D]);
                        sent.set(true);
                        return EventResult::Propagate;
                    }
                    let Some(codes) = keys.event(key, pressed) else {
                        return EventResult::Propagate;
                    };
                    // While the pointer is captured the right Ctrl is the host
                    // key: it frees the pointer and is not sent to the guest.
                    if key == KeyCode::ControlRight && captured.get() {
                        if !pressed {
                            if let Some(ui) = weak.upgrade() {
                                set_capture(&ui, false);
                            }
                            captured.set(false);
                        }
                        return EventResult::Propagate;
                    }
                    sent.set(true);
                    codes
                }
                _ => return EventResult::Propagate,
            };
            if !codes.is_empty() {
                shared.lock().unwrap().push_keys(&codes);
            }
            EventResult::Propagate
        });
    }
    let keyboard = Arc::new(Mutex::new(KeyboardState::default()));
    {
        let shared = shared.clone();
        ui.on_key(move |text, pressed| {
            if sent.get() {
                return;
            }
            let codes = keyboard.lock().unwrap().event(&text, pressed);
            if !codes.is_empty() {
                shared.lock().unwrap().push_keys(&codes);
            }
        });
    }
    {
        let shared = shared.clone();
        ui.on_send_keys(move |combination| {
            let codes: &[u8] = match combination {
                0 => &[0x1D, 0x38, 0xE0, 0x53, 0xE0, 0xD3, 0xB8, 0x9D], // Ctrl+Alt+Del
                1 => &[0x38, 0x0F, 0x8F, 0xB8],                         // Alt+Tab
                2 => &[0x38, 0x3E, 0xBE, 0xB8],                         // Alt+F4
                3 => &[0xE0, 0x5B, 0xE0, 0xDB],                         // Windows
                _ => &[0xE0, 0x2A, 0xE0, 0x37, 0xE0, 0xB7, 0xE0, 0xAA], // Print Screen
            };
            shared.lock().unwrap().push_keys(codes);
        });
    }
    // Mouse: positions are mapped onto the guest screen as drawn (the
    // image is centred and scaled to fit the area, keeping its shape).
    let mouse = Arc::new(Mutex::new(MouseState::default()));
    let screen_size = Arc::new(Mutex::new((640usize, 480usize)));
    {
        let (shared, mouse, size) = (shared.clone(), mouse.clone(), screen_size.clone());
        let (weak, captured) = (ui.as_weak(), captured.clone());
        ui.on_pointer_moved(move |x, y, w, h| {
            let Some(ui) = weak.upgrade() else { return };
            let k = ui.window().scale_factor();
            let mut m = mouse.lock().unwrap();
            let (exact, size) = (ui.get_exact(), *size.lock().unwrap());
            m.pos = image_position((x * k, y * k), (w * k, h * k), size, exact);
            m.send(&shared, 0);
            drop(m);
            // While captured, warp the cursor back to the centre near the
            // edges so the relative motion never runs out of room.
            if captured.get() {
                let margin = 24.0;
                let edge = x < margin || x > w - margin || y < margin || y > h - margin;
                if edge {
                    let (cx, cy) = (w / 2.0, h / 2.0);
                    if let Some((fx, fy)) =
                        image_position((cx * k, cy * k), (w * k, h * k), size, exact)
                    {
                        shared.lock().unwrap().warp_to(fx, fy);
                    }
                    let header = ui.window().size().height as f32 - ui.get_screen_height() * k;
                    let (px, py) = ((cx * k) as f64, (header + cy * k) as f64);
                    ui.window().with_winit_window(|win| {
                        let _ = win.set_cursor_position(PhysicalPosition::new(px, py));
                    });
                }
            }
        });
    }
    {
        let (shared, mouse) = (shared.clone(), mouse.clone());
        let (weak, captured) = (ui.as_weak(), captured.clone());
        ui.on_pointer_button(move |button, pressed| {
            let bit = match button {
                0 => MOUSE_LEFT,
                1 => MOUSE_RIGHT,
                2 => MOUSE_MIDDLE,
                _ => return,
            };
            // The first click captures the pointer when the guest uses the
            // relative mouse (no USB tablet active); it is not sent on.
            if pressed && !captured.get() {
                let absolute = shared.lock().unwrap().absolute();
                if !absolute {
                    if let Some(ui) = weak.upgrade() {
                        set_capture(&ui, true);
                        captured.set(true);
                    }
                    return;
                }
            }
            let mut m = mouse.lock().unwrap();
            if pressed {
                m.buttons |= bit;
            } else {
                m.buttons &= !bit;
            }
            m.send(&shared, 0);
        });
    }
    {
        let (shared, mouse) = (shared.clone(), mouse.clone());
        ui.on_wheel(move |delta| {
            let mut m = mouse.lock().unwrap();
            m.wheel_accum += delta;
            let clicks = (m.wheel_accum / WHEEL_STEP).trunc();
            if clicks != 0.0 {
                m.wheel_accum -= clicks * WHEEL_STEP;
                m.send(&shared, clicks as i32);
            }
        });
    }

    let power_off = {
        let shared = shared.clone();
        move || {
            let stop = shared.lock().unwrap().stop.clone();
            if let Some(s) = stop {
                std::thread::spawn(move || s.power_off());
            }
        }
    };
    ui.on_power_off(power_off.clone());
    {
        let shared = shared.clone();
        let path = manager_home.saved_state_path(&cfg.name);
        ui.on_save_state(move || {
            let mut c = shared.lock().unwrap();
            let Some(stop) = c.stop.clone() else { return };
            c.busy = true;
            c.notify(ts!("Salvataggio dello stato in corso...", "Saving the state...").into());
            drop(c);
            let (shared, path) = (shared.clone(), path.clone());
            std::thread::spawn(move || {
                let r = stop.save_state(path, AfterSave::Stop, None).recv();
                let mut c = shared.lock().unwrap();
                c.busy = false;
                if let Ok(Err(e)) = r {
                    c.notify(tr!("Salvataggio non riuscito: {e}", "Saving failed: {e}"));
                }
            });
        });
    }
    {
        let shared = shared.clone();
        let home = manager_home.home().to_path_buf();
        let name = cfg.name.clone();
        ui.on_take_snapshot(move || {
            let mut c = shared.lock().unwrap();
            let Some(stop) = c.stop.clone() else { return };
            c.busy = true;
            c.notify(
                ts!(
                    "Snapshot in corso (la macchina è in pausa)...",
                    "Taking a snapshot (the machine is paused)..."
                )
                .into(),
            );
            drop(c);
            let (shared, home, name) = (shared.clone(), home.clone(), name.clone());
            std::thread::spawn(move || {
                let r = live_snapshot(&stop, &home, &name);
                let mut c = shared.lock().unwrap();
                c.busy = false;
                c.notify(match r {
                    Ok(s) => tr!("Snapshot '{s}' creato.", "Snapshot '{s}' taken."),
                    Err(e) => tr!("Snapshot non riuscito: {e:#}", "Snapshot failed: {e:#}"),
                });
            });
        });
    }
    {
        let shared = shared.clone();
        ui.on_acpi_shutdown(move || {
            let (stop, keyboard) = {
                let c = shared.lock().unwrap();
                (c.stop.clone(), c.keyboard.clone())
            };
            // With the screen off for inactivity, Windows takes the button
            // as a request to turn it on again, no more: wake it first
            // with a tap on Shift, which does nothing else.
            std::thread::spawn(move || {
                if let Some(k) = keyboard {
                    k.push_scancodes(&[0x2A]);
                    std::thread::sleep(Duration::from_millis(50));
                    k.push_scancodes(&[0xAA]);
                }
                std::thread::sleep(Duration::from_millis(1500));
                if let Some(s) = stop {
                    s.acpi_power_button();
                }
            });
        });
    }

    {
        let (shared, vm) = (shared.clone(), cfg.name.clone());
        let manager = Rc::new(VmManager::new(manager_home.home())?);
        ui.on_change_disc(move |which| match which {
            0 => match cardbox_additions::obtain_image(manager.home()) {
                Ok(image) => change_disc(&shared, &manager, &vm, Some(image)),
                Err(e) => shared.lock().unwrap().notify(tr!(
                    "Impossibile preparare il CD: {e}",
                    "Cannot prepare the CD: {e}"
                )),
            },
            1 => {
                // Without blocking: the machine goes on.
                let (shared, manager, vm) = (shared.clone(), manager.clone(), vm.clone());
                let _ = slint::spawn_local(async move {
                    let file = rfd::AsyncFileDialog::new()
                        .set_title(ts!("Scegli un'immagine ISO", "Choose an ISO image"))
                        .add_filter(ts!("Immagini CD/DVD", "CD/DVD images"), &["iso"])
                        .add_filter(ts!("Tutti i file", "All files"), &["*"])
                        .pick_file()
                        .await;
                    if let Some(f) = file {
                        change_disc(&shared, &manager, &vm, Some(f.path().to_path_buf()));
                    }
                });
            }
            _ => change_disc(&shared, &manager, &vm, None),
        });
    }
    {
        let (shared, vm) = (shared.clone(), cfg.name.clone());
        let manager = VmManager::new(manager_home.home())?;
        ui.on_toggle_clipboard(move || {
            let link = shared.lock().unwrap().link.clone();
            let mode = match link.mode() {
                ClipboardMode::Disabled => ClipboardMode::Bidirectional,
                _ => ClipboardMode::Disabled,
            };
            link.set_mode(mode);
            let saved = manager.get(&vm).and_then(|mut cfg| {
                cfg.clipboard = mode;
                manager.save(&cfg)
            });
            let mut c = shared.lock().unwrap();
            let no_port = c.agent.is_none();
            c.notify(match (saved, mode) {
                (Err(e), _) => tr!(
                    "Impossibile salvare l'impostazione: {e}",
                    "Cannot save the setting: {e}"
                ),
                (_, ClipboardMode::Disabled) => {
                    ts!("Appunti condivisi disattivati.", "Shared clipboard off.").into()
                }
                _ if no_port => ts!(
                    "Attiva la porta per le Guest Additions nelle impostazioni.",
                    "Turn on the port for the Guest Additions in the settings."
                )
                .into(),
                _ if !link.connected() => ts!(
                    "Appunti condivisi attivati: serve l'agente delle Guest Additions.",
                    "Shared clipboard on: it needs the agent of the Guest Additions."
                )
                .into(),
                _ => ts!("Appunti condivisi attivati.", "Shared clipboard on.").into(),
            });
        });
    }

    let timer = Timer::default();
    {
        let weak = ui.as_weak();
        let shared = shared.clone();
        let font = cardbox_vmm::firmware::vga_font()
            .map(<[u8]>::to_vec)
            .unwrap_or_else(|| vec![0; 4096]);
        let mut renderer = Renderer {
            font,
            last: None,
            last_frame: None,
            drawn: None,
            frame: Vec::new(),
            start: Instant::now(),
        };
        let mut closing_at: Option<Instant> = None;
        let screen_size = screen_size.clone();
        let captured = captured.clone();
        let mut clipboard = HostClipboard::new();
        let mut follow = Follow::new();
        let follows = cfg.display.card == GraphicsCard::Virtio && cfg.display.auto_resize;
        let first = cfg.display.resolution.unwrap_or(Resolution::DEFAULT);
        let mut placed = false;
        // The manager's "Visualizza": come to the front when asked.
        let show_request = manager_home.show_request_path(&cfg.name);
        let _ = std::fs::remove_file(&show_request);
        let mut ticks = 0u32;
        let mut remote_seq = 0u64;
        timer.start(TimerMode::Repeated, Duration::from_millis(33), move || {
            let Some(ui) = weak.upgrade() else { return };
            ticks = ticks.wrapping_add(1);
            if ticks % 8 == 0 && std::fs::remove_file(&show_request).is_ok() {
                let _ = ui.window().show();
                ui.window().with_winit_window(|w| {
                    w.set_minimized(false);
                    w.set_visible(true);
                    w.focus_window();
                });
            }
            let (display, finished, info, notice) = {
                let c = shared.lock().unwrap();
                ui.set_busy(c.busy);
                let notice = c
                    .notice
                    .as_ref()
                    .filter(|(_, at)| c.busy || at.elapsed() < Duration::from_secs(6))
                    .map_or(String::new(), |(text, _)| text.clone());
                let info = if c.backend.is_empty() {
                    String::new()
                } else {
                    [c.backend, &c.firmware]
                        .iter()
                        .filter(|s| !s.is_empty())
                        .copied()
                        .collect::<Vec<_>>()
                        .join(" · ")
                        .to_uppercase()
                };
                (c.display.clone(), c.finished.clone(), info, notice)
            };
            let remote = shared.lock().unwrap().remote.clone();
            let finished = finished.or_else(|| {
                let closed = remote.as_ref()?.screen.lock().unwrap().closed;
                closed.then(|| ts!("La macchina si è spenta.", "The machine powered off.").to_string())
            });
            let (link, agent, disc) = {
                let c = shared.lock().unwrap();
                (c.link.clone(), c.agent.clone(), c.disc.clone())
            };
            if let Some(agent) = &agent {
                clipboard.look |= returned.take();
                clipboard.update(&link, agent, focused.get());
            }
            ui.set_disc(disc.into());
            ui.set_clipboard_on(link.mode() != ClipboardMode::Disabled);
            ui.set_clipboard_hint(
                match link.mode() {
                    ClipboardMode::Disabled => ts!("Disattivati", "Off"),
                    _ if !link.connected() => ts!("Attivi, ma l'agente nel sistema ospite non risponde", "On, but the agent in the guest system does not answer"),
                    ClipboardMode::ToGuest => ts!("Attivi: dal computer alla macchina", "On: from the computer to the machine"),
                    ClipboardMode::ToHost => ts!("Attivi: dalla macchina al computer", "On: from the machine to the computer"),
                    ClipboardMode::Bidirectional => ts!("Attivi nei due sensi", "On, both ways"),
                }
                .into(),
            );
            ui.set_info(info.into());
            ui.set_notice(notice.into());
            let absolute = shared.lock().unwrap().absolute();
            ui.set_hide_pointer(absolute);
            // The guest turned on the USB tablet: free the captured pointer.
            if absolute && captured.get() {
                set_capture(&ui, false);
                captured.set(false);
            }
            if let Some(msg) = finished {
                ui.set_running(false);
                ui.set_message(msg.into());
                // Close shortly after a normal power off.
                let at = *closing_at.get_or_insert_with(|| Instant::now() + Duration::from_millis(1500));
                if Instant::now() >= at && !ui.get_message().starts_with(ts!("Errore", "Error")) {
                    let _ = ui.hide();
                }
                return;
            }
            if !placed {
                placed = fit_window(&ui, first);
            }
            let k = ui.window().scale_factor();
            let area = (
                (ui.get_screen_width() * k).round() as u32,
                (ui.get_screen_height() * k).round() as u32,
            );
            if let Some(d) = display {
                if let (true, true, Some(gpu)) = (follows, placed, d.gpu()) {
                    follow.update(area, gpu);
                }
                match renderer.render(&d) {
                    Some(Some(img)) => {
                        let s = img.size();
                        *screen_size.lock().unwrap() = (s.width as usize, s.height as usize);
                        ui.set_screen(img);
                        ui.set_message("".into());
                    }
                    Some(None) => {
                        ui.set_screen(Image::default());
                        renderer.last = None;
                        ui.set_message(ts!("Il sistema ospite usa una modalità grafica VGA non ancora emulata (16 colori planare).", "The guest system uses a VGA graphics mode that is not emulated yet (16 planar colours).").into());
                    }
                    None => {}
                }
                let (w, h) = *screen_size.lock().unwrap();
                ui.set_exact(fills((w as u32, h as u32), area));
            } else if let Some(r) = remote {
                let s = r.screen.lock().unwrap();
                if s.seq != remote_seq && s.width > 0 {
                    remote_seq = s.seq;
                    let mut buf =
                        SharedPixelBuffer::<Rgb8Pixel>::new(s.width as u32, s.height as u32);
                    buf.make_mut_bytes().copy_from_slice(&s.rgb);
                    *screen_size.lock().unwrap() = (s.width, s.height);
                    ui.set_screen(Image::from_rgb8(buf));
                    ui.set_message("".into());
                }
                drop(s);
                let (w, h) = *screen_size.lock().unwrap();
                ui.set_exact(fills((w as u32, h as u32), area));
            }
        });
    }

    // Closing the window turns the machine off: the user says how. The ones
    // only shown here go on running without a window.
    if thread.is_some() {
        let (weak, home) = (ui.as_weak(), manager_home.home().to_path_buf());
        ui.window()
            .on_close_requested(move || match weak.upgrade() {
                Some(ui) if ui.get_running() => {
                    lang::follow(&home);
                    ui.set_closing(true);
                    CloseRequestResponse::KeepWindowShown
                }
                _ => CloseRequestResponse::HideWindow,
            });
    }

    ui.run()?;
    // Window closed: power off and wait for the machine thread. A machine
    // only shown here goes on running.
    if let Some(thread) = thread {
        power_off();
        let _ = thread.join();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::platform::Key;

    #[test]
    fn the_clipboard_is_offered_again_after_a_sign_in() {
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let mut a = OfferAgain::default();
        let due: Vec<u64> = (0..120).filter(|&s| a.due(at(s))).collect();
        assert_eq!(due, [5, 15, 45]);
        // Something was copied in the guest: it is not taken away.
        let mut a = OfferAgain::default();
        assert!(!a.due(at(0)) && a.due(at(6)));
        a.stop();
        assert!((7..120).all(|s| !a.due(at(s))));
    }

    #[test]
    fn the_guest_gets_a_resolution_that_fills_the_window() {
        for area in [(1283, 801), (3839, 2159), (640, 480)] {
            let r = resolution_for(area);
            assert_eq!(r.to_string().parse::<Resolution>().unwrap(), r);
            assert!(fills((r.width as u32, r.height as u32), area));
        }
        assert_eq!(resolution_for((100, 5000)).to_string(), "640x2160");
        assert!(!fills((1280, 800), (1288, 800)));
        assert!(!fills((1288, 800), (1287, 800)));
        // Pixel by pixel: the picture starts 3.5 pixels from the edge.
        let at = image_position((103.5, 100.0), (1287.0, 800.0), (1280, 800), true);
        assert_eq!(at, Some((100.0 / 1280.0, 0.125)));
    }

    #[test]
    fn pointer_mapping_letterboxed() {
        // 640x480 image in a 1000x480 area: 180 px bars on each side.
        assert_eq!(
            image_position((180.0, 0.0), (1000.0, 480.0), (640, 480), false),
            Some((0.0, 0.0))
        );
        assert_eq!(
            image_position((500.0, 240.0), (1000.0, 480.0), (640, 480), false),
            Some((0.5, 0.5))
        );
        assert_eq!(
            image_position((50.0, 240.0), (1000.0, 480.0), (640, 480), false),
            None
        );
    }

    #[test]
    fn letters_shift_and_extended_keys() {
        let mut k = KeyboardState::default();
        assert_eq!(k.event("a", true), [0x1E]);
        assert_eq!(k.event("a", false), [0x9E]);
        // '?' typed without shift held: shift is added around the key.
        assert_eq!(k.event("?", true), [0x2A, 0x35, 0xB5, 0xAA]);
        assert!(k.event("?", false).is_empty());
        // With shift held, 'A' is just the key.
        assert_eq!(k.event(&char::from(Key::Shift).to_string(), true), [0x2A]);
        assert_eq!(k.event("A", true), [0x1E]);
        // '1' while shift is held must be typed without it.
        assert_eq!(k.event("1", true), [0xAA, 0x02, 0x82, 0x2A]);
        assert_eq!(k.event(&char::from(Key::Shift).to_string(), false), [0xAA]);
        let up = char::from(Key::UpArrow).to_string();
        assert_eq!(k.event(&up, true), [0xE0, 0x48]);
        assert_eq!(k.event(&up, false), [0xE0, 0xC8]);
        assert_eq!(k.event("\n", true), [0x1C]);
    }

    /// A window without a screen, whose clock the test moves.
    struct TestPlatform {
        window: Rc<slint::platform::software_renderer::MinimalSoftwareWindow>,
        clock: Rc<Cell<Duration>>,
    }

    impl slint::platform::Platform for TestPlatform {
        fn create_window_adapter(
            &self,
        ) -> Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
            Ok(self.window.clone())
        }
        fn duration_since_start(&self) -> Duration {
            self.clock.get()
        }
    }

    /// The bar of the window: menus, tooltip, and in full screen its
    /// coming and going. CARDBOX_TEST_SHOTS=folder keeps what it draws.
    #[test]
    fn command_bar() {
        use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
        use slint::platform::{PointerEventButton, WindowEvent};
        use slint::{LogicalPosition, Rgb8Pixel, SharedPixelBuffer};

        const W: u32 = 800;
        const H: u32 = 500;
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        let clock = Rc::new(Cell::new(Duration::ZERO));
        slint::platform::set_platform(Box::new(TestPlatform {
            window: window.clone(),
            clock: clock.clone(),
        }))
        .unwrap();
        let ui = VmWindow::new().unwrap();
        slint::select_bundled_translation("").unwrap();
        ui.set_info("WHP · UEFI".into());
        ui.show().unwrap();
        window.set_size(slint::PhysicalSize::new(W, H));

        let wait = |ms: u64| {
            for _ in 0..ms / 10 {
                clock.set(clock.get() + Duration::from_millis(10));
                slint::platform::update_timers_and_animations();
            }
        };
        let move_to = |x: f32, y: f32| {
            window
                .dispatch_event_with_result(WindowEvent::PointerMoved {
                    position: LogicalPosition::new(x, y),
                })
                .unwrap();
        };
        let click = |x: f32, y: f32| {
            move_to(x, y);
            let (position, button) = (LogicalPosition::new(x, y), PointerEventButton::Left);
            window
                .dispatch_event_with_result(WindowEvent::PointerPressed { position, button })
                .unwrap();
            wait(30);
            window
                .dispatch_event_with_result(WindowEvent::PointerReleased { position, button })
                .unwrap();
            wait(300);
        };
        let draw = |name: &str| {
            let mut buffer = SharedPixelBuffer::<Rgb8Pixel>::new(W, H);
            window.request_redraw();
            window.draw_if_needed(|r| {
                r.render(buffer.make_mut_slice(), W as usize);
            });
            if let Some(dir) = std::env::var_os("CARDBOX_TEST_SHOTS") {
                let mut ppm = format!("P6 {W} {H} 255\n").into_bytes();
                ppm.extend(buffer.as_bytes());
                std::fs::write(std::path::Path::new(&dir).join(format!("{name}.ppm")), ppm)
                    .unwrap();
            }
            buffer.as_bytes().to_vec()
        };
        // Something is drawn over the black screen between two heights.
        let drawn = |shot: &[u8], y: std::ops::Range<usize>| {
            let row = W as usize * 3;
            shot[y.start * row..y.end * row].iter().any(|&b| b > 0x20)
        };

        let calls = Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let log = |name: &'static str| {
            let calls = calls.clone();
            move || calls.borrow_mut().push(name.into())
        };
        ui.on_acpi_shutdown(log("shutdown"));
        ui.on_power_off(log("power off"));
        ui.on_save_state(log("save"));
        ui.on_take_snapshot(log("snapshot"));
        ui.on_toggle_clipboard(log("clipboard"));
        {
            let calls = calls.clone();
            ui.on_change_disc(move |n| calls.borrow_mut().push(format!("disc {n}")));
        }
        {
            let calls = calls.clone();
            ui.on_send_keys(move |n| calls.borrow_mut().push(format!("keys {n}")));
        }
        {
            let calls = calls.clone();
            ui.on_pointer_button(move |_, down| {
                if down {
                    calls.borrow_mut().push("guest click".into());
                }
            });
        }
        let called = || std::mem::take(&mut *calls.borrow_mut());

        wait(100);
        let (keys, disc, camera, full, power) = (308.0, 360.0, 405.0, 443.0, 496.0);
        assert!(!drawn(&draw("bar"), 60..450));
        // Resting on a button tells what it does.
        move_to(camera, 22.0);
        wait(700);
        assert!(drawn(&draw("tooltip"), 45..80));
        move_to(400.0, 300.0);
        wait(100);
        assert!(!drawn(&draw("away"), 60..450));
        click(camera, 22.0);
        assert_eq!(called(), ["snapshot"]);
        // Menus: a row acts and closes; a click elsewhere only closes.
        click(keys, 22.0);
        assert!(drawn(&draw("keys"), 60..200));
        click(keys, 70.0);
        assert_eq!(called(), ["keys 0"]);
        assert!(!drawn(&draw("keys-closed"), 90..450));
        click(power, 22.0);
        assert!(drawn(&draw("power"), 60..200));
        click(100.0, 400.0);
        assert!(called().is_empty());
        assert!(!drawn(&draw("power-closed"), 90..450));
        for (y, name) in [(75.0, "shutdown"), (130.0, "save"), (195.0, "power off")] {
            click(power, 22.0);
            click(power, y);
            assert_eq!(called(), [name]);
        }
        // The disc: ejecting needs one.
        ui.set_clipboard_hint("Disattivati".into());
        click(disc, 22.0);
        click(disc, 160.0);
        assert!(called().is_empty());
        click(100.0, 400.0);
        ui.set_disc("prova.iso".into());
        for (y, name) in [
            (75.0, "disc 0"),
            (120.0, "disc 1"),
            (165.0, "disc 2"),
            (225.0, "clipboard"),
        ] {
            click(disc, 22.0);
            draw("disc");
            click(disc, y);
            assert_eq!(called(), [name]);
        }
        click(100.0, 400.0);
        assert_eq!(called(), ["guest click"]);

        // Closing asks what to do with the machine, in both languages; the
        // guest does not get what happens meanwhile.
        ui.set_vm_name("Win11".into());
        ui.set_closing(true);
        let italian = draw("closing-it");
        assert!(drawn(&italian, 150..320));
        slint::select_bundled_translation("en").unwrap();
        assert!(italian != draw("closing-en"));
        slint::select_bundled_translation("").unwrap();
        click(30.0, 440.0);
        assert!(called().is_empty() && ui.get_closing());
        for (y, name) in [(200.0, "save"), (252.0, "shutdown"), (306.0, "power off")] {
            ui.set_closing(true);
            click(400.0, y);
            assert_eq!(called(), [name]);
            assert!(!ui.get_closing());
        }
        ui.set_closing(true);
        click(400.0, 350.0);
        assert!(called().is_empty() && !ui.get_closing());
        assert!(!drawn(&draw("closed-no"), 60..450));

        // Full screen: the bar shows for a moment, then leaves the screen
        // to the guest until the pointer rests on the top edge.
        click(full, 22.0);
        assert!(ui.window().is_fullscreen());
        assert!(drawn(&draw("full"), 0..60));
        move_to(400.0, 300.0);
        wait(1500);
        assert!(!drawn(&draw("full-hidden"), 0..500));
        move_to(400.0, 1.0);
        wait(100);
        move_to(400.0, 100.0);
        wait(600);
        assert!(!drawn(&draw("full-crossed"), 0..500));
        move_to(400.0, 1.0);
        wait(600);
        assert!(drawn(&draw("full-revealed"), 0..60));
        click(power, 29.0);
        move_to(power, 90.0);
        wait(2000);
        assert!(
            drawn(&draw("full-menu"), 0..200),
            "an open menu keeps the bar"
        );
        click(100.0, 400.0);
        wait(1500);
        assert!(!drawn(&draw("full-left"), 0..500));
        move_to(400.0, 1.0);
        wait(600);
        click(full, 29.0);
        assert!(!ui.window().is_fullscreen());
        assert!(called().is_empty());
    }
}
