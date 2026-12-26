//! Shared folders: a FUSE server (the protocol of virtio-fs) on folders of
//! the host. The guest sees one file system, whose root lists the folders.
//!
//! The guest is not trusted. A path is always a folder of the
//! configuration and names checked one by one; symbolic links are shown
//! but never followed here, and the guest cannot make any, so nothing
//! leads out of the folders.

use cardbox_core::SharedFolder;
use std::collections::{BTreeMap, HashMap};
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, ErrorKind};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The largest read or write in one request, and what a request has around
/// it at most.
const MAX_IO: usize = 1 << 20;
const PAGE: usize = 4096;
const HEADER: usize = 16;
/// Seconds the guest may trust what it read about a file: the host may
/// change it.
const VALID: u64 = 1;
const MAX_HANDLES: usize = 1 << 16;

// Linux error numbers, whatever the host.
const EIO: i32 = 5;
const EBADF: i32 = 9;
const EACCES: i32 = 13;
const EEXIST: i32 = 17;
const ENOENT: i32 = 2;
const ENOTDIR: i32 = 20;
const EISDIR: i32 = 21;
const EINVAL: i32 = 22;
const ENFILE: i32 = 23;
const EPERM: i32 = 1;
const ENOSYS: i32 = 38;
const EOPNOTSUPP: i32 = 95;
const ESTALE: i32 = 116;

pub(crate) mod op {
    pub const LOOKUP: u32 = 1;
    pub const FORGET: u32 = 2;
    pub const GETATTR: u32 = 3;
    pub const SETATTR: u32 = 4;
    pub const READLINK: u32 = 5;
    pub const SYMLINK: u32 = 6;
    pub const MKNOD: u32 = 8;
    pub const MKDIR: u32 = 9;
    pub const UNLINK: u32 = 10;
    pub const RMDIR: u32 = 11;
    pub const RENAME: u32 = 12;
    pub const LINK: u32 = 13;
    pub const OPEN: u32 = 14;
    pub const READ: u32 = 15;
    pub const WRITE: u32 = 16;
    pub const STATFS: u32 = 17;
    pub const RELEASE: u32 = 18;
    pub const FSYNC: u32 = 20;
    pub const FLUSH: u32 = 25;
    pub const INIT: u32 = 26;
    pub const OPENDIR: u32 = 27;
    pub const READDIR: u32 = 28;
    pub const RELEASEDIR: u32 = 29;
    pub const FSYNCDIR: u32 = 30;
    pub const CREATE: u32 = 35;
    pub const DESTROY: u32 = 38;
    pub const BATCH_FORGET: u32 = 42;
    pub const FALLOCATE: u32 = 43;
    pub const READDIRPLUS: u32 = 44;
    pub const RENAME2: u32 = 45;
}

const S_IFMT: u32 = 0o170000;
const S_IFREG: u32 = 0o100000;
const S_IFDIR: u32 = 0o040000;
const S_IFLNK: u32 = 0o120000;

const SET_MODE: u32 = 1;
const SET_SIZE: u32 = 1 << 3;
const SET_ATIME: u32 = 1 << 4;
const SET_MTIME: u32 = 1 << 5;
const SET_ATIME_NOW: u32 = 1 << 7;
const SET_MTIME_NOW: u32 = 1 << 8;

const O_EXCL: u32 = 0o200;
const O_TRUNC: u32 = 0o1000;

type Result<T> = std::result::Result<T, i32>;

fn errno(e: io::Error) -> i32 {
    match e.kind() {
        ErrorKind::NotFound => ENOENT,
        ErrorKind::PermissionDenied => EACCES,
        ErrorKind::AlreadyExists => EEXIST,
        ErrorKind::DirectoryNotEmpty => 39,
        ErrorKind::NotADirectory => ENOTDIR,
        ErrorKind::IsADirectory => EISDIR,
        ErrorKind::StorageFull => 28,
        ErrorKind::QuotaExceeded => 122,
        ErrorKind::FileTooLarge => 27,
        ErrorKind::CrossesDevices => 18,
        ErrorKind::ReadOnlyFilesystem => 30,
        ErrorKind::InvalidFilename | ErrorKind::InvalidInput => EINVAL,
        ErrorKind::ResourceBusy => 16,
        _ if cfg!(windows) && e.raw_os_error() == Some(32) => 16, // in use
        _ => EIO,
    }
}

/// Whether `name` is one plain name, for the host too.
fn valid_name(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." || name.len() > 255 {
        return false;
    }
    if name.contains(['/', '\0']) {
        return false;
    }
    !cfg!(windows) || valid_on_windows(name)
}

fn valid_on_windows(name: &str) -> bool {
    if name.contains(|c: char| c < ' ' || "\\:*?\"<>|".contains(c)) || name.ends_with([' ', '.']) {
        return false;
    }
    // Names of devices, with any extension.
    let stem = name.split('.').next().unwrap_or("").trim_end();
    let stem = stem.to_ascii_uppercase();
    let numbered = |s: &str| {
        s.strip_prefix("COM")
            .or(s.strip_prefix("LPT"))
            .is_some_and(|n| n.chars().count() == 1 && n.contains(|c| "0123456789¹²³".contains(c)))
    };
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !numbered(&stem)
}

/// The bytes of a request after its header.
struct Args<'a>(&'a [u8]);

impl<'a> Args<'a> {
    fn u32(&self, at: usize) -> Result<u32> {
        let b = self.0.get(at..at + 4).ok_or(EINVAL)?;
        Ok(u32::from_le_bytes(b.try_into().unwrap()))
    }

    fn u64(&self, at: usize) -> Result<u64> {
        let b = self.0.get(at..at + 8).ok_or(EINVAL)?;
        Ok(u64::from_le_bytes(b.try_into().unwrap()))
    }

    /// The zero-terminated names from `at` on.
    fn names(&self, at: usize) -> impl Iterator<Item = &'a str> + use<'a> {
        let bytes = self.0.get(at..).unwrap_or(&[]);
        bytes
            .split(|&b| b == 0)
            .map(|n| std::str::from_utf8(n).unwrap_or(""))
    }

    fn name(&self, at: usize) -> Result<&'a str> {
        self.names(at).next().ok_or(EINVAL)
    }
}

#[derive(Default)]
struct Out(Vec<u8>);

impl Out {
    fn u16(&mut self, v: u16) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }

    fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }

    fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
}

/// What the guest hears about a file.
#[derive(Clone, Debug)]
struct Attr {
    size: u64,
    /// Accessed, modified, changed.
    times: [Duration; 3],
    mode: u32,
}

impl Attr {
    /// Of the root of the file system.
    fn root() -> Attr {
        Attr {
            size: 0,
            times: [Duration::ZERO; 3],
            mode: S_IFDIR | 0o555,
        }
    }

    fn new(m: &Metadata, writable: bool) -> Attr {
        let time = |t: io::Result<SystemTime>| {
            t.ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .unwrap_or_default()
        };
        let kind = m.file_type();
        // Any user of the guest may do what the host lets CardBox do.
        let mut mode = if kind.is_symlink() {
            S_IFLNK | 0o777
        } else if kind.is_dir() {
            S_IFDIR | 0o777
        } else {
            S_IFREG | 0o666 | host::executable(m)
        };
        // The attribute means nothing on a Windows folder.
        let locked = m.permissions().readonly() && !(cfg!(windows) && kind.is_dir());
        if !writable || locked {
            mode &= !0o222;
        }
        Attr {
            size: if kind.is_dir() { 0 } else { m.len() },
            times: [time(m.accessed()), time(m.modified()), host::changed(m)],
            mode,
        }
    }
}

struct Entry {
    name: String,
    attr: Attr,
}

enum Open {
    File {
        file: File,
        write: bool,
    },
    Dir {
        /// Read when the guest starts from the first entry.
        list: Option<Vec<Entry>>,
    },
    /// The file was not there any more when the machine resumed.
    Lost,
}

struct Handle {
    node: u64,
    open: Open,
}

/// Something the guest knows by number.
struct Node {
    /// `folder/dir/file`, or none once deleted.
    path: Option<String>,
    lookups: u64,
}

const ROOT: u64 = 1;

pub struct Server {
    folders: Vec<SharedFolder>,
    nodes: HashMap<u64, Node>,
    ids: HashMap<String, u64>,
    next_node: u64,
    handles: BTreeMap<u64, Handle>,
    next_handle: u64,
    /// The files belong to the last user of the guest who asked, but root.
    owner: (u32, u32),
}

impl Server {
    pub fn new(folders: Vec<SharedFolder>) -> Self {
        let mut s = Server {
            folders,
            nodes: HashMap::new(),
            ids: HashMap::new(),
            next_node: 0,
            handles: BTreeMap::new(),
            next_handle: 0,
            owner: (0, 0),
        };
        s.reset();
        s
    }

    /// Forgets the guest.
    pub fn reset(&mut self) {
        self.handles.clear();
        self.nodes.clear();
        self.ids.clear();
        self.next_node = ROOT + 1;
        self.next_handle = 1;
        self.nodes.insert(
            ROOT,
            Node {
                path: Some(String::new()),
                lookups: 1,
            },
        );
        self.ids.insert(String::new(), ROOT);
    }

    /// Serves one request; the answer has at most `room` bytes. None: the
    /// request has no answer.
    pub fn request(&mut self, request: &[u8], room: usize) -> Option<Vec<u8>> {
        let (header, body) = request.split_at_checked(40)?;
        let h = Args(header);
        let code = h.u32(4).ok()?;
        let unique = h.u64(8).ok()?;
        let node = h.u64(16).ok()?;
        let (uid, gid) = (h.u32(24).ok()?, h.u32(28).ok()?);
        if uid != 0 && uid != u32::MAX {
            self.owner = (uid, gid);
        }
        let a = Args(body);
        match code {
            op::FORGET => {
                self.forget(node, a.u64(0).unwrap_or(0));
                return None;
            }
            op::BATCH_FORGET => {
                let n = a.u32(0).unwrap_or(0) as usize;
                for i in 0..n.min(body.len() / 16) {
                    if let (Ok(node), Ok(n)) = (a.u64(8 + 16 * i), a.u64(16 + 16 * i)) {
                        self.forget(node, n);
                    }
                }
                return None;
            }
            _ => {}
        }
        let mut out = Out(vec![0; HEADER]);
        let result = self.answer(code, node, &a, room.saturating_sub(HEADER), &mut out);
        let error = match result {
            Ok(()) if out.0.len() > room => EINVAL,
            Ok(()) => 0,
            Err(e) => e,
        };
        if error != 0 {
            out.0.truncate(HEADER);
        }
        log::trace!("shared folders: request {code} on {node}: {error}");
        let len = out.0.len() as u32;
        out.0[0..4].copy_from_slice(&len.to_le_bytes());
        out.0[4..8].copy_from_slice(&(-error).to_le_bytes());
        out.0[8..16].copy_from_slice(&unique.to_le_bytes());
        Some(out.0)
    }

    fn answer(&mut self, code: u32, node: u64, a: &Args, room: usize, out: &mut Out) -> Result<()> {
        match code {
            op::INIT => self.init(a, out),
            op::DESTROY => {
                self.reset();
                Ok(())
            }
            op::LOOKUP => {
                let path = match a.name(0)? {
                    // The driver of Windows asks for the root this way.
                    "." => self.path(node)?.to_string(),
                    name => self.child(node, name).map_err(|_| ENOENT)?,
                };
                let attr = self.attr(&path)?;
                self.entry(&path, &attr, out);
                Ok(())
            }
            op::GETATTR => {
                let handle = (a.u32(0)? & 1 != 0).then(|| a.u64(8)).transpose()?;
                let attr = self.attr_of(node, handle)?;
                self.attr_out(node, &attr, out);
                Ok(())
            }
            op::SETATTR => self.set_attr(node, a, out),
            op::READLINK => {
                let (path, _) = self.host(self.path(node)?)?;
                let target = std::fs::read_link(path).map_err(errno)?;
                let target = target.to_str().ok_or(EIO)?;
                let target = if cfg!(windows) {
                    target.replace('\\', "/")
                } else {
                    target.to_string()
                };
                out.0.extend_from_slice(target.as_bytes());
                Ok(())
            }
            op::SYMLINK | op::LINK => Err(EPERM),
            op::MKDIR => {
                let path = self.child(node, a.name(8)?)?;
                std::fs::create_dir(self.writable(&path)?).map_err(errno)?;
                let attr = self.attr(&path)?;
                self.entry(&path, &attr, out);
                Ok(())
            }
            op::MKNOD => {
                let mode = a.u32(0)?;
                if !matches!(mode & S_IFMT, 0 | S_IFREG) {
                    return Err(EPERM);
                }
                let path = self.child(node, a.name(16)?)?;
                let host = self.writable(&path)?;
                File::create_new(&host).map_err(errno)?;
                host::set_mode(&host, mode).ok();
                let attr = self.attr(&path)?;
                self.entry(&path, &attr, out);
                Ok(())
            }
            op::CREATE => {
                let (flags, mode) = (a.u32(0)?, a.u32(4)?);
                let path = self.child(node, a.name(16)?)?;
                self.create(&path, flags, mode, out)
            }
            op::UNLINK | op::RMDIR => {
                let path = self.child(node, a.name(0)?)?;
                let host = self.writable(&path)?;
                let dir = std::fs::symlink_metadata(&host).map_err(errno)?.is_dir();
                match (code == op::RMDIR, dir) {
                    (true, false) => return Err(ENOTDIR),
                    (false, true) => return Err(EISDIR),
                    (true, true) => std::fs::remove_dir(&host),
                    (false, false) => host::unlink(&host),
                }
                .map_err(errno)?;
                self.gone(&path);
                Ok(())
            }
            op::RENAME => self.rename(node, a.u64(0)?, 0, a.names(8)),
            op::RENAME2 => self.rename(node, a.u64(0)?, a.u32(8)?, a.names(16)),
            op::OPEN => {
                let write = a.u32(0)? & 3 != 0;
                let file = self.open(self.path(node)?, write)?;
                let open = Open::File { file, write };
                self.opened(Handle { node, open }, out)
            }
            op::OPENDIR => {
                if self.attr(self.path(node)?)?.mode & S_IFMT != S_IFDIR {
                    return Err(ENOTDIR);
                }
                let open = Open::Dir { list: None };
                self.opened(Handle { node, open }, out)
            }
            op::RELEASE | op::RELEASEDIR => {
                self.handles.remove(&a.u64(0)?);
                Ok(())
            }
            op::READ => {
                let size = (a.u32(16)? as usize).min(MAX_IO).min(room);
                let (file, _) = self.file(a.u64(0)?)?;
                let at = out.0.len();
                out.0.resize(at + size, 0);
                let n = host::read_at(file, &mut out.0[at..], a.u64(8)?).map_err(errno)?;
                out.0.truncate(at + n);
                Ok(())
            }
            op::WRITE => {
                let size = a.u32(16)? as usize;
                let data = a.0.get(40..40 + size).ok_or(EINVAL)?;
                let (file, write) = self.file(a.u64(0)?)?;
                if !write {
                    return Err(EBADF);
                }
                host::write_at(file, data, a.u64(8)?).map_err(errno)?;
                out.u32(size as u32).u32(0);
                Ok(())
            }
            op::FSYNC => {
                if let (file, true) = self.file(a.u64(0)?)? {
                    file.sync_all().map_err(errno)?;
                }
                Ok(())
            }
            op::FLUSH | op::FSYNCDIR => Ok(()),
            op::FALLOCATE => {
                let (file, write) = self.file(a.u64(0)?)?;
                let end = a.u64(8)?.checked_add(a.u64(16)?).ok_or(EINVAL)?;
                if !write {
                    return Err(EBADF);
                }
                match a.u32(24)? {
                    // Space ahead of the size is only a hint.
                    1 => Ok(()),
                    0 if file.metadata().map_err(errno)?.len() < end => {
                        file.set_len(end).map_err(errno)
                    }
                    0 => Ok(()),
                    _ => Err(EOPNOTSUPP),
                }
            }
            op::STATFS => {
                let path = self.path(node).unwrap_or("");
                let name = path.split('/').next().unwrap_or("");
                let folder = self.folders.iter().find(|f| f.name == name);
                let (all, free) = folder
                    .or(self.folders.first())
                    .and_then(|f| host::space(&f.path))
                    .unwrap_or((0, 0));
                let block = PAGE as u64;
                out.u64(all / block).u64(free / block).u64(free / block);
                out.u64(0).u64(0); // files: no count
                out.u32(PAGE as u32).u32(255).u32(PAGE as u32);
                out.0.resize(out.0.len() + 28, 0);
                Ok(())
            }
            op::READDIR | op::READDIRPLUS => self.read_dir(node, code, a, room, out),
            _ => Err(ENOSYS),
        }
    }

    fn init(&mut self, a: &Args, out: &mut Out) -> Result<()> {
        let (major, minor) = (a.u32(0)?, a.u32(4)?);
        if major < 7 || (major == 7 && minor < 23) {
            return Err(71); // EPROTO
        }
        self.reset();
        out.u32(7).u32(minor.min(38));
        if major > 7 {
            return Ok(()); // it asks again
        }
        // Asynchronous reads, large writes, listings with attributes (when
        // useful), requests of many pages.
        let flags = 1 | 1 << 5 | 1 << 13 | 1 << 14 | 1 << 22;
        out.u32(a.u32(8)?).u32(a.u32(12)? & flags);
        out.u16(16).u16(12).u32(MAX_IO as u32);
        out.u32(host::TIME_UNIT);
        out.u16((MAX_IO / PAGE) as u16).u16(0);
        out.0.resize(out.0.len() + 32, 0);
        log::info!("shared folders: the guest is connected (protocol 7.{minor})");
        Ok(())
    }

    // ---- names ----

    fn path(&self, node: u64) -> Result<&str> {
        let n = self.nodes.get(&node).ok_or(ESTALE)?;
        n.path.as_deref().ok_or(ENOENT)
    }

    fn child(&self, parent: u64, name: &str) -> Result<String> {
        let parent = self.path(parent)?;
        if parent.is_empty() {
            // The names of the folders come from the configuration.
            return match self.folders.iter().any(|f| f.name == name) {
                true => Ok(name.to_string()),
                false => Err(EACCES),
            };
        }
        if !valid_name(name) {
            return Err(EINVAL);
        }
        Ok(format!("{parent}/{name}"))
    }

    /// Where `path` is on the host, and whether the guest may write there.
    fn host(&self, path: &str) -> Result<(PathBuf, bool)> {
        let mut parts = path.split('/');
        let name = parts.next().unwrap_or("");
        let folder = self.folders.iter().find(|f| f.name == name);
        let folder = folder.ok_or(ENOENT)?;
        let mut host = folder.path.clone();
        let mut parts = parts.peekable();
        while let Some(p) = parts.next() {
            host.push(p);
            // A link in the middle would lead elsewhere.
            if parts.peek().is_some() && !std::fs::symlink_metadata(&host).map_err(errno)?.is_dir()
            {
                return Err(ENOTDIR);
            }
        }
        Ok((host, !folder.read_only))
    }

    /// For something to create, change or delete: never a folder itself.
    fn writable(&self, path: &str) -> Result<PathBuf> {
        match self.host(path)? {
            (host, true) if path.contains('/') => Ok(host),
            _ => Err(EACCES),
        }
    }

    fn attr(&self, path: &str) -> Result<Attr> {
        if path.is_empty() {
            return Ok(Attr::root());
        }
        let (host, writable) = self.host(path)?;
        let m = if path.contains('/') {
            std::fs::symlink_metadata(host)
        } else {
            std::fs::metadata(host)
        };
        Ok(Attr::new(&m.map_err(errno)?, writable))
    }

    fn attr_of(&self, node: u64, handle: Option<u64>) -> Result<Attr> {
        // Also after the file was deleted.
        if let Some(Handle {
            open: Open::File { file, write },
            ..
        }) = handle.and_then(|h| self.handles.get(&h))
        {
            let writable = match self.path(node) {
                Ok(p) => self.host(p).is_ok_and(|h| h.1),
                Err(_) => *write,
            };
            return Ok(Attr::new(&file.metadata().map_err(errno)?, writable));
        }
        self.attr(self.path(node)?)
    }

    /// The number of `path`, counted once more.
    fn remember(&mut self, path: &str) -> u64 {
        if let Some(&id) = self.ids.get(path) {
            let n = self.nodes.get_mut(&id).unwrap();
            n.lookups = n.lookups.saturating_add(1);
            return id;
        }
        let id = self.next_node;
        self.next_node += 1;
        self.ids.insert(path.to_string(), id);
        self.nodes.insert(
            id,
            Node {
                path: Some(path.to_string()),
                lookups: 1,
            },
        );
        id
    }

    fn forget(&mut self, node: u64, count: u64) {
        let Some(n) = self.nodes.get_mut(&node).filter(|_| node != ROOT) else {
            return;
        };
        n.lookups = n.lookups.saturating_sub(count);
        if n.lookups == 0
            && let Some(path) = self.nodes.remove(&node).unwrap().path
        {
            self.ids.remove(&path);
        }
    }

    /// `path` was deleted, with what the guest knew inside it.
    fn gone(&mut self, path: &str) {
        for old in self.below(path) {
            if let Some(n) = self.ids.remove(&old).and_then(|id| self.nodes.get_mut(&id)) {
                n.path = None;
            }
        }
    }

    fn below(&self, path: &str) -> Vec<String> {
        let inside = |p: &&String| {
            p.strip_prefix(path)
                .is_some_and(|r| r.is_empty() || r.starts_with('/'))
        };
        self.ids.keys().filter(inside).cloned().collect()
    }

    fn rename<'a>(
        &mut self,
        from: u64,
        to: u64,
        flags: u32,
        mut names: impl Iterator<Item = &'a str>,
    ) -> Result<()> {
        let mut name = || names.next().ok_or(EINVAL);
        let old = self.child(from, name()?)?;
        let new = self.child(to, name()?)?;
        let (old_host, new_host) = (self.writable(&old)?, self.writable(&new)?);
        let keep = match flags {
            0 => false,
            1 => true,
            _ => return Err(EINVAL), // exchange, whiteout
        };
        if old == new {
            return Ok(());
        }
        // Only the case may change.
        let same = cfg!(windows) && old.to_lowercase() == new.to_lowercase();
        let there = std::fs::symlink_metadata(&new_host).ok();
        if keep && !same && there.is_some() {
            return Err(EEXIST);
        }
        let is_dir = std::fs::symlink_metadata(&old_host)
            .map_err(errno)?
            .is_dir();
        if let Some(there) = there.filter(|_| !same) {
            match (is_dir, there.is_dir()) {
                (true, false) => return Err(ENOTDIR),
                (false, true) => return Err(EISDIR),
                // An empty one gives way, as on Unix.
                (true, true) => std::fs::remove_dir(&new_host).map_err(errno)?,
                _ => {}
            }
        }
        match host::rename(&old_host, &new_host) {
            // The folders may be on different disks.
            Err(e) if e.kind() == ErrorKind::CrossesDevices && !is_dir => {
                std::fs::copy(&old_host, &new_host)
                    .and_then(|_| host::unlink(&old_host))
                    .map_err(errno)?;
            }
            r => r.map_err(errno)?,
        }
        self.gone(&new);
        for path in self.below(&old) {
            let id = self.ids.remove(&path).unwrap();
            let moved = format!("{new}{}", &path[old.len()..]);
            if let Some(n) = self.nodes.get_mut(&id) {
                n.path = Some(moved.clone());
            }
            self.ids.insert(moved, id);
        }
        Ok(())
    }

    // ---- files ----

    fn open(&self, path: &str, write: bool) -> Result<File> {
        if !path.contains('/') {
            return Err(EISDIR);
        }
        let (host, writable) = self.host(path)?;
        if write && !writable {
            return Err(EACCES);
        }
        let m = std::fs::symlink_metadata(&host).map_err(errno)?;
        if m.is_dir() {
            return Err(EISDIR);
        }
        // A pipe or a device could block, or worse.
        if !m.is_file() {
            return Err(EACCES);
        }
        let mut o = OpenOptions::new();
        // Reading too: the cache of the guest fills pages before it
        // changes them.
        host::no_follow(o.read(true).write(write), false)
            .open(host)
            .map_err(errno)
    }

    fn create(&mut self, path: &str, flags: u32, mode: u32, out: &mut Out) -> Result<()> {
        let host = self.writable(path)?;
        let mut o = OpenOptions::new();
        host::no_follow(o.read(true).write(true), false);
        let file = match o.clone().create_new(true).open(&host) {
            Ok(f) => {
                host::set_mode(&host, mode).ok();
                f
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists && flags & O_EXCL == 0 => {
                let f = self.open(path, true)?;
                if flags & O_TRUNC != 0 {
                    f.set_len(0).map_err(errno)?;
                }
                f
            }
            Err(e) => return Err(errno(e)),
        };
        let attr = self.attr(path)?;
        let node = self.entry(path, &attr, out);
        let open = Open::File { file, write: true };
        self.opened(Handle { node, open }, out)
    }

    fn file(&self, handle: u64) -> Result<(&File, bool)> {
        match &self.handles.get(&handle).ok_or(EBADF)?.open {
            Open::File { file, write } => Ok((file, *write)),
            Open::Dir { .. } => Err(EISDIR),
            Open::Lost => Err(ESTALE),
        }
    }

    fn opened(&mut self, h: Handle, out: &mut Out) -> Result<()> {
        if self.handles.len() >= MAX_HANDLES {
            return Err(ENFILE);
        }
        let id = self.next_handle;
        self.next_handle += 1;
        self.handles.insert(id, h);
        out.u64(id).u32(0).u32(0);
        Ok(())
    }

    fn set_attr(&mut self, node: u64, a: &Args, out: &mut Out) -> Result<()> {
        let valid = a.u32(0)?;
        // Through a file open for writing, if there is one: closing it
        // would set the times again.
        let open = self.handles.values().find_map(|h| match &h.open {
            Open::File { file, write: true } if h.node == node => Some(file),
            _ => None,
        });
        let path = self.path(node).ok();
        let host = path.map(|p| self.writable(p));
        if path.is_some_and(|p| !p.contains('/')) {
            // The folders themselves stay as they are.
            let attr = self.attr(path.unwrap())?;
            self.attr_out(node, &attr, out);
            return Ok(());
        }
        if open.is_none() || host.is_some() {
            host.clone().ok_or(ENOENT)??;
        }
        if valid & SET_SIZE != 0 {
            let size = a.u64(16)?;
            match open {
                Some(f) => f.set_len(size).map_err(errno)?,
                None => self
                    .open(path.ok_or(ENOENT)?, true)?
                    .set_len(size)
                    .map_err(errno)?,
            }
        }
        // Owners are of the guest only.
        let time = |set: u32, now: u32, secs: usize, nanos: usize| -> Result<Option<SystemTime>> {
            if valid & now != 0 {
                return Ok(Some(SystemTime::now()));
            }
            if valid & set == 0 {
                return Ok(None);
            }
            let d = Duration::new(a.u64(secs)?, a.u32(nanos)?.min(999_999_999));
            UNIX_EPOCH.checked_add(d).map(Some).ok_or(EINVAL)
        };
        let accessed = time(SET_ATIME, SET_ATIME_NOW, 32, 56)?;
        let modified = time(SET_MTIME, SET_MTIME_NOW, 40, 60)?;
        if accessed.is_some() || modified.is_some() {
            let mut t = std::fs::FileTimes::new();
            if let Some(v) = accessed {
                t = t.set_accessed(v);
            }
            if let Some(v) = modified {
                t = t.set_modified(v);
            }
            match (open, &host) {
                (Some(f), _) => f.set_times(t),
                (None, Some(Ok(host))) => {
                    let m = std::fs::symlink_metadata(host).map_err(errno)?;
                    if !m.is_file() && !m.is_dir() {
                        return Err(EPERM);
                    }
                    host::no_follow(&mut OpenOptions::new(), true)
                        .open(host)
                        .and_then(|f| f.set_times(t))
                }
                _ => return Err(ENOENT),
            }
            .map_err(errno)?;
        }
        if let (true, Some(Ok(host))) = (valid & SET_MODE != 0, &host) {
            let m = std::fs::symlink_metadata(host).map_err(errno)?;
            if m.is_file() {
                host::set_mode(host, a.u32(68)?).map_err(errno)?;
            }
        }
        let handle = (valid & (1 << 6) != 0).then(|| a.u64(8)).transpose()?;
        let attr = self.attr_of(node, handle)?;
        self.attr_out(node, &attr, out);
        Ok(())
    }

    // ---- answers ----

    fn put_attr(&self, path: &str, attr: &Attr, out: &mut Out) {
        // A number that stays the same: FNV-1a of the path.
        let ino = path.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
            (h ^ b as u64).wrapping_mul(0x100_0000_01b3)
        });
        out.u64(ino | 1).u64(attr.size).u64(attr.size.div_ceil(512));
        for t in attr.times {
            out.u64(t.as_secs());
        }
        for t in attr.times {
            out.u32(t.subsec_nanos());
        }
        out.u32(attr.mode)
            .u32(1)
            .u32(self.owner.0)
            .u32(self.owner.1);
        out.u32(0).u32(PAGE as u32).u32(0);
    }

    fn attr_out(&self, node: u64, attr: &Attr, out: &mut Out) {
        out.u64(VALID).u32(0).u32(0);
        self.put_attr(self.path(node).unwrap_or(""), attr, out);
    }

    /// Tells about a file by name; the guest now knows it.
    fn entry(&mut self, path: &str, attr: &Attr, out: &mut Out) -> u64 {
        let id = self.remember(path);
        self.put_entry(id, path, attr, out);
        id
    }

    fn put_entry(&self, id: u64, path: &str, attr: &Attr, out: &mut Out) {
        out.u64(id).u64(0).u64(VALID).u64(VALID).u32(0).u32(0);
        self.put_attr(path, attr, out);
    }

    fn list(&self, node: u64) -> Result<Vec<Entry>> {
        let path = self.path(node)?;
        let here = self.attr(path)?;
        let mut list: Vec<_> = [".", ".."]
            .map(|name| Entry {
                name: name.into(),
                attr: here.clone(),
            })
            .into();
        if path.is_empty() {
            for f in &self.folders {
                // One that is missing on the host is left out.
                if let Ok(attr) = self.attr(&f.name) {
                    let name = f.name.clone();
                    list.push(Entry { name, attr });
                }
            }
            return Ok(list);
        }
        let (host, writable) = self.host(path)?;
        for e in std::fs::read_dir(host).map_err(errno)? {
            let e = e.map_err(errno)?;
            let Some(name) = e.file_name().to_str().map(str::to_string) else {
                continue;
            };
            // It may be gone in the meantime.
            if let (true, Ok(m)) = (valid_name(&name), e.metadata()) {
                let attr = Attr::new(&m, writable);
                list.push(Entry { name, attr });
            }
        }
        Ok(list)
    }

    fn read_dir(
        &mut self,
        node: u64,
        code: u32,
        a: &Args,
        room: usize,
        out: &mut Out,
    ) -> Result<()> {
        let handle = a.u64(0)?;
        let offset = a.u64(8)? as usize;
        let room = room.min(a.u32(16)? as usize) + out.0.len();
        let plus = code == op::READDIRPLUS;
        let list = match self.handles.get_mut(&handle) {
            Some(Handle {
                node: n,
                open: Open::Dir { list },
            }) if *n == node => list.take(),
            Some(_) => return Err(EBADF),
            None => return Err(EBADF),
        };
        let list = match list {
            Some(l) if offset != 0 => l,
            _ => self.list(node)?,
        };
        let parent = self.path(node)?.to_string();
        for (i, e) in list.iter().enumerate().skip(offset) {
            let size = 24 + e.name.len().next_multiple_of(8) + if plus { 128 } else { 0 };
            if out.0.len() + size > room {
                break;
            }
            let real = i >= 2;
            let path = match (real, parent.is_empty()) {
                (false, _) => parent.clone(),
                (true, true) => e.name.clone(),
                (true, false) => format!("{parent}/{}", e.name),
            };
            let start = out.0.len();
            if plus {
                // "." and ".." are not counted as known.
                let id = if real { self.remember(&path) } else { 0 };
                self.put_entry(id, &path, &e.attr, out);
            }
            let mut attr = Out::default();
            self.put_attr(&path, &e.attr, &mut attr);
            out.0.extend_from_slice(&attr.0[0..8]); // its number
            out.u64(i as u64 + 1).u32(e.name.len() as u32);
            out.u32((e.attr.mode & S_IFMT) >> 12);
            out.0.extend_from_slice(e.name.as_bytes());
            out.0.resize(start + size, 0);
        }
        if let Some(Handle {
            open: Open::Dir { list: l },
            ..
        }) = self.handles.get_mut(&handle)
        {
            *l = Some(list);
        }
        Ok(())
    }

    // ---- saved states ----

    pub fn save(&self, w: &mut crate::state::StateWriter) {
        w.put(&(self.next_node, self.next_handle, self.owner));
        let nodes: Vec<_> = self
            .nodes
            .iter()
            .map(|(id, n)| (*id, n.path.clone(), n.lookups))
            .collect();
        w.put(&nodes);
        let handles: Vec<(u64, u64, u8)> = self
            .handles
            .iter()
            .map(|(id, h)| {
                let kind = match h.open {
                    Open::Dir { .. } => 0,
                    Open::File { write: false, .. } => 1,
                    Open::File { write: true, .. } => 2,
                    Open::Lost => 3,
                };
                (*id, h.node, kind)
            })
            .collect();
        w.put(&handles);
    }

    pub fn load(&mut self, r: &mut crate::state::StateReader) -> crate::Result<()> {
        self.reset();
        (self.next_node, self.next_handle, self.owner) = r.get()?;
        let nodes: Vec<(u64, Option<String>, u64)> = r.get()?;
        for (id, path, lookups) in nodes {
            if let Some(p) = &path {
                // As strict as with the guest: the file could be of others.
                let mut parts = p.split('/');
                parts.next();
                if !parts.all(valid_name) {
                    return Err(crate::VmmError::State("a wrong shared path".into()));
                }
                self.ids.insert(p.clone(), id);
            }
            self.nodes.insert(id, Node { path, lookups });
        }
        let handles: Vec<(u64, u64, u8)> = r.get()?;
        for (id, node, kind) in handles {
            let open = match kind {
                0 => Open::Dir { list: None },
                1 | 2 => {
                    let write = kind == 2;
                    match self.path(node).and_then(|p| self.open(p, write)) {
                        Ok(file) => Open::File { file, write },
                        Err(_) => Open::Lost,
                    }
                }
                _ => Open::Lost,
            };
            self.handles.insert(id, Handle { node, open });
        }
        Ok(())
    }
}

/// What the systems of the host do differently.
#[cfg(windows)]
mod host {
    use super::*;
    use std::os::windows::fs::{FileExt, OpenOptionsExt};
    use std::path::Path;

    pub const TIME_UNIT: u32 = 100;
    const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

    /// Not through a link; `times`: only to set the times, also of folders.
    pub fn no_follow(o: &mut OpenOptions, times: bool) -> &mut OpenOptions {
        o.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        if times {
            o.access_mode(FILE_WRITE_ATTRIBUTES)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS);
        }
        o
    }

    pub fn executable(_m: &Metadata) -> u32 {
        0o111
    }

    /// Windows guests show it as the time of creation.
    pub fn changed(m: &Metadata) -> Duration {
        m.created()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .unwrap_or_default()
    }

    /// Of the permissions Windows only has "read-only".
    pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
        let mut p = std::fs::symlink_metadata(path)?.permissions();
        let locked = mode & 0o200 == 0;
        if p.readonly() != locked {
            p.set_readonly(locked);
            std::fs::set_permissions(path, p)?;
        }
        Ok(())
    }

    /// On Unix the permissions of a file do not protect its name.
    fn unlocked(path: &Path, f: impl Fn() -> io::Result<()>) -> io::Result<()> {
        match f() {
            Err(e)
                if e.kind() == ErrorKind::PermissionDenied
                    && std::fs::symlink_metadata(path)
                        .is_ok_and(|m| m.is_file() && m.permissions().readonly()) =>
            {
                set_mode(path, 0o200)?;
                f()
            }
            r => r,
        }
    }

    pub fn unlink(path: &Path) -> io::Result<()> {
        // A link to a folder is deleted as a folder.
        let link = std::fs::symlink_metadata(path)?.is_symlink();
        if link && std::fs::remove_dir(path).is_ok() {
            return Ok(());
        }
        unlocked(path, || std::fs::remove_file(path))
    }

    pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
        unlocked(to, || std::fs::rename(from, to))
    }

    pub fn read_at(f: &File, buf: &mut [u8], at: u64) -> io::Result<usize> {
        let mut n = 0;
        while n < buf.len() {
            match f.seek_read(&mut buf[n..], at + n as u64)? {
                0 => break,
                m => n += m,
            }
        }
        Ok(n)
    }

    pub fn write_at(f: &File, mut data: &[u8], mut at: u64) -> io::Result<()> {
        while !data.is_empty() {
            let n = f.seek_write(data, at)?;
            if n == 0 {
                return Err(ErrorKind::WriteZero.into());
            }
            data = &data[n..];
            at += n as u64;
        }
        Ok(())
    }

    /// Size and free space of the disk.
    pub fn space(path: &Path) -> Option<(u64, u64)> {
        use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let path = windows::core::HSTRING::from(path.as_os_str());
        let (mut free, mut all) = (0, 0);
        // SAFETY: the pointers are valid for the call.
        unsafe { GetDiskFreeSpaceExW(&path, Some(&mut free), Some(&mut all), None) }.ok()?;
        Some((all, free))
    }
}

#[cfg(unix)]
mod host {
    use super::*;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::Path;

    pub const TIME_UNIT: u32 = 1;

    /// Not through a link; `times`: only to set the times, also of folders.
    pub fn no_follow(o: &mut OpenOptions, times: bool) -> &mut OpenOptions {
        if times {
            o.read(true);
        }
        o.custom_flags(libc::O_NOFOLLOW)
    }

    pub fn executable(m: &Metadata) -> u32 {
        if m.mode() & 0o100 != 0 { 0o111 } else { 0 }
    }

    pub fn changed(m: &Metadata) -> Duration {
        Duration::new(m.ctime().max(0) as u64, m.ctime_nsec().max(0) as u32)
    }

    /// The guest sees more permissions than there are, for its users:
    /// only what it changes is copied, and never opens a file to others.
    pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
        let old = std::fs::symlink_metadata(path)?.mode() & 0o777;
        let mut new = old | 0o200;
        if mode & 0o200 == 0 {
            new &= !0o222;
        }
        // Windows guests send no type, and know nothing of programs.
        if mode & S_IFMT != 0 {
            new &= !0o111;
            if mode & 0o111 != 0 {
                new |= (old & 0o444) >> 2;
            }
        }
        if new != old {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(new))?;
        }
        Ok(())
    }

    pub fn unlink(path: &Path) -> io::Result<()> {
        std::fs::remove_file(path)
    }

    pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }

    pub fn read_at(f: &File, buf: &mut [u8], at: u64) -> io::Result<usize> {
        let mut n = 0;
        while n < buf.len() {
            match f.read_at(&mut buf[n..], at + n as u64)? {
                0 => break,
                m => n += m,
            }
        }
        Ok(n)
    }

    pub fn write_at(f: &File, data: &[u8], at: u64) -> io::Result<()> {
        f.write_all_at(data, at)
    }

    /// Size and free space of the disk.
    #[allow(clippy::unnecessary_cast)] // the types differ between systems
    pub fn space(path: &Path) -> Option<(u64, u64)> {
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: zeroes are a valid statvfs, and the pointers are valid.
        let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(path.as_ptr(), &mut s) } != 0 {
            return None;
        }
        let block = s.f_frsize as u64;
        Some((s.f_blocks as u64 * block, s.f_bavail as u64 * block))
    }
}

#[cfg(test)]
mod tests;
