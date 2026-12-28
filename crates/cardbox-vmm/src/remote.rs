//! Viewing a machine that runs without a window.
//!
//! A machine started from the command line publishes its screen and takes
//! keyboard and pointer input on a TCP port of the loopback interface. The
//! port and a random token go in a file in the machine's folder, readable
//! by its owner only: a viewer (the VM window with `--attach`) proves it
//! read that file by sending the token first.
//!
//! The protocol is a request/reply exchange, little-endian:
//!
//! | client → server                         | reply                       |
//! |-----------------------------------------|-----------------------------|
//! | token (32 bytes), once                  | none                        |
//! | `F`                                     | `S` flags, or `G` flags w h RGB |
//! | `K` n codes\[n\]                        | none                        |
//! | `P` x:f64 y:f64 buttons:u8 wheel:i32    | none                        |
//! | `W` x:f64 y:f64                         | none                        |
//!
//! `flags` bit 0: the guest follows the host pointer exactly (USB tablet).

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::devices::i8042::I8042;
use crate::machine::{Display, Pointer};

/// Name of the file, in the machine's folder, that tells where to connect.
pub const VIEWER_FILE: &str = ".viewer";

const TOKEN_LEN: usize = 32;
const FLAG_ABSOLUTE: u8 = 1;
/// Larger screens are refused (a corrupt reply, not a real mode).
const MAX_PIXELS: usize = 8192 * 8192;

/// The input and output of the machine that runs now (rebuilt on a reset).
pub type Handles = Arc<Mutex<Option<(Display, Pointer, I8042)>>>;

/// Draws the screen as RGB: text with the 8x16 VGA `font`, or the
/// graphics mode. Returns its size, or None in a mode that cannot be shown.
pub fn render_rgb(display: &Display, font: &[u8], at: Duration, rgb: &mut Vec<u8>) -> Option<(usize, usize)> {
    let Some(screen) = display.text_screen() else {
        let mode = display.render_graphics(rgb)?;
        return Some((mode.width, mode.height));
    };
    let (palette, blink_enabled) = display.text_palette();
    let phase = (at.as_millis() / 270) % 2 == 0;
    let (w, h) = (screen.cols * 8, screen.rows * 16);
    rgb.clear();
    rgb.resize(w * h * 3, 0);
    let color = |c: u32| [(c >> 16) as u8, (c >> 8) as u8, c as u8];
    for row in 0..screen.rows {
        for col in 0..screen.cols {
            let cell = screen.cells[row * screen.cols + col];
            let ch = (cell & 0xFF) as usize;
            let attr = (cell >> 8) as u8;
            let fg = color(palette[(attr & 0x0F) as usize]);
            let (bg, blink) = if blink_enabled {
                (attr >> 4 & 7, attr & 0x80 != 0)
            } else {
                (attr >> 4, false)
            };
            let bg = color(palette[bg as usize]);
            let hidden = blink && !phase;
            let cursor = screen.cursor == Some((col, row)) && phase;
            for y in 0..16 {
                let bits = font.get(ch * 16 + y).copied().unwrap_or(0);
                let line = &mut rgb[((row * 16 + y) * w + col * 8) * 3..][..24];
                for x in 0..8 {
                    let on = (bits >> (7 - x)) & 1 != 0 && !hidden;
                    let c = if on || (cursor && y >= 14) { fg } else { bg };
                    line[x * 3..x * 3 + 3].copy_from_slice(&c);
                }
            }
        }
    }
    Some((w, h))
}

fn new_token() -> String {
    // The hasher keys come from the system's random source.
    let mut out = String::new();
    let state = RandomState::new();
    for i in 0..TOKEN_LEN / 16 {
        let mut h = state.build_hasher();
        h.write_usize(i);
        h.write_u32(std::process::id());
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out.truncate(TOKEN_LEN);
    out
}

/// Publishes the machine to viewers while alive; dropping it removes the
/// file that points to it.
pub struct ViewerServer {
    file: PathBuf,
}

impl Drop for ViewerServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
    }
}

impl ViewerServer {
    /// Listens on the loopback interface and writes `dir`/[`VIEWER_FILE`].
    pub fn start(dir: &Path, handles: Handles, font: Vec<u8>) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        let token = new_token();
        let file = dir.join(VIEWER_FILE);
        write_private(&file, format!("{port} {token}\n").as_bytes())?;
        let font = Arc::new(font);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (handles, font, token) = (handles.clone(), font.clone(), token.clone());
                std::thread::spawn(move || {
                    let _ = serve(stream, &handles, &font, &token);
                });
            }
        });
        Ok(Self { file })
    }
}

fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(path)?.write_all(data)
}

fn read_f64(r: &mut impl Read) -> io::Result<f64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(f64::from_le_bytes(b))
}

fn serve(stream: TcpStream, handles: &Handles, font: &[u8], token: &str) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let mut r = BufReader::new(stream.try_clone()?);
    let mut w = BufWriter::new(stream);
    let mut got = [0u8; TOKEN_LEN];
    r.read_exact(&mut got)?;
    if got != token.as_bytes() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let start = Instant::now();
    let (mut frame, mut sent) = (Vec::new(), None::<(usize, usize, Vec<u8>)>);
    loop {
        let mut op = [0u8; 1];
        r.read_exact(&mut op)?;
        let current = handles.lock().unwrap().clone();
        match op[0] {
            b'F' => {
                let flags = match &current {
                    Some((_, p, _)) if p.absolute() => FLAG_ABSOLUTE,
                    _ => 0,
                };
                let size = current
                    .as_ref()
                    .and_then(|(d, ..)| render_rgb(d, font, start.elapsed(), &mut frame));
                match size {
                    Some((fw, fh)) if sent.as_ref().is_none_or(|(sw, sh, s)| (*sw, *sh) != (fw, fh) || *s != frame) => {
                        w.write_all(&[b'G', flags])?;
                        w.write_all(&(fw as u32).to_le_bytes())?;
                        w.write_all(&(fh as u32).to_le_bytes())?;
                        w.write_all(&frame)?;
                        match &mut sent {
                            Some((sw, sh, s)) => {
                                (*sw, *sh) = (fw, fh);
                                s.clone_from(&frame);
                            }
                            None => sent = Some((fw, fh, frame.clone())),
                        }
                    }
                    _ => w.write_all(&[b'S', flags])?,
                }
                w.flush()?;
            }
            b'K' => {
                let mut n = [0u8; 1];
                r.read_exact(&mut n)?;
                let mut codes = vec![0u8; n[0] as usize];
                r.read_exact(&mut codes)?;
                if let Some((.., k)) = &current {
                    k.push_scancodes(&codes);
                }
            }
            b'P' => {
                let (x, y) = (read_f64(&mut r)?, read_f64(&mut r)?);
                let mut rest = [0u8; 5];
                r.read_exact(&mut rest)?;
                let wheel = i32::from_le_bytes(rest[1..].try_into().unwrap());
                if let Some((_, p, _)) = &current {
                    p.update(x, y, rest[0], wheel);
                }
            }
            b'W' => {
                let (x, y) = (read_f64(&mut r)?, read_f64(&mut r)?);
                if let Some((_, p, _)) = &current {
                    p.warp_to(x, y);
                }
            }
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
    }
}

/// The screen last received by a viewer.
#[derive(Default)]
pub struct RemoteScreen {
    pub width: usize,
    pub height: usize,
    pub rgb: Vec<u8>,
    /// Goes up with every new picture.
    pub seq: u64,
    pub absolute: bool,
    /// The connection ended (the machine stopped).
    pub closed: bool,
}

/// A viewer connected to a machine that runs in another process.
pub struct ViewerClient {
    stream: Mutex<BufWriter<TcpStream>>,
    pub screen: Arc<Mutex<RemoteScreen>>,
}

impl ViewerClient {
    /// Connects to the machine whose folder is `dir`, and keeps fetching
    /// its screen about every `period`.
    pub fn connect(dir: &Path, period: Duration) -> io::Result<Arc<Self>> {
        let text = std::fs::read_to_string(dir.join(VIEWER_FILE))?;
        let (port, token) = text
            .trim()
            .split_once(' ')
            .and_then(|(p, t)| Some((p.parse::<u16>().ok()?, t)))
            .filter(|(_, t)| t.len() == TOKEN_LEN)
            .ok_or(io::ErrorKind::InvalidData)?;
        let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
        stream.set_nodelay(true)?;
        let reader = stream.try_clone()?;
        let mut w = BufWriter::new(stream);
        w.write_all(token.as_bytes())?;
        w.flush()?;
        let me = Arc::new(Self {
            stream: Mutex::new(w),
            screen: Default::default(),
        });
        let weak = Arc::downgrade(&me);
        std::thread::spawn(move || {
            let mut r = BufReader::new(reader);
            let mut buf = Vec::new();
            while let Some(me) = weak.upgrade() {
                if me.fetch(&mut r, &mut buf).is_err() {
                    me.screen.lock().unwrap().closed = true;
                    break;
                }
                drop(me);
                std::thread::sleep(period);
            }
        });
        Ok(me)
    }

    fn fetch(&self, r: &mut impl Read, buf: &mut Vec<u8>) -> io::Result<()> {
        self.send(&[b'F'])?;
        let mut head = [0u8; 2];
        r.read_exact(&mut head)?;
        let absolute = head[1] & FLAG_ABSOLUTE != 0;
        if head[0] == b'S' {
            self.screen.lock().unwrap().absolute = absolute;
            return Ok(());
        }
        let mut size = [0u8; 8];
        r.read_exact(&mut size)?;
        let width = u32::from_le_bytes(size[..4].try_into().unwrap()) as usize;
        let height = u32::from_le_bytes(size[4..].try_into().unwrap()) as usize;
        if head[0] != b'G' || width * height > MAX_PIXELS {
            return Err(io::ErrorKind::InvalidData.into());
        }
        buf.resize(width * height * 3, 0);
        r.read_exact(buf)?;
        let mut s = self.screen.lock().unwrap();
        (s.width, s.height, s.absolute) = (width, height, absolute);
        std::mem::swap(&mut s.rgb, buf);
        s.seq += 1;
        Ok(())
    }

    fn send(&self, data: &[u8]) -> io::Result<()> {
        let mut w = self.stream.lock().unwrap();
        w.write_all(data)?;
        w.flush()
    }

    pub fn push_scancodes(&self, codes: &[u8]) {
        for chunk in codes.chunks(255) {
            let mut m = vec![b'K', chunk.len() as u8];
            m.extend_from_slice(chunk);
            let _ = self.send(&m);
        }
    }

    pub fn pointer(&self, x: f64, y: f64, buttons: u8, wheel: i32) {
        let mut m = vec![b'P'];
        m.extend_from_slice(&x.to_le_bytes());
        m.extend_from_slice(&y.to_le_bytes());
        m.push(buttons);
        m.extend_from_slice(&wheel.to_le_bytes());
        let _ = self.send(&m);
    }

    pub fn warp_to(&self, x: f64, y: f64) {
        let mut m = vec![b'W'];
        m.extend_from_slice(&x.to_le_bytes());
        m.extend_from_slice(&y.to_le_bytes());
        let _ = self.send(&m);
    }

    pub fn absolute(&self) -> bool {
        self.screen.lock().unwrap().absolute
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_differ() {
        let (a, b) = (new_token(), new_token());
        assert_eq!(a.len(), TOKEN_LEN);
        assert_ne!(a, b);
    }

    #[test]
    fn wrong_token_is_refused() {
        let dir = std::env::temp_dir().join(format!("cardbox-remote-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let handles: Handles = Default::default();
        let server = ViewerServer::start(&dir, handles, vec![0; 4096]).unwrap();
        // The right token: a frame request is answered (no machine yet).
        let client = ViewerClient::connect(&dir, Duration::from_millis(5)).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(!client.screen.lock().unwrap().closed);
        // A wrong one: the server hangs up.
        let text = std::fs::read_to_string(dir.join(VIEWER_FILE)).unwrap();
        let port: u16 = text.split(' ').next().unwrap().parse().unwrap();
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        s.write_all(&[b'0'; TOKEN_LEN]).unwrap();
        s.write_all(b"F").unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut b = [0u8; 2];
        assert!(s.read_exact(&mut b).is_err());
        drop(server);
        assert!(!dir.join(VIEWER_FILE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
