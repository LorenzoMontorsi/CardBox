//! The terminal as the serial console of a machine.

use std::io::{IsTerminal, stdin};
use std::mem::MaybeUninit;

/// Ctrl-], as in telnet: powers the machine off.
pub const ESCAPE: u8 = 0x1D;

/// Passes every key to the guest, Ctrl-C included, until dropped.
pub struct RawMode(libc::termios);

impl RawMode {
    /// None if the standard input is not a terminal.
    pub fn enter() -> Option<Self> {
        if !stdin().is_terminal() {
            return None;
        }
        let mut old = MaybeUninit::uninit();
        // SAFETY: `old` is filled in when tcgetattr succeeds.
        unsafe {
            if libc::tcgetattr(libc::STDIN_FILENO, old.as_mut_ptr()) != 0 {
                return None;
            }
            let old = old.assume_init();
            let mut raw = old;
            libc::cfmakeraw(&mut raw);
            // Messages of the program still end their lines properly.
            raw.c_oflag |= libc::OPOST;
            (libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) == 0).then_some(RawMode(old))
        }
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        // SAFETY: settings read by `enter`.
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.0) };
    }
}
