//! Physical keys of the host keyboard to PC/AT scan codes (set 1). The
//! guest gets the key that was pressed, not the character it makes on the
//! host, and applies its own layout.

use slint::winit_030::winit::keyboard::KeyCode;
use std::collections::HashSet;

/// Set 1 scan code of a key and whether it has the 0xE0 prefix.
fn scancode(key: KeyCode) -> Option<(u8, bool)> {
    use KeyCode::*;
    let plain = |c| Some((c, false));
    let extended = |c| Some((c, true));
    match key {
        Escape => plain(0x01),
        Digit1 => plain(0x02),
        Digit2 => plain(0x03),
        Digit3 => plain(0x04),
        Digit4 => plain(0x05),
        Digit5 => plain(0x06),
        Digit6 => plain(0x07),
        Digit7 => plain(0x08),
        Digit8 => plain(0x09),
        Digit9 => plain(0x0A),
        Digit0 => plain(0x0B),
        Minus => plain(0x0C),
        Equal => plain(0x0D),
        Backspace => plain(0x0E),
        Tab => plain(0x0F),
        KeyQ => plain(0x10),
        KeyW => plain(0x11),
        KeyE => plain(0x12),
        KeyR => plain(0x13),
        KeyT => plain(0x14),
        KeyY => plain(0x15),
        KeyU => plain(0x16),
        KeyI => plain(0x17),
        KeyO => plain(0x18),
        KeyP => plain(0x19),
        BracketLeft => plain(0x1A),
        BracketRight => plain(0x1B),
        Enter => plain(0x1C),
        ControlLeft => plain(0x1D),
        KeyA => plain(0x1E),
        KeyS => plain(0x1F),
        KeyD => plain(0x20),
        KeyF => plain(0x21),
        KeyG => plain(0x22),
        KeyH => plain(0x23),
        KeyJ => plain(0x24),
        KeyK => plain(0x25),
        KeyL => plain(0x26),
        Semicolon => plain(0x27),
        Quote => plain(0x28),
        Backquote => plain(0x29),
        ShiftLeft => plain(0x2A),
        Backslash => plain(0x2B),
        KeyZ => plain(0x2C),
        KeyX => plain(0x2D),
        KeyC => plain(0x2E),
        KeyV => plain(0x2F),
        KeyB => plain(0x30),
        KeyN => plain(0x31),
        KeyM => plain(0x32),
        Comma => plain(0x33),
        Period => plain(0x34),
        Slash => plain(0x35),
        ShiftRight => plain(0x36),
        NumpadMultiply => plain(0x37),
        AltLeft => plain(0x38),
        Space => plain(0x39),
        CapsLock => plain(0x3A),
        F1 => plain(0x3B),
        F2 => plain(0x3C),
        F3 => plain(0x3D),
        F4 => plain(0x3E),
        F5 => plain(0x3F),
        F6 => plain(0x40),
        F7 => plain(0x41),
        F8 => plain(0x42),
        F9 => plain(0x43),
        F10 => plain(0x44),
        NumLock => plain(0x45),
        ScrollLock => plain(0x46),
        Numpad7 => plain(0x47),
        Numpad8 => plain(0x48),
        Numpad9 => plain(0x49),
        NumpadSubtract => plain(0x4A),
        Numpad4 => plain(0x4B),
        Numpad5 => plain(0x4C),
        Numpad6 => plain(0x4D),
        NumpadAdd => plain(0x4E),
        Numpad1 => plain(0x4F),
        Numpad2 => plain(0x50),
        Numpad3 => plain(0x51),
        Numpad0 => plain(0x52),
        NumpadDecimal => plain(0x53),
        IntlBackslash => plain(0x56),
        F11 => plain(0x57),
        F12 => plain(0x58),
        NumpadEqual => plain(0x59),
        KanaMode => plain(0x70),
        IntlRo => plain(0x73),
        Convert => plain(0x79),
        NonConvert => plain(0x7B),
        IntlYen => plain(0x7D),
        NumpadComma => plain(0x7E),
        NumpadEnter => extended(0x1C),
        ControlRight => extended(0x1D),
        NumpadDivide => extended(0x35),
        AltRight => extended(0x38),
        Home => extended(0x47),
        ArrowUp => extended(0x48),
        PageUp => extended(0x49),
        ArrowLeft => extended(0x4B),
        ArrowRight => extended(0x4D),
        End => extended(0x4F),
        ArrowDown => extended(0x50),
        PageDown => extended(0x51),
        Insert => extended(0x52),
        Delete => extended(0x53),
        SuperLeft => extended(0x5B),
        SuperRight => extended(0x5C),
        ContextMenu => extended(0x5D),
        AudioVolumeMute => extended(0x20),
        AudioVolumeDown => extended(0x2E),
        AudioVolumeUp => extended(0x30),
        MediaPlayPause => extended(0x22),
        MediaStop => extended(0x24),
        MediaTrackPrevious => extended(0x10),
        MediaTrackNext => extended(0x19),
        _ => None,
    }
}

/// The keys the guest believes held down.
#[derive(Default)]
pub struct PhysicalKeys {
    down: HashSet<KeyCode>,
    /// A Windows key that was down when the window got the keyboard.
    held: Option<KeyCode>,
}

impl PhysicalKeys {
    /// Codes for a key pressed (or repeated) or released, or `None` if the
    /// key has no scan code. Releases of keys the guest never saw pressed
    /// are dropped.
    pub fn event(&mut self, key: KeyCode, pressed: bool) -> Option<Vec<u8>> {
        // The two keys with a sequence of their own.
        if key == KeyCode::Pause {
            return Some(if pressed {
                vec![0xE1, 0x1D, 0x45, 0xE1, 0x9D, 0xC5]
            } else {
                Vec::new()
            });
        }
        let print = key == KeyCode::PrintScreen;
        let code = if print { None } else { Some(scancode(key)?) };
        if let Some(held) = self.held.filter(|&held| pressed && held != key) {
            self.held = None;
            let mut codes = self.event(held, true)?;
            codes.extend(self.event(key, true)?);
            return Some(codes);
        }
        if self.held == Some(key) {
            self.held = None;
        }
        if pressed {
            self.down.insert(key);
        } else if !self.down.remove(&key) {
            return Some(Vec::new());
        }
        let Some((code, extended)) = code else {
            return Some(if pressed {
                vec![0xE0, 0x2A, 0xE0, 0x37]
            } else {
                vec![0xE0, 0xB7, 0xE0, 0xAA]
            });
        };
        let code = if pressed { code } else { code | 0x80 };
        Some(if extended {
            vec![0xE0, code]
        } else {
            vec![code]
        })
    }

    /// `key` was already down when the window got the keyboard. Desktops of
    /// Linux take the keyboard for a moment at every press of the Windows
    /// key, and give it back when another key follows: the guest hears of it
    /// then, so that shortcuts such as Win+R work.
    pub fn held(&mut self, key: KeyCode) {
        if matches!(key, KeyCode::SuperLeft | KeyCode::SuperRight) {
            self.held = Some(key);
        }
    }

    pub fn is_down(&self, key: KeyCode) -> bool {
        self.down.contains(&key)
    }

    /// Codes that release everything: the window has lost the keyboard.
    pub fn release_all(&mut self) -> Vec<u8> {
        self.held = None;
        self.release(|_| true)
    }

    /// Codes that release the Windows keys: the host says that none is held.
    /// If the desktop kept the release for itself, the guest would take all
    /// that follows for shortcuts.
    pub fn release_super(&mut self) -> Vec<u8> {
        self.held = None;
        self.release(|k| matches!(k, KeyCode::SuperLeft | KeyCode::SuperRight))
    }

    fn release(&mut self, which: impl Fn(KeyCode) -> bool) -> Vec<u8> {
        let held: Vec<KeyCode> = self.down.iter().copied().filter(|&k| which(k)).collect();
        held.into_iter()
            .filter_map(|k| self.event(k, false))
            .flatten()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn press_and_release() {
        let mut k = PhysicalKeys::default();
        // The key right of L: `;` in the US, `ò` in Italy, always 0x27.
        assert_eq!(k.event(KeyCode::Semicolon, true), Some(vec![0x27]));
        assert_eq!(k.event(KeyCode::Semicolon, false), Some(vec![0xA7]));
        // The key only ISO keyboards have, left of Z.
        assert_eq!(k.event(KeyCode::IntlBackslash, true), Some(vec![0x56]));
        assert_eq!(k.event(KeyCode::AltRight, true), Some(vec![0xE0, 0x38]));
        assert_eq!(k.event(KeyCode::AltRight, false), Some(vec![0xE0, 0xB8]));
        assert_eq!(k.event(KeyCode::KeyA, false), Some(vec![]), "never pressed");
        assert_eq!(k.event(KeyCode::Pause, true).unwrap().len(), 6);
        assert_eq!(k.event(KeyCode::F24, true), None);
        assert!(k.is_down(KeyCode::IntlBackslash));
        assert_eq!(k.release_all(), [0xD6]);
        assert!(k.release_all().is_empty());
        // The host kept the release of the Windows key for itself.
        k.event(KeyCode::SuperLeft, true);
        k.event(KeyCode::KeyR, true);
        assert_eq!(k.release_super(), [0xE0, 0xDB]);
        assert!(k.release_super().is_empty());
        assert!(k.is_down(KeyCode::KeyR));
        k.release_all();
        // Down when the window got the keyboard: sent with the next key.
        k.held(KeyCode::KeyR);
        k.held(KeyCode::SuperLeft);
        assert_eq!(k.event(KeyCode::KeyR, true), Some(vec![0xE0, 0x5B, 0x13]));
        assert_eq!(k.event(KeyCode::KeyR, false), Some(vec![0x93]));
        assert_eq!(k.event(KeyCode::SuperLeft, false), Some(vec![0xE0, 0xDB]));
        assert_eq!(k.event(KeyCode::KeyA, true), Some(vec![0x1E]));
        // Released without another key: it was for the desktop.
        k.held(KeyCode::SuperLeft);
        assert_eq!(k.event(KeyCode::SuperLeft, false), Some(vec![]));
        k.held(KeyCode::SuperLeft);
        assert!(k.release_super().is_empty());
        assert_eq!(k.event(KeyCode::KeyB, true), Some(vec![0x30]));
    }

    #[test]
    fn codes_are_unique() {
        let keys = [
            KeyCode::KeyA,
            KeyCode::Numpad7,
            KeyCode::Home,
            KeyCode::Enter,
            KeyCode::NumpadEnter,
            KeyCode::Slash,
            KeyCode::NumpadDivide,
            KeyCode::ControlLeft,
            KeyCode::ControlRight,
        ];
        let codes: HashSet<_> = keys.iter().map(|&k| scancode(k).unwrap()).collect();
        assert_eq!(codes.len(), keys.len());
    }
}
