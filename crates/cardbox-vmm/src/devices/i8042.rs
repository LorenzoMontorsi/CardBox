//! i8042 PS/2 controller with a keyboard (scan code set 1 via translation)
//! and a PS/2 mouse (IntelliMouse protocol: three buttons and a wheel).

use super::PortDevice;
use super::chipset::ChipsetHandle;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const ST_OBF: u8 = 0x01;
const ST_SYS: u8 = 0x04;
const ST_CMD: u8 = 0x08;
const ST_UNLOCKED: u8 = 0x10;
const ST_AUX: u8 = 0x20;

const CB_KBD_INT: u8 = 0x01;
const CB_AUX_INT: u8 = 0x02;
const CB_SYS: u8 = 0x04;
const CB_KBD_DISABLED: u8 = 0x10;
const CB_AUX_DISABLED: u8 = 0x20;

/// Mouse buttons for [`I8042::push_mouse`].
pub const MOUSE_LEFT: u8 = 1;
pub const MOUSE_RIGHT: u8 = 2;
pub const MOUSE_MIDDLE: u8 = 4;

#[derive(serde::Serialize, serde::Deserialize)]
struct Mouse {
    enabled: bool,
    remote: bool,
    wrap: bool,
    scaling_2to1: bool,
    rate: u8,
    resolution: u8,
    /// 0 = standard, 3 = IntelliMouse (4-byte packets with the wheel).
    id: u8,
    /// Last sample rates set, to spot the IntelliMouse knock (200, 100, 80).
    rates: [u8; 3],
    buttons: u8,
    /// Motion not sent yet (x right, y down as on screen, z wheel down).
    dx: i32,
    dy: i32,
    dz: i32,
    dirty: bool,
}

impl Mouse {
    fn new() -> Self {
        Mouse {
            enabled: false,
            remote: false,
            wrap: false,
            scaling_2to1: false,
            rate: 100,
            resolution: 2,
            id: 0,
            rates: [0; 3],
            buttons: 0,
            dx: 0,
            dy: 0,
            dz: 0,
            dirty: false,
        }
    }

    fn set_defaults(&mut self) {
        let id = self.id;
        *self = Mouse::new();
        self.id = id;
    }

    /// The next movement packet (the rest of large motions stays queued).
    fn packet(&mut self) -> Vec<u8> {
        let dx = self.dx.clamp(-255, 255);
        // PS/2 counts y upwards.
        let dy = (-self.dy).clamp(-255, 255);
        let dz = self.dz.clamp(-7, 7);
        self.dx -= dx;
        self.dy += dy;
        self.dz -= dz;
        self.dirty = self.dx != 0 || self.dy != 0 || self.dz != 0;
        let b0 = 0x08
            | (self.buttons & 7)
            | if dx < 0 { 0x10 } else { 0 }
            | if dy < 0 { 0x20 } else { 0 };
        let mut p = vec![b0, dx as u8, dy as u8];
        if self.id == 3 {
            p.push(dz as u8);
        }
        p
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct State {
    out: VecDeque<(u8, bool)>,
    cmd_byte: u8,
    last_was_cmd: bool,
    pending_ctrl: Option<u8>,
    pending_kbd: Option<u8>,
    pending_aux: Option<u8>,
    scanning: bool,
    reset_requested: bool,
    mouse: Mouse,
    /// Scan codes held by the keyboard while the guest does not want them:
    /// losing the release of a key would leave it pressed.
    #[serde(skip)]
    held: VecDeque<u8>,
}

impl State {
    /// The keyboard may send: its line is enabled, and it is not waiting
    /// for the second byte of a command.
    fn keyboard_ready(&self) -> bool {
        self.cmd_byte & CB_KBD_DISABLED == 0 && self.pending_kbd.is_none()
    }
}

/// Codes a disabled keyboard can hold.
const HELD_MAX: usize = 256;

/// Shared handle: the UI pushes keys, the bus reads ports.
#[derive(Clone)]
pub struct I8042 {
    state: Arc<Mutex<State>>,
    chipset: ChipsetHandle,
}

impl I8042 {
    pub fn new(chipset: ChipsetHandle) -> Self {
        I8042 {
            state: Arc::new(Mutex::new(State {
                out: VecDeque::new(),
                cmd_byte: CB_KBD_INT | CB_SYS | 0x40, // translate to set 1
                last_was_cmd: false,
                pending_ctrl: None,
                pending_kbd: None,
                pending_aux: None,
                scanning: true,
                reset_requested: false,
                mouse: Mouse::new(),
                held: VecDeque::new(),
            })),
            chipset,
        }
    }

    /// Queues set-1 scan codes from the host keyboard.
    pub fn push_scancodes(&self, codes: &[u8]) {
        let mut s = self.state.lock().unwrap();
        log::trace!(
            "keyboard: {codes:02x?} (scanning {}, command byte {:#04x}, {} bytes waiting)",
            s.scanning,
            s.cmd_byte,
            s.out.len()
        );
        if !s.scanning {
            return;
        }
        if s.keyboard_ready() {
            self.reply(&mut s, codes, false);
        } else if s.held.len() + codes.len() <= HELD_MAX {
            s.held.extend(codes);
        }
    }

    /// Sends the codes held, if the guest wants them again.
    fn release_held(&self, s: &mut State) {
        if s.keyboard_ready() && !s.held.is_empty() {
            let codes: Vec<u8> = s.held.drain(..).collect();
            self.reply(s, &codes, false);
        }
    }

    /// Mouse motion from the host (x right, y down, wheel clicks down) and
    /// the buttons now held (`MOUSE_*`).
    pub fn push_mouse(&self, dx: i32, dy: i32, dz: i32, buttons: u8) {
        let mut s = self.state.lock().unwrap();
        let m = &mut s.mouse;
        if !m.enabled || m.remote || m.wrap {
            return;
        }
        m.dx = m.dx.saturating_add(dx).clamp(-4096, 4096);
        m.dy = m.dy.saturating_add(dy).clamp(-4096, 4096);
        m.dz = m.dz.saturating_add(dz).clamp(-64, 64);
        if dx != 0 || dy != 0 || dz != 0 || buttons != m.buttons {
            m.buttons = buttons;
            m.dirty = true;
        }
        self.send_motion(&mut s);
    }

    /// Queues a mouse packet if there is motion and no mouse data waiting
    /// (so a fast mouse cannot flood the controller).
    fn send_motion(&self, s: &mut State) {
        if !s.mouse.dirty || s.cmd_byte & CB_AUX_DISABLED != 0 || s.out.iter().any(|&(_, aux)| aux)
        {
            return;
        }
        let p = s.mouse.packet();
        self.reply(s, &p, true);
    }

    /// Whether the guest has turned the mouse on (data reporting).
    pub fn mouse_enabled(&self) -> bool {
        self.state.lock().unwrap().mouse.enabled
    }

    /// The guest asked the controller to reset the CPU.
    pub fn take_reset_request(&self) -> bool {
        std::mem::take(&mut self.state.lock().unwrap().reset_requested)
    }

    pub fn reset_requested(&self) -> bool {
        self.state.lock().unwrap().reset_requested
    }

    fn reply(&self, s: &mut State, bytes: &[u8], aux: bool) {
        let was_empty = s.out.is_empty();
        s.out.extend(bytes.iter().map(|&b| (b, aux)));
        if was_empty {
            self.raise_for_front(s);
        }
    }

    fn raise_for_front(&self, s: &State) {
        if let Some(&(_, aux)) = s.out.front() {
            if aux && s.cmd_byte & CB_AUX_INT != 0 {
                self.chipset.pulse_irq(12);
            } else if !aux && s.cmd_byte & CB_KBD_INT != 0 {
                self.chipset.pulse_irq(1);
            }
        }
    }

    fn keyboard_command(&self, s: &mut State, v: u8) {
        if let Some(cmd) = s.pending_kbd.take() {
            // Data byte of a two-byte command.
            match cmd {
                0xF0 if v == 0 => self.reply(s, &[0xFA, 0x41], false), // current set (translated 2)
                _ => self.reply(s, &[0xFA], false),
            }
            return;
        }
        match v {
            0xED | 0xF0 | 0xF3 => {
                s.pending_kbd = Some(v);
                self.reply(s, &[0xFA], false);
            }
            0xEE => self.reply(s, &[0xEE], false),
            0xF2 => self.reply(s, &[0xFA, 0xAB, 0x41], false),
            0xF4 => {
                s.scanning = true;
                self.reply(s, &[0xFA], false);
            }
            0xF5 => {
                s.scanning = false;
                s.held.clear();
                self.reply(s, &[0xFA], false);
            }
            0xF6 => {
                s.scanning = true;
                self.reply(s, &[0xFA], false);
            }
            0xFF => {
                s.scanning = true;
                self.reply(s, &[0xFA, 0xAA], false);
            }
            _ => self.reply(s, &[0xFA], false),
        }
    }

    fn aux_command(&self, s: &mut State, v: u8) {
        let m = &mut s.mouse;
        if let Some(cmd) = s.pending_aux.take() {
            match cmd {
                0xF3 => {
                    m.rate = v;
                    m.rates = [m.rates[1], m.rates[2], v];
                    if m.rates == [200, 100, 80] {
                        m.id = 3;
                    }
                }
                _ => m.resolution = v & 3,
            }
            self.reply(s, &[0xFA], true);
            return;
        }
        if m.wrap && v != 0xEC && v != 0xFF {
            self.reply(s, &[v], true); // wrap mode echoes
            return;
        }
        match v {
            0xFF => {
                *m = Mouse::new();
                self.reply(s, &[0xFA, 0xAA, 0x00], true);
            }
            0xFE => self.reply(s, &[0xFA], true),
            0xF6 => {
                m.set_defaults();
                self.reply(s, &[0xFA], true);
            }
            0xF5 => {
                m.enabled = false;
                self.reply(s, &[0xFA], true);
            }
            0xF4 => {
                m.enabled = true;
                m.dirty = false;
                (m.dx, m.dy, m.dz) = (0, 0, 0);
                self.reply(s, &[0xFA], true);
            }
            0xF2 => {
                let id = m.id;
                self.reply(s, &[0xFA, id], true);
            }
            0xF0 => {
                m.remote = true;
                self.reply(s, &[0xFA], true);
            }
            0xEE => {
                m.wrap = true;
                self.reply(s, &[0xFA], true);
            }
            0xEC => {
                m.wrap = false;
                self.reply(s, &[0xFA], true);
            }
            0xEB => {
                let mut p = vec![0xFA];
                p.extend(m.packet());
                self.reply(s, &p, true);
            }
            0xEA => {
                m.remote = false;
                self.reply(s, &[0xFA], true);
            }
            0xE9 => {
                let status = (m.remote as u8) << 6
                    | (m.enabled as u8) << 5
                    | (m.scaling_2to1 as u8) << 4
                    | (m.buttons & 1) << 2
                    | (m.buttons & 4) >> 1
                    | (m.buttons & 2) >> 1;
                let (res, rate) = (m.resolution, m.rate);
                self.reply(s, &[0xFA, status, res, rate], true);
            }
            0xE7 | 0xE6 => {
                m.scaling_2to1 = v == 0xE7;
                self.reply(s, &[0xFA], true);
            }
            0xE8 | 0xF3 => {
                s.pending_aux = Some(v);
                self.reply(s, &[0xFA], true);
            }
            _ => self.reply(s, &[0xFE], true), // resend: unknown command
        }
    }
}

impl PortDevice for I8042 {
    fn save(&mut self, w: &mut crate::state::StateWriter) {
        w.put(&*self.state.lock().unwrap());
    }

    fn load(&mut self, r: &mut crate::state::StateReader) -> crate::Result<()> {
        *self.state.lock().unwrap() = r.get()?;
        Ok(())
    }

    /// Offset 0 = data port 0x60, offset 4 = status/command port 0x64.
    fn read(&mut self, offset: u16, _: u8) -> u32 {
        let mut s = self.state.lock().unwrap();
        match offset {
            0 => {
                let v = s.out.pop_front().map(|(b, _)| b).unwrap_or(0);
                if s.out.is_empty() {
                    self.send_motion(&mut s);
                } else {
                    self.raise_for_front(&s);
                }
                v as u32
            }
            4 => {
                let mut st = ST_UNLOCKED;
                if let Some(&(_, aux)) = s.out.front() {
                    st |= ST_OBF | if aux { ST_AUX } else { 0 };
                }
                if s.cmd_byte & CB_SYS != 0 {
                    st |= ST_SYS;
                }
                if s.last_was_cmd {
                    st |= ST_CMD;
                }
                st as u32
            }
            _ => 0xFF,
        }
    }

    fn write(&mut self, offset: u16, _: u8, value: u32) {
        let v = value as u8;
        let mut s = self.state.lock().unwrap();
        if offset == 4 {
            s.last_was_cmd = true;
            match v {
                0x20 => {
                    let cb = s.cmd_byte;
                    self.reply(&mut s, &[cb], false);
                }
                0x60 | 0xD1 | 0xD2 | 0xD3 | 0xD4 => s.pending_ctrl = Some(v),
                0xA7 => s.cmd_byte |= CB_AUX_DISABLED,
                0xA8 => s.cmd_byte &= !CB_AUX_DISABLED,
                0xA9 | 0xAB => self.reply(&mut s, &[0x00], false),
                0xAA => self.reply(&mut s, &[0x55], false),
                0xAD => s.cmd_byte |= CB_KBD_DISABLED,
                0xAE => {
                    s.cmd_byte &= !CB_KBD_DISABLED;
                    self.release_held(&mut s);
                }
                0xC0 => self.reply(&mut s, &[0x80], false),
                0xD0 => self.reply(&mut s, &[0x03], false), // output port: A20 on, no reset
                0xF0..=0xFF => {
                    if v & 1 == 0 {
                        s.reset_requested = true;
                    }
                }
                _ => log::debug!("i8042: unhandled controller command {v:#04x}"),
            }
            return;
        }
        s.last_was_cmd = false;
        match s.pending_ctrl.take() {
            Some(0x60) => {
                s.cmd_byte = v;
                self.release_held(&mut s);
            }
            Some(0xD1) => {
                if v & 1 == 0 {
                    s.reset_requested = true;
                }
            }
            Some(0xD2) => self.reply(&mut s, &[v], false),
            Some(0xD3) => self.reply(&mut s, &[v], true),
            Some(0xD4) => self.aux_command(&mut s, v),
            _ => {
                self.keyboard_command(&mut s, v);
                self.release_held(&mut s);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_test_and_keys() {
        let mut k = I8042::new(ChipsetHandle::new());
        k.write(4, 1, 0xAA);
        assert_eq!(k.read(4, 1) & 1, 1);
        assert_eq!(k.read(0, 1), 0x55);
        k.write(0, 1, 0xFF);
        assert_eq!((k.read(0, 1), k.read(0, 1)), (0xFA, 0xAA));
        k.push_scancodes(&[0x1E, 0x9E]);
        assert_eq!((k.read(0, 1), k.read(0, 1)), (0x1E, 0x9E));
        assert_eq!(k.read(4, 1) & 1, 0);
        k.write(4, 1, 0xFE);
        assert!(k.take_reset_request());
    }

    #[test]
    fn a_disabled_keyboard_holds_its_keys() {
        let mut k = I8042::new(ChipsetHandle::new());
        k.push_scancodes(&[0x39]);
        assert_eq!(k.read(0, 1), 0x39);
        k.write(4, 1, 0xAD);
        k.push_scancodes(&[0xB9]);
        assert_eq!(k.read(4, 1) & 1, 0, "the line is closed");
        k.write(4, 1, 0xAE);
        assert_eq!(k.read(0, 1), 0xB9);
        // Between the two bytes of a command only its answers pass.
        k.write(0, 1, 0xED);
        k.push_scancodes(&[0x1C]);
        assert_eq!((k.read(0, 1), k.read(4, 1) & 1), (0xFA, 0));
        k.write(0, 1, 0);
        assert_eq!((k.read(0, 1), k.read(0, 1)), (0xFA, 0x1C));
        // Told to stop, a keyboard forgets.
        k.write(0, 1, 0xF5);
        k.push_scancodes(&[0x9C]);
        assert_eq!((k.read(0, 1), k.read(4, 1) & 1), (0xFA, 0));
    }

    fn aux(k: &mut I8042, cmd: u8) -> u32 {
        k.write(4, 1, 0xD4);
        k.write(0, 1, cmd as u32);
        k.read(0, 1)
    }

    #[test]
    fn intellimouse_packets() {
        let mut k = I8042::new(ChipsetHandle::new());
        assert_eq!(aux(&mut k, 0xFF), 0xFA);
        assert_eq!((k.read(0, 1), k.read(0, 1)), (0xAA, 0x00));
        k.push_mouse(5, 5, 0, 0);
        assert_eq!(k.read(4, 1) & 1, 0, "disabled: nothing reported");
        for rate in [200, 100, 80] {
            assert_eq!(aux(&mut k, 0xF3), 0xFA);
            assert_eq!(aux(&mut k, rate), 0xFA);
        }
        assert_eq!(aux(&mut k, 0xF2), 0xFA);
        assert_eq!(k.read(0, 1), 3, "IntelliMouse ID");
        assert_eq!(aux(&mut k, 0xF4), 0xFA);
        // Right 300 (split in two packets), up 2, wheel down 1, left button.
        k.push_mouse(300, -2, 1, MOUSE_LEFT);
        assert_eq!(k.read(4, 1) & 0x21, 0x21, "mouse data");
        let p: Vec<u32> = (0..4).map(|_| k.read(0, 1)).collect();
        assert_eq!(p, vec![0x09, 255, 2, 1]);
        let p: Vec<u32> = (0..4).map(|_| k.read(0, 1)).collect();
        assert_eq!(p, vec![0x09, 45, 0, 0]);
        assert_eq!(k.read(4, 1) & 1, 0);
        k.push_mouse(-1, 1, 0, 0);
        let p: Vec<u32> = (0..4).map(|_| k.read(0, 1)).collect();
        assert_eq!(p, vec![0x38, 0xFF, 0xFF, 0]);
    }
}
