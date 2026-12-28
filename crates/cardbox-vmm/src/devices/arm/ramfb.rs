//! QEMU's `ramfb`: a screen in the memory of the guest. The firmware
//! allocates it and tells where it is through fw_cfg; guests without a
//! driver for the video card, such as Windows, go on using it.

use crate::memory::GuestMemory;
use std::sync::{Arc, Mutex, Weak};

#[derive(Clone, Copy)]
struct Layout {
    address: u64,
    width: usize,
    height: usize,
    stride: usize,
}

/// Shared by fw_cfg, which configures it, and whoever shows it.
#[derive(Clone)]
pub struct RamFb {
    /// Weak, not to keep the memory of a machine that is gone.
    mem: Weak<GuestMemory>,
    layout: Arc<Mutex<Option<Layout>>>,
}

impl RamFb {
    pub const CONFIG_SIZE: usize = 28;

    pub fn new(mem: Arc<GuestMemory>) -> Self {
        RamFb {
            mem: Arc::downgrade(&mem),
            layout: Arc::default(),
        }
    }

    /// Address, format, flags, width, height and bytes per row, big-endian.
    /// False if such a screen cannot be shown.
    pub fn configure(&self, config: &[u8; Self::CONFIG_SIZE]) -> bool {
        const XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
        const MAX_SIDE: usize = 8192;
        let word = |at: usize| u32::from_be_bytes(*config[at..].first_chunk().unwrap());
        let (format, width, height) = (word(8), word(16) as usize, word(20) as usize);
        let stride = match word(24) as usize {
            0 => width * 4,
            n => n,
        };
        let sides = 1..=MAX_SIDE;
        if format != XRGB8888
            || !sides.contains(&width)
            || !sides.contains(&height)
            || !(width * 4..=MAX_SIDE * 8).contains(&stride)
        {
            log::warn!("ramfb: unsupported screen {width}x{height}, format {format:#x}");
            return false;
        }
        log::debug!("ramfb: {width}x{height}");
        *self.layout.lock().unwrap() = Some(Layout {
            address: (word(0) as u64) << 32 | word(4) as u64,
            width,
            height,
            stride,
        });
        true
    }

    /// Draws the screen as RGB; returns its size, or None if there is none.
    pub fn render(&self, rgb: &mut Vec<u8>) -> Option<(usize, usize)> {
        let l = (*self.layout.lock().unwrap())?;
        let mem = self.mem.upgrade()?;
        rgb.clear();
        rgb.reserve(l.width * l.height * 3);
        let mut row = vec![0; l.width * 4];
        for y in 0..l.height {
            if !mem.read(l.address + (y * l.stride) as u64, &mut row) {
                return None;
            }
            rgb.extend(row.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0]]));
        }
        Some((l.width, l.height))
    }
}
