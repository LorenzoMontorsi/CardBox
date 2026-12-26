//! The host side of the agent running in the guest: a shared clipboard.
//!
//! It speaks the protocol of the SPICE agent (`vd_agent.h`), so the guest
//! needs nothing made for CardBox: many Linux distributions come with
//! `spice-vdagent`, and the Guest Additions CD has the one for Windows.
//! The bytes travel through a virtio serial port.
//!
//! Text goes to the guest when a program there pastes it, and comes to
//! the host as soon as the guest copies it.

use cardbox_core::ClipboardMode;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

/// Name of the serial port the agents look for.
pub const PORT_NAME: &str = "com.redhat.spice.0";

/// Longest text that crosses, in bytes.
const MAX_TEXT: usize = 16 << 20;
/// Longest image (uncompressed BMP) that crosses, in bytes.
const MAX_IMAGE: usize = 64 << 20;
/// Longest message kept; longer ones are read and thrown away.
const MAX_MESSAGE: usize = MAX_IMAGE + 64;
const MAX_CHUNK: usize = 2048;
const MESSAGE_HEADER: usize = 20;

const CLIENT_PORT: u32 = 1;
const PROTOCOL: u32 = 1;

const MSG_CLIPBOARD: u32 = 4;
const MSG_CAPABILITIES: u32 = 6;
const MSG_GRAB: u32 = 7;
const MSG_REQUEST: u32 = 8;
const MSG_FILE_START: u32 = 10;
const MSG_FILE_STATUS: u32 = 11;
const MSG_FILE_DATA: u32 = 12;

const CAP_BY_DEMAND: u32 = 1 << 5;
const CAP_SELECTION: u32 = 1 << 6;
const CAP_GUEST_CRLF: u32 = 1 << 9;
/// The guest turned file transfer off: do not send it files.
const CAP_FILE_XFER_DISABLED: u32 = 1 << 13;

/// The guest has made room and is ready for the file's bytes.
const FILE_STATUS_CAN_SEND: u32 = 0;
/// The file arrived whole.
const FILE_STATUS_SUCCESS: u32 = 3;
/// How much of a file goes in one message (split again into chunks).
const FILE_PIECE: usize = 64 << 10;

const TYPE_NONE: u32 = 0;
const TYPE_TEXT: u32 = 1;
/// A bitmap, the one image format both agents (Windows and Linux) share.
const TYPE_IMAGE_BMP: u32 = 3;

#[derive(Default)]
struct Shared {
    mode: ClipboardMode,
    connected: bool,
    /// Text the host has copied.
    offer: Option<Arc<str>>,
    /// An image (BMP bytes) the host has copied. At most one of `offer` and
    /// `offer_image` is set: the clipboard holds one thing at a time.
    offer_image: Option<Arc<[u8]>>,
    /// The guest has not heard of it yet.
    announce: bool,
    /// Text the guest has copied, on its way to the host.
    received: Option<String>,
    /// An image (BMP bytes) the guest has copied, on its way to the host.
    received_image: Option<Vec<u8>>,
    /// Files the host dropped on the window, waiting to go to the guest:
    /// each a name and where its bytes come from.
    files: VecDeque<(String, FileSource)>,
}

/// Where a file's bytes come from. A dropped file is read from disk a piece at
/// a time, so a huge one (an ISO, say) never sits in memory whole — which also
/// lets it work on a 32-bit host, where it could not be allocated at all.
#[derive(Clone)]
enum FileSource {
    /// Bytes already in memory (small files and the tests).
    Memory(Arc<[u8]>),
    /// A file on the host disk, with its size, read as it is sent.
    Disk { path: std::path::PathBuf, size: u64 },
}

impl FileSource {
    fn size(&self) -> u64 {
        match self {
            FileSource::Memory(d) => d.len() as u64,
            FileSource::Disk { size, .. } => *size,
        }
    }
}

/// What the machine and its window share about the clipboard.
#[derive(Default)]
pub struct AgentLink(Mutex<Shared>);

impl AgentLink {
    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_mode(&self, mode: ClipboardMode) {
        let mut s = self.lock();
        s.mode = mode;
        if !mode.to_guest() {
            s.offer = None;
            s.offer_image = None;
        }
        if !mode.to_host() {
            s.received = None;
            s.received_image = None;
        }
    }

    pub fn mode(&self) -> ClipboardMode {
        self.lock().mode
    }

    /// An agent runs in the guest.
    pub fn connected(&self) -> bool {
        self.lock().connected
    }

    /// The host has copied `text`: the guest may paste it. It takes effect
    /// at the next [`AgentHandle::sync`](crate::devices::virtio::AgentHandle).
    pub fn offer(&self, text: &str) {
        let mut s = self.lock();
        if s.mode.to_guest() && text.len() <= MAX_TEXT {
            s.offer = Some(text.into());
            s.offer_image = None;
            s.announce = true;
        }
    }

    /// The host has copied an image, as the bytes of a BMP file: the guest
    /// may paste it. Like [`offer`](Self::offer), but for a picture.
    pub fn offer_image(&self, bmp: &[u8]) {
        let mut s = self.lock();
        if s.mode.to_guest() && bmp.len() <= MAX_IMAGE {
            s.offer_image = Some(bmp.into());
            s.offer = None;
            s.announce = true;
        }
    }

    /// The host dropped a file on the window: send it to the guest, where
    /// the agent saves it (the Downloads folder, usually). Files go one at a
    /// time, in the order they were dropped. This form keeps the bytes in
    /// memory; for anything large use [`send_file_on_disk`](Self::send_file_on_disk).
    pub fn send_file(&self, name: &str, data: Vec<u8>) {
        self.lock()
            .files
            .push_back((name.into(), FileSource::Memory(data.into())));
    }

    /// Like [`send_file`](Self::send_file), but the bytes are read from the file
    /// at `path` (of length `size`) a piece at a time as it is sent, so a large
    /// file never sits in memory.
    pub fn send_file_on_disk(&self, name: &str, path: std::path::PathBuf, size: u64) {
        self.lock()
            .files
            .push_back((name.into(), FileSource::Disk { path, size }));
    }

    /// Something waits for the next [`AgentHandle::sync`](crate::devices::virtio::AgentHandle).
    pub fn pending(&self) -> bool {
        let s = self.lock();
        s.connected && (s.announce || !s.files.is_empty())
    }

    /// Text copied in the guest since the last call.
    pub fn take_received(&self) -> Option<String> {
        self.lock().received.take()
    }

    /// An image (BMP bytes) copied in the guest since the last call.
    pub fn take_received_image(&self) -> Option<Vec<u8>> {
        self.lock().received_image.take()
    }
}

/// A file on its way to the guest.
struct FileSend {
    id: u32,
    /// The file's name, kept so it can be sent again after a reconnection.
    name: String,
    /// Where the bytes come from, kept so it can be sent again after a
    /// reconnection.
    source: FileSource,
    /// Total length, in bytes.
    size: u64,
    /// How many bytes have been turned into messages so far.
    offset: u64,
    /// An open handle to the disk file, once sending has begun.
    file: Option<std::fs::File>,
    /// The guest has said it is ready for the bytes.
    ready: bool,
}

/// The conversation with the agent: bytes in, bytes out.
pub(crate) struct Agent {
    link: Arc<AgentLink>,
    /// Bytes of an incomplete chunk.
    input: Vec<u8>,
    /// Bytes of an incomplete message.
    message: Vec<u8>,
    /// Bytes still to come of a message too long to keep.
    skip: usize,
    /// What the agent can do; 0 until it says so.
    caps: u32,
    /// The file being sent to the guest, if any: one at a time.
    sending: Option<FileSend>,
    /// The number for the next file transfer.
    next_id: u32,
}

fn word(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().unwrap()))
}

/// Line ends as `\n`, or as `\r\n`.
fn line_ends(text: &str, crlf: bool) -> String {
    let text = text.replace("\r\n", "\n");
    if crlf {
        text.replace('\n', "\r\n")
    } else {
        text
    }
}

fn send(out: &mut Vec<u8>, kind: u32, data: &[u8]) {
    let mut m = Vec::with_capacity(MESSAGE_HEADER + data.len());
    m.extend_from_slice(&PROTOCOL.to_le_bytes());
    m.extend_from_slice(&kind.to_le_bytes());
    m.extend_from_slice(&0u64.to_le_bytes());
    m.extend_from_slice(&(data.len() as u32).to_le_bytes());
    m.extend_from_slice(data);
    for chunk in m.chunks(MAX_CHUNK) {
        out.extend_from_slice(&CLIENT_PORT.to_le_bytes());
        out.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
        out.extend_from_slice(chunk);
    }
}

impl Agent {
    pub fn new(link: Arc<AgentLink>) -> Self {
        link.lock().connected = false;
        Agent {
            link,
            input: Vec::new(),
            message: Vec::new(),
            skip: 0,
            caps: 0,
            sending: None,
            next_id: 0,
        }
    }

    pub fn save(&self, w: &mut crate::state::StateWriter) {
        crate::save_fields!(w, self; input, message, skip, caps);
    }

    pub fn load(&mut self, r: &mut crate::state::StateReader) -> crate::Result<()> {
        crate::load_fields!(r, self; input, message, skip, caps);
        // A file in flight does not survive a save: it starts over if dropped
        // again.
        self.sending = None;
        let mut s = self.link.lock();
        s.connected = self.caps != 0;
        s.announce = s.offer.is_some() || s.offer_image.is_some();
        Ok(())
    }

    /// The guest opened or closed the port.
    pub fn opened(&mut self, open: bool, out: &mut Vec<u8>) {
        self.input.clear();
        self.message.clear();
        self.skip = 0;
        self.caps = 0;
        // A file was on its way when the port closed: the guest throws away a
        // half-sent transfer, so put the file back at the head of the queue to
        // send again, whole, on the next connection.
        if let Some(f) = self.sending.take() {
            self.link.lock().files.push_front((f.name, f.source));
        }
        self.link.lock().connected = false;
        if open {
            self.announce(true, out);
        }
    }

    fn announce(&self, request: bool, out: &mut Vec<u8>) {
        let mut d = (request as u32).to_le_bytes().to_vec();
        d.extend_from_slice(&(CAP_BY_DEMAND | CAP_SELECTION).to_le_bytes());
        send(out, MSG_CAPABILITIES, &d);
    }

    /// Sends a clipboard message, about the ordinary clipboard where the
    /// agent knows of others (X11 has more).
    fn clipboard(&self, kind: u32, what: u32, data: &[u8], out: &mut Vec<u8>) {
        let mut d = Vec::with_capacity(8 + data.len());
        if self.caps & CAP_SELECTION != 0 {
            d.extend_from_slice(&[0; 4]);
        }
        d.extend_from_slice(&what.to_le_bytes());
        d.extend_from_slice(data);
        send(out, kind, &d);
    }

    /// Tells the guest what changed on the host: a new clipboard, or the
    /// start of a file the host dropped on the window.
    pub fn sync(&mut self, out: &mut Vec<u8>) {
        // The clipboard: say a new text or picture is there, by demand.
        if self.caps & CAP_BY_DEMAND != 0 {
            let mut s = self.link.lock();
            if std::mem::take(&mut s.announce) {
                let what = if s.offer.is_some() {
                    Some(TYPE_TEXT)
                } else if s.offer_image.is_some() {
                    Some(TYPE_IMAGE_BMP)
                } else {
                    None
                };
                drop(s);
                if let Some(what) = what {
                    self.clipboard(MSG_GRAB, what, &[], out);
                }
            }
        }
        // A dropped file: begin the next one when none is on its way and the
        // guest has not turned file transfer off.
        if self.caps != 0 && self.caps & CAP_FILE_XFER_DISABLED == 0 && self.sending.is_none() {
            let next = self.link.lock().files.pop_front();
            if let Some((name, source)) = next {
                // Open a disk file now, so a vanished file is dropped before the
                // guest is told anything.
                let file = match &source {
                    FileSource::Disk { path, .. } => match std::fs::File::open(path) {
                        Ok(f) => Some(f),
                        Err(e) => {
                            log::warn!("file to guest: cannot open {}: {e}", path.display());
                            return;
                        }
                    },
                    FileSource::Memory(_) => None,
                };
                let size = source.size();
                let id = self.next_id;
                self.next_id = self.next_id.wrapping_add(1);
                let meta = format!("[vdagent-file-xfer]\nname={name}\nsize={size}\n");
                let mut d = id.to_le_bytes().to_vec();
                d.extend_from_slice(meta.as_bytes());
                // The agent for Windows reads this metadata as a C string
                // (strstr), so it must end in NUL; the one for Linux takes the
                // length and tolerates the extra byte. Real SPICE clients send
                // it too.
                d.push(0);
                log::debug!("file to guest: start {id}, {size} bytes");
                send(out, MSG_FILE_START, &d);
                self.sending = Some(FileSend {
                    id,
                    name,
                    source,
                    size,
                    offset: 0,
                    file,
                    ready: false,
                });
            }
        }
    }

    /// Writes more of the file on its way to the guest, up to about `room`
    /// bytes, once the guest is ready for it. Called as the guest makes room.
    pub fn stream(&mut self, room: usize, out: &mut Vec<u8>) {
        let Some(f) = self.sending.as_mut() else {
            return;
        };
        if !f.ready {
            return;
        }
        while f.offset < f.size && out.len() < room {
            let want = (f.size - f.offset).min(FILE_PIECE as u64) as usize;
            let mut piece = vec![0u8; want];
            let got = match &f.source {
                FileSource::Memory(data) => {
                    let start = f.offset as usize;
                    piece.copy_from_slice(&data[start..start + want]);
                    want
                }
                FileSource::Disk { .. } => {
                    use std::io::Read;
                    match f.file.as_mut().map(|file| file.read(&mut piece)) {
                        Some(Ok(n)) => n,
                        _ => {
                            log::warn!("file to guest: read failed, stopping");
                            self.sending = None;
                            return;
                        }
                    }
                }
            };
            if got == 0 {
                // The file is shorter than it said: stop here.
                log::warn!("file to guest: shorter than expected");
                self.sending = None;
                return;
            }
            let mut d = Vec::with_capacity(12 + got);
            d.extend_from_slice(&f.id.to_le_bytes());
            d.extend_from_slice(&(got as u64).to_le_bytes());
            d.extend_from_slice(&piece[..got]);
            send(out, MSG_FILE_DATA, &d);
            f.offset += got as u64;
        }
        if f.offset >= f.size {
            // All sent; the guest will confirm, and the next file may start.
            self.sending = None;
        }
    }

    /// Takes bytes written by the guest.
    pub fn receive(&mut self, data: &[u8], out: &mut Vec<u8>) {
        self.input.extend_from_slice(data);
        let input = std::mem::take(&mut self.input);
        let mut rest = &input[..];
        while let (Some(_port), Some(size)) = (word(rest, 0), word(rest, 4)) {
            let size = size as usize;
            if size > MAX_CHUNK {
                log::warn!("guest agent: a chunk of {size} bytes, ignoring what it wrote");
                rest = &[];
                self.message.clear();
                break;
            }
            let Some(chunk) = rest.get(8..8 + size) else {
                break;
            };
            self.chunk(chunk, out);
            rest = &rest[8 + size..];
        }
        self.input = rest.to_vec();
    }

    fn chunk(&mut self, chunk: &[u8], out: &mut Vec<u8>) {
        if self.skip > 0 {
            self.skip = self.skip.saturating_sub(chunk.len());
            return;
        }
        self.message.extend_from_slice(chunk);
        let Some(size) = word(&self.message, 16) else {
            return;
        };
        let total = (size as usize).saturating_add(MESSAGE_HEADER);
        if total > MAX_MESSAGE {
            self.skip = total - self.message.len();
            self.message = Vec::new();
        } else if self.message.len() >= total {
            let m = std::mem::take(&mut self.message);
            let kind = word(&m, 4).unwrap();
            self.dispatch(kind, &m[MESSAGE_HEADER..total], out);
        }
    }

    fn dispatch(&mut self, kind: u32, data: &[u8], out: &mut Vec<u8>) {
        log::debug!("guest agent: message {kind}, {} bytes", data.len());
        if kind == MSG_CAPABILITIES {
            let (Some(request), Some(caps)) = (word(data, 0), word(data, 4)) else {
                return;
            };
            self.caps = caps;
            if request != 0 {
                self.announce(false, out);
            }
            let mut s = self.link.lock();
            s.connected = true;
            s.announce = s.offer.is_some();
            drop(s);
            return self.sync(out);
        }
        if kind == MSG_FILE_STATUS {
            if let (Some(id), Some(result)) = (word(data, 0), word(data, 4)) {
                if let Some(f) = self.sending.as_mut() {
                    if f.id == id {
                        if result == FILE_STATUS_CAN_SEND {
                            f.ready = true;
                        } else if result != FILE_STATUS_SUCCESS {
                            log::warn!("file to guest: the agent refused it (status {result})");
                            self.sending = None;
                        }
                    }
                }
            }
            return;
        }
        if !matches!(kind, MSG_CLIPBOARD | MSG_GRAB | MSG_REQUEST) {
            return;
        }
        let data = if self.caps & CAP_SELECTION != 0 {
            // Selecting text is not copying it: only the clipboard counts.
            match data.split_at_checked(4) {
                Some(([0, ..], data)) => data,
                _ => return,
            }
        } else {
            data
        };
        let mode = self.link.mode();
        match kind {
            MSG_GRAB => {
                // The clipboard is now of the guest.
                let mut s = self.link.lock();
                s.offer = None;
                s.offer_image = None;
                s.announce = false;
                drop(s);
                let has = |t: u32| data.chunks_exact(4).any(|c| word(c, 0) == Some(t));
                if mode.to_host() {
                    // Text wins over a picture when both are on the clipboard.
                    if has(TYPE_TEXT) {
                        self.clipboard(MSG_REQUEST, TYPE_TEXT, &[], out);
                    } else if has(TYPE_IMAGE_BMP) {
                        self.clipboard(MSG_REQUEST, TYPE_IMAGE_BMP, &[], out);
                    }
                }
            }
            MSG_REQUEST => {
                let s = self.link.lock();
                match word(data, 0) {
                    Some(TYPE_TEXT) if s.offer.is_some() => {
                        let text = s.offer.clone().unwrap();
                        drop(s);
                        let text = line_ends(&text, self.caps & CAP_GUEST_CRLF != 0);
                        self.clipboard(MSG_CLIPBOARD, TYPE_TEXT, text.as_bytes(), out);
                    }
                    Some(TYPE_IMAGE_BMP) if s.offer_image.is_some() => {
                        let bmp = s.offer_image.clone().unwrap();
                        drop(s);
                        self.clipboard(MSG_CLIPBOARD, TYPE_IMAGE_BMP, &bmp, out);
                    }
                    // Programs there are waiting for an answer.
                    _ => {
                        drop(s);
                        self.clipboard(MSG_CLIPBOARD, TYPE_NONE, &[], out);
                    }
                }
            }
            _ => {
                if !mode.to_host() {
                    return;
                }
                match word(data, 0) {
                    Some(TYPE_TEXT) => {
                        let text = String::from_utf8_lossy(&data[4..]);
                        let text = line_ends(text.trim_end_matches('\0'), cfg!(windows));
                        self.link.lock().received = Some(text);
                    }
                    Some(TYPE_IMAGE_BMP) => {
                        self.link.lock().received_image = Some(data[4..].to_vec());
                    }
                    _ => {}
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A message as the agent in the guest would send it.
    pub fn message(kind: u32, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        send(&mut out, kind, data);
        out
    }

    /// Puts chunks back together: (kind, data) of each message.
    pub fn messages(mut b: &[u8]) -> Vec<(u32, Vec<u8>)> {
        let mut all = Vec::new();
        while !b.is_empty() {
            let n = word(b, 4).unwrap() as usize;
            assert!(n <= MAX_CHUNK);
            all.extend_from_slice(&b[8..8 + n]);
            b = &b[8 + n..];
        }
        let mut found = Vec::new();
        let mut m = &all[..];
        while !m.is_empty() {
            let end = MESSAGE_HEADER + word(m, 16).unwrap() as usize;
            found.push((word(m, 4).unwrap(), m[MESSAGE_HEADER..end].to_vec()));
            m = &m[end..];
        }
        found
    }

    pub fn words(w: &[u32]) -> Vec<u8> {
        w.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    fn agent(mode: ClipboardMode, caps: u32) -> (Arc<AgentLink>, Agent) {
        let link = Arc::new(AgentLink::default());
        link.set_mode(mode);
        let mut a = Agent::new(link.clone());
        let mut out = Vec::new();
        a.opened(true, &mut out);
        assert_eq!(messages(&out)[0].0, MSG_CAPABILITIES);
        assert!(!link.connected());
        a.receive(&message(MSG_CAPABILITIES, &words(&[1, caps])), &mut out);
        assert!(link.connected());
        (link, a)
    }

    #[test]
    fn host_text_goes_to_the_guest_when_asked() {
        // As the agent for Windows: no selections, CR LF.
        let (link, mut a) = agent(ClipboardMode::Bidirectional, CAP_BY_DEMAND | CAP_GUEST_CRLF);
        let long = "riga è\n".repeat(1000);
        link.offer(&long);
        let mut out = Vec::new();
        a.sync(&mut out);
        assert_eq!(messages(&out), [(MSG_GRAB, words(&[TYPE_TEXT]))]);
        out.clear();
        a.sync(&mut out);
        assert!(out.is_empty(), "said once");
        a.receive(&message(MSG_REQUEST, &words(&[TYPE_TEXT])), &mut out);
        let mut want = words(&[TYPE_TEXT]);
        want.extend("riga è\r\n".repeat(1000).bytes());
        assert_eq!(messages(&out), [(MSG_CLIPBOARD, want)]);
    }

    #[test]
    fn guest_text_comes_to_the_host() {
        // As the agent for Linux, writing a few bytes at a time.
        let (link, mut a) = agent(ClipboardMode::Bidirectional, CAP_BY_DEMAND | CAP_SELECTION);
        let mut out = Vec::new();
        // The selection made with the mouse stays in the guest.
        a.receive(&message(MSG_GRAB, &words(&[1, TYPE_TEXT])), &mut out);
        assert!(out.is_empty());
        a.receive(&message(MSG_GRAB, &words(&[0, 2, TYPE_TEXT])), &mut out);
        assert_eq!(messages(&out), [(MSG_REQUEST, words(&[0, TYPE_TEXT]))]);
        let mut data = words(&[0, TYPE_TEXT]);
        data.extend("ciao ".repeat(2000).bytes());
        for part in message(MSG_CLIPBOARD, &data).chunks(700) {
            a.receive(part, &mut out);
        }
        assert_eq!(link.take_received(), Some("ciao ".repeat(2000)));
        assert_eq!(link.take_received(), None);
    }

    #[test]
    fn host_image_goes_to_the_guest() {
        let (link, mut a) = agent(ClipboardMode::Bidirectional, CAP_BY_DEMAND);
        let bmp = b"BM\x01\x02\x03\x04 a picture".to_vec();
        link.offer_image(&bmp);
        let mut out = Vec::new();
        a.sync(&mut out);
        // The guest is told a picture is there, not text.
        assert_eq!(messages(&out), [(MSG_GRAB, words(&[TYPE_IMAGE_BMP]))]);
        out.clear();
        a.receive(&message(MSG_REQUEST, &words(&[TYPE_IMAGE_BMP])), &mut out);
        let mut want = words(&[TYPE_IMAGE_BMP]);
        want.extend_from_slice(&bmp);
        assert_eq!(messages(&out), [(MSG_CLIPBOARD, want)]);
    }

    #[test]
    fn guest_image_comes_to_the_host() {
        let (link, mut a) = agent(ClipboardMode::Bidirectional, CAP_BY_DEMAND);
        let mut out = Vec::new();
        a.receive(&message(MSG_GRAB, &words(&[TYPE_IMAGE_BMP])), &mut out);
        assert_eq!(messages(&out), [(MSG_REQUEST, words(&[TYPE_IMAGE_BMP]))]);
        let mut data = words(&[TYPE_IMAGE_BMP]);
        data.extend_from_slice(b"BM the bytes of the picture");
        for part in message(MSG_CLIPBOARD, &data).chunks(8) {
            a.receive(part, &mut out);
        }
        assert_eq!(
            link.take_received_image().as_deref(),
            Some(&b"BM the bytes of the picture"[..])
        );
        assert_eq!(link.take_received_image(), None);
    }

    #[test]
    fn text_is_preferred_to_a_picture() {
        let (_link, mut a) = agent(ClipboardMode::Bidirectional, CAP_BY_DEMAND);
        let mut out = Vec::new();
        // The guest has both on its clipboard: the host asks for the text.
        a.receive(
            &message(MSG_GRAB, &words(&[TYPE_IMAGE_BMP, TYPE_TEXT])),
            &mut out,
        );
        assert_eq!(messages(&out), [(MSG_REQUEST, words(&[TYPE_TEXT]))]);
    }

    #[test]
    fn a_dropped_file_is_sent() {
        // File transfer does not depend on the clipboard being on.
        let (link, mut a) = agent(ClipboardMode::Disabled, CAP_BY_DEMAND);
        link.send_file("foto.png", b"hello guest".to_vec());
        assert!(link.pending());
        let mut out = Vec::new();
        a.sync(&mut out);
        let msgs = messages(&out);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].0, MSG_FILE_START);
        assert_eq!(word(&msgs[0].1, 0), Some(0)); // id 0
        let meta = std::str::from_utf8(&msgs[0].1[4..]).unwrap();
        assert!(meta.contains("name=foto.png"), "{meta}");
        assert!(meta.contains("size=11"), "{meta}");
        // Nothing of the file crosses until the guest is ready.
        out.clear();
        a.stream(1 << 20, &mut out);
        assert!(out.is_empty());
        // The guest says go: the bytes stream, with the id and the length.
        a.receive(
            &message(MSG_FILE_STATUS, &words(&[0, FILE_STATUS_CAN_SEND])),
            &mut out,
        );
        out.clear();
        a.stream(1 << 20, &mut out);
        let msgs = messages(&out);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].0, MSG_FILE_DATA);
        let data = &msgs[0].1;
        assert_eq!(word(data, 0), Some(0));
        assert_eq!(u64::from_le_bytes(data[4..12].try_into().unwrap()), 11);
        assert_eq!(&data[12..], b"hello guest");
        // The transfer is over: nothing more streams.
        out.clear();
        a.stream(1 << 20, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn a_big_file_streams_in_pieces_as_room_allows() {
        let (link, mut a) = agent(ClipboardMode::Disabled, CAP_BY_DEMAND);
        let big = vec![7u8; 200 << 10]; // bigger than one piece
        link.send_file("big.bin", big.clone());
        let mut out = Vec::new();
        a.sync(&mut out); // START
        a.receive(
            &message(MSG_FILE_STATUS, &words(&[0, FILE_STATUS_CAN_SEND])),
            &mut out,
        );
        // Small room each time: it takes several calls to send it all.
        let mut got = Vec::new();
        let mut rounds = 0;
        loop {
            let mut part = Vec::new();
            a.stream(40 << 10, &mut part);
            if part.is_empty() {
                break;
            }
            rounds += 1;
            for (kind, d) in messages(&part) {
                assert_eq!(kind, MSG_FILE_DATA);
                got.extend_from_slice(&d[12..]);
            }
            assert!(rounds < 100, "should finish");
        }
        assert!(rounds > 1, "took more than one call");
        assert_eq!(got, big);
    }

    #[test]
    fn a_file_on_disk_streams_from_disk_a_piece_at_a_time() {
        // A dropped file is read from the host disk as it is sent, so a huge
        // one never sits in memory. Write a file, send it by path, read it back.
        let body: Vec<u8> = (0..100_000u32).map(|i| i as u8).collect();
        let path = std::env::temp_dir().join(format!("cardbox-xfer-{}.bin", std::process::id()));
        std::fs::write(&path, &body).unwrap();

        let (link, mut a) = agent(ClipboardMode::Disabled, CAP_BY_DEMAND);
        link.send_file_on_disk("iso.bin", path.clone(), body.len() as u64);
        let mut out = Vec::new();
        a.sync(&mut out); // START
        let start = messages(&out);
        assert_eq!(start[0].0, MSG_FILE_START);
        let meta = std::str::from_utf8(&start[0].1[4..]).unwrap();
        assert!(meta.contains("name=iso.bin"), "{meta}");
        assert!(meta.contains("size=100000"), "{meta}");
        // Stream it all, a little room at a time, and reassemble.
        a.receive(
            &message(MSG_FILE_STATUS, &words(&[0, FILE_STATUS_CAN_SEND])),
            &mut out,
        );
        let mut got = Vec::new();
        loop {
            let mut part = Vec::new();
            a.stream(16 << 10, &mut part);
            if part.is_empty() {
                break;
            }
            for (kind, d) in messages(&part) {
                assert_eq!(kind, MSG_FILE_DATA);
                got.extend_from_slice(&d[12..]);
            }
        }
        assert_eq!(got, body);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn a_vanished_file_on_disk_is_dropped_without_telling_the_guest() {
        // If the file is gone by the time it would be sent, nothing is started.
        let (link, mut a) = agent(ClipboardMode::Disabled, CAP_BY_DEMAND);
        let gone = std::env::temp_dir().join("cardbox-xfer-does-not-exist.bin");
        link.send_file_on_disk("gone.bin", gone, 123);
        let mut out = Vec::new();
        a.sync(&mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn a_file_is_not_sent_when_the_guest_forbids_it() {
        let (link, mut a) = agent(
            ClipboardMode::Disabled,
            CAP_BY_DEMAND | CAP_FILE_XFER_DISABLED,
        );
        link.send_file("x", b"data".to_vec());
        let mut out = Vec::new();
        a.sync(&mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn a_file_is_sent_again_after_a_reconnection() {
        // The agent can drop the port in the middle of a transfer (it does so
        // while the guest boots). The whole file must go again, not be lost.
        let (link, mut a) = agent(ClipboardMode::Disabled, CAP_BY_DEMAND);
        link.send_file("relazione.pdf", b"the whole file".to_vec());
        let mut out = Vec::new();
        a.sync(&mut out); // START, id 0
        assert_eq!(messages(&out)[0].0, MSG_FILE_START);
        a.receive(
            &message(MSG_FILE_STATUS, &words(&[0, FILE_STATUS_CAN_SEND])),
            &mut out,
        );
        // The port drops with the file still on its way.
        out.clear();
        a.opened(false, &mut out);
        // The guest comes back: the file starts over, with a fresh id.
        a.opened(true, &mut out);
        out.clear();
        a.receive(
            &message(MSG_CAPABILITIES, &words(&[1, CAP_BY_DEMAND])),
            &mut out,
        );
        let msgs = messages(&out);
        let start = msgs.iter().find(|m| m.0 == MSG_FILE_START).expect("resent");
        assert_eq!(word(&start.1, 0), Some(1), "a fresh id");
        let meta = std::str::from_utf8(&start.1[4..]).unwrap();
        assert!(meta.contains("name=relazione.pdf"), "{meta}");
        assert!(meta.contains("size=14"), "{meta}");
        // And every byte streams again from the start.
        a.receive(
            &message(MSG_FILE_STATUS, &words(&[1, FILE_STATUS_CAN_SEND])),
            &mut out,
        );
        out.clear();
        a.stream(1 << 20, &mut out);
        let data = &messages(&out)[0].1;
        assert_eq!(&data[12..], b"the whole file");
    }

    #[test]
    fn each_direction_can_be_closed() {
        let caps = CAP_BY_DEMAND;
        let grab = message(MSG_GRAB, &words(&[TYPE_TEXT]));
        let ask = message(MSG_REQUEST, &words(&[TYPE_TEXT]));
        let mut text = words(&[TYPE_TEXT]);
        text.extend(b"x");
        let text = message(MSG_CLIPBOARD, &text);
        for mode in [ClipboardMode::Disabled, ClipboardMode::ToGuest] {
            let (link, mut a) = agent(mode, caps);
            let mut out = Vec::new();
            a.receive(&grab, &mut out);
            assert!(out.is_empty());
            a.receive(&text, &mut out);
            assert_eq!(link.take_received(), None);
        }
        for mode in [ClipboardMode::Disabled, ClipboardMode::ToHost] {
            let (link, mut a) = agent(mode, caps);
            link.offer("segreto");
            let mut out = Vec::new();
            a.sync(&mut out);
            assert!(out.is_empty());
            a.receive(&ask, &mut out);
            assert_eq!(messages(&out), [(MSG_CLIPBOARD, words(&[TYPE_NONE]))]);
        }
        // Closed later: what was offered is no longer there.
        let (link, mut a) = agent(ClipboardMode::ToGuest, caps);
        link.offer("segreto");
        link.set_mode(ClipboardMode::Disabled);
        let mut out = Vec::new();
        a.receive(&ask, &mut out);
        assert_eq!(messages(&out), [(MSG_CLIPBOARD, words(&[TYPE_NONE]))]);
    }

    #[test]
    fn nonsense_from_the_guest_is_survived() {
        let (link, mut a) = agent(ClipboardMode::Bidirectional, CAP_BY_DEMAND);
        let mut out = Vec::new();
        a.receive(&words(&[1, u32::MAX, 5, 5]), &mut out);
        a.receive(&words(&[1, 4, 7]), &mut out);
        a.opened(true, &mut out);
        // A message too long to keep is read to its end, then all is well.
        let mut long = words(&[1, MESSAGE_HEADER as u32, 1, MSG_CLIPBOARD, 0, 0, 80 << 20]);
        let mut chunk = words(&[1, MAX_CHUNK as u32]);
        chunk.resize(8 + MAX_CHUNK, 0);
        for _ in 0..(80 << 20) / MAX_CHUNK {
            long.extend_from_slice(&chunk);
        }
        a.receive(&long, &mut out);
        for kind in 0..20 {
            for len in 0..12 {
                a.receive(&message(kind, &vec![0xFF; len]), &mut out);
            }
        }
        a.receive(
            &message(MSG_CAPABILITIES, &words(&[0, CAP_BY_DEMAND])),
            &mut out,
        );
        let mut data = words(&[TYPE_TEXT]);
        data.extend(b"ok");
        a.receive(&message(MSG_CLIPBOARD, &data), &mut out);
        assert_eq!(link.take_received().as_deref(), Some("ok"));
    }
}
