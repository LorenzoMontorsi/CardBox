//! i8042 PS/2 controller with a keyboard (scan code set 1 via translation)
//! and a minimal mouse port.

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

struct State {
    out: VecDeque<(u8, bool)>,
    cmd_byte: u8,
    last_was_cmd: bool,
    pending_ctrl: Option<u8>,
    pending_kbd: Option<u8>,
    pending_aux: Option<u8>,
    scanning: bool,
    reset_requested: bool,
}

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
            })),
            chipset,
        }
    }

    /// Queues set-1 scan codes from the host keyboard.
    pub fn push_scancodes(&self, codes: &[u8]) {
        let mut s = self.state.lock().unwrap();
        if !s.scanning || s.cmd_byte & CB_KBD_DISABLED != 0 {
            return;
        }
        let was_empty = s.out.is_empty();
        s.out.extend(codes.iter().map(|&c| (c, false)));
        let irq = was_empty && s.cmd_byte & CB_KBD_INT != 0;
        drop(s);
        if irq {
            self.chipset.pulse_irq(1);
        }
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
        if s.pending_aux.take().is_some() {
            self.reply(s, &[0xFA], true);
            return;
        }
        match v {
            0xFF => self.reply(s, &[0xFA, 0xAA, 0x00], true),
            0xF2 => self.reply(s, &[0xFA, 0x00], true),
            0xE9 => self.reply(s, &[0xFA, 0x00, 0x02, 0x64], true),
            0xE8 | 0xF3 => {
                s.pending_aux = Some(v);
                self.reply(s, &[0xFA], true);
            }
            _ => self.reply(s, &[0xFA], true),
        }
    }
}

impl PortDevice for I8042 {
    /// Offset 0 = data port 0x60, offset 4 = status/command port 0x64.
    fn read(&mut self, offset: u16, _: u8) -> u32 {
        let mut s = self.state.lock().unwrap();
        match offset {
            0 => {
                let v = s.out.pop_front().map(|(b, _)| b).unwrap_or(0);
                self.raise_for_front(&s);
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
                0xA7 => s.cmd_byte |= 0x20,
                0xA8 => s.cmd_byte &= !0x20,
                0xA9 | 0xAB => self.reply(&mut s, &[0x00], false),
                0xAA => self.reply(&mut s, &[0x55], false),
                0xAD => s.cmd_byte |= CB_KBD_DISABLED,
                0xAE => s.cmd_byte &= !CB_KBD_DISABLED,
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
            Some(0x60) => s.cmd_byte = v,
            Some(0xD1) => {
                if v & 1 == 0 {
                    s.reset_requested = true;
                }
            }
            Some(0xD2) => self.reply(&mut s, &[v], false),
            Some(0xD3) => self.reply(&mut s, &[v], true),
            Some(0xD4) => self.aux_command(&mut s, v),
            _ => self.keyboard_command(&mut s, v),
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
}
