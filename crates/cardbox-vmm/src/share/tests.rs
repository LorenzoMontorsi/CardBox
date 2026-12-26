use super::*;

/// The guest side.
struct Guest {
    server: Server,
    dir: tempfile::TempDir,
}

/// The answer after the header, or the error.
type Answer = std::result::Result<Vec<u8>, i32>;

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn words(w: &[u32]) -> Vec<u8> {
    w.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn folders(dir: &std::path::Path) -> Vec<SharedFolder> {
    ["dati", "fissa"]
        .map(|name| SharedFolder {
            name: name.into(),
            path: dir.join(name),
            read_only: name == "fissa",
        })
        .into()
}

impl Guest {
    fn new() -> Guest {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("segreto"), "x").unwrap();
        for f in folders(dir.path()) {
            std::fs::create_dir(&f.path).unwrap();
            std::fs::write(f.path.join("ciao.txt"), "ciao").unwrap();
        }
        let server = Server::new(folders(dir.path()));
        let mut g = Guest { server, dir };
        let init = g.ask(op::INIT, 0, &words(&[7, 39, 0, !0])).unwrap();
        assert_eq!(init.len(), 64);
        assert_eq!((u32_at(&init, 0), u32_at(&init, 20)), (7, 1 << 20));
        g
    }

    fn ask(&mut self, code: u32, node: u64, body: &[u8]) -> Answer {
        let mut r = words(&[40 + body.len() as u32, code, 77, 0]);
        r.extend(node.to_le_bytes());
        r.extend(words(&[1000, 1000, 1, 0]));
        r.extend(body);
        let a = self.server.request(&r, 1 << 21).unwrap();
        assert_eq!((u32_at(&a, 0) as usize, u64_at(&a, 8)), (a.len(), 77));
        match u32_at(&a, 4) as i32 {
            0 => Ok(a[16..].to_vec()),
            e => Err(-e),
        }
    }

    fn named(&mut self, code: u32, node: u64, args: &[u32], names: &[&str]) -> Answer {
        let mut body = words(args);
        for n in names {
            body.extend(n.as_bytes());
            body.push(0);
        }
        self.ask(code, node, &body)
    }

    fn lookup(&mut self, node: u64, name: &str) -> std::result::Result<u64, i32> {
        self.named(op::LOOKUP, node, &[], &[name])
            .map(|a| u64_at(&a, 0))
    }

    fn find(&mut self, path: &str) -> u64 {
        path.split('/')
            .fold(ROOT, |n, name| self.lookup(n, name).unwrap())
    }

    fn open(&mut self, node: u64, flags: u32) -> std::result::Result<u64, i32> {
        self.ask(op::OPEN, node, &words(&[flags, 0]))
            .map(|a| u64_at(&a, 0))
    }

    fn io(h: u64, at: u64, size: u32) -> Vec<u8> {
        let mut b = h.to_le_bytes().to_vec();
        b.extend(at.to_le_bytes());
        b.extend(words(&[size, 0, 0, 0, 0, 0]));
        b
    }

    fn read(&mut self, h: u64, at: u64, size: u32) -> Answer {
        self.ask(op::READ, 0, &Self::io(h, at, size))
    }

    fn write(&mut self, h: u64, at: u64, data: &[u8]) -> Answer {
        let mut b = Self::io(h, at, data.len() as u32);
        b.extend(data);
        self.ask(op::WRITE, 0, &b)
    }

    /// Names of a folder, `size` bytes at a time.
    fn list(&mut self, node: u64, plus: bool, size: u32) -> Vec<String> {
        let a = self.ask(op::OPENDIR, node, &words(&[0, 0])).unwrap();
        let h = u64_at(&a, 0);
        let (mut names, mut offset) = (Vec::new(), 0);
        let code = if plus { op::READDIRPLUS } else { op::READDIR };
        loop {
            let a = self.ask(code, node, &Self::io(h, offset, size)).unwrap();
            assert!(a.len() <= size as usize);
            if a.is_empty() {
                break;
            }
            let mut at = 0;
            while at < a.len() {
                if plus {
                    at += 128;
                }
                offset = u64_at(&a, at + 8);
                let len = u32_at(&a, at + 16) as usize;
                names.push(String::from_utf8(a[at + 24..at + 24 + len].into()).unwrap());
                at += 24 + len.next_multiple_of(8);
            }
        }
        names[2..].sort();
        names
    }
}

#[test]
fn files_and_folders() {
    let mut g = Guest::new();
    let host = g.dir.path().join("dati");
    assert_eq!(g.list(ROOT, true, 4096), [".", "..", "dati", "fissa"]);
    let dati = g.find("dati");

    // CREATE, write beyond the end, read back.
    let a = g
        .named(
            op::CREATE,
            dati,
            &[2 | O_EXCL, 0o100644, 0, 0],
            &["nuovo.bin"],
        )
        .unwrap();
    let (node, h) = (u64_at(&a, 0), u64_at(&a, 128));
    assert_eq!(g.write(h, 3, b"abc").unwrap()[0], 3);
    assert_eq!(g.read(h, 0, 100).unwrap(), b"\0\0\0abc");
    assert_eq!(std::fs::read(host.join("nuovo.bin")).unwrap(), b"\0\0\0abc");
    let again = g.named(
        op::CREATE,
        dati,
        &[2 | O_EXCL, 0o100644, 0, 0],
        &["nuovo.bin"],
    );
    assert_eq!(again, Err(EEXIST));

    // Size and times, through the open file.
    let mut set = words(&[SET_SIZE | SET_MTIME, 0, 0, 0]);
    set.extend(4u64.to_le_bytes());
    set.extend([0; 16]);
    set.extend(1_000_000_000u64.to_le_bytes());
    set.extend([0; 40]);
    let a = g.ask(op::SETATTR, node, &set).unwrap();
    assert_eq!(
        (u64_at(&a, 16 + 8), u64_at(&a, 16 + 32)),
        (4, 1_000_000_000)
    );
    assert_eq!(u32_at(&a, 16 + 68), 1000, "of the user who asks");
    g.ask(op::RELEASE, node, &Guest::io(h, 0, 0)).unwrap();
    let m = std::fs::metadata(host.join("nuovo.bin")).unwrap();
    assert_eq!(
        (m.len(), m.modified().unwrap()),
        (4, UNIX_EPOCH + Duration::from_secs(1_000_000_000))
    );

    // Folders; what moves keeps its number.
    let a = g.named(op::MKDIR, dati, &[0o755, 0], &["a"]).unwrap();
    let dir = u64_at(&a, 0);
    let to = |n: u64| vec![n as u32, (n >> 32) as u32];
    g.named(op::RENAME, dati, &to(dir), &["nuovo.bin", "b.bin"])
        .unwrap();
    g.named(op::RENAME, dati, &to(dati), &["a", "c"]).unwrap();
    assert_eq!(g.find("dati/c/b.bin"), node);
    let keep = [to(dati), vec![1, 0]].concat();
    let r = g.named(op::RENAME2, dati, &keep, &["ciao.txt", "c"]);
    assert_eq!(r, Err(EEXIST));
    assert_eq!(g.named(op::RMDIR, dati, &[], &["c"]), Err(39));
    assert_eq!(g.named(op::UNLINK, dati, &[], &["c"]), Err(EISDIR));

    // Deleted while open: still there for who has it.
    let h = g.open(node, 0).unwrap();
    assert_eq!(g.write(h, 0, b"x"), Err(EBADF));
    g.named(op::UNLINK, dir, &[], &["b.bin"]).unwrap();
    assert_eq!(g.lookup(dir, "b.bin"), Err(ENOENT));
    assert_eq!(g.read(h, 3, 10).unwrap(), b"a");
    let get = [words(&[1, 0]), h.to_le_bytes().to_vec()].concat();
    assert_eq!(u64_at(&g.ask(op::GETATTR, node, &get).unwrap(), 16 + 8), 4);
    g.named(op::RMDIR, dati, &[], &["c"]).unwrap();
    assert!(!host.join("c").exists());
    assert_eq!(g.ask(op::STATFS, ROOT, &[]).unwrap().len(), 80);
}

#[test]
fn long_listings() {
    let mut g = Guest::new();
    let mut want: Vec<String> = (0..300).map(|i| format!("file numero {i}")).collect();
    for n in &want {
        std::fs::write(g.dir.path().join("dati").join(n), "").unwrap();
    }
    want.push("ciao.txt".into());
    want.sort();
    let dati = g.find("dati");
    for plus in [false, true] {
        let names = g.list(dati, plus, 1000);
        assert_eq!(names[..2], [".", ".."]);
        assert_eq!(names[2..], want);
    }
    // Everything can be forgotten, but the root.
    let mut body = words(&[1, 0]);
    for (node, n) in [(dati, 100u64), (ROOT, 100)] {
        body.clear();
        body.extend(words(&[1, 0]));
        body.extend(node.to_le_bytes());
        body.extend(n.to_le_bytes());
        let mut r = words(&[0, op::BATCH_FORGET, 0, 0, 0, 0, 0, 0, 0, 0]);
        r.extend(&body);
        assert!(g.server.request(&r, 0).is_none());
    }
    assert_eq!(g.ask(op::GETATTR, dati, &[0; 16]), Err(ESTALE));
    assert_ne!(g.find("dati"), dati);
}

#[test]
fn nothing_outside_the_folders() {
    let mut g = Guest::new();
    let dati = g.find("dati");
    for name in ["..", "", "../segreto", "a/b", "segreto\0"] {
        let r = g.lookup(dati, name);
        assert_eq!(r, Err(ENOENT), "{name:?}");
        assert_eq!(g.lookup(ROOT, name), Err(ENOENT), "{name:?}");
    }
    for name in [
        "..\\segreto",
        "C:",
        "ciao.txt:s",
        "nul",
        "COM1.txt",
        "a.",
        "a ",
    ] {
        assert!(!valid_on_windows(name), "{name}");
        if cfg!(windows) {
            let r = g.named(op::CREATE, dati, &[2, 0o100644, 0, 0], &[name]);
            assert_eq!(r, Err(EINVAL), "{name}");
        }
    }
    assert_eq!(g.lookup(ROOT, "."), Ok(ROOT));
    assert_eq!(g.lookup(dati, "."), Ok(dati));
    assert!(valid_on_windows("console.txt") && valid_on_windows(".git"));
    // The folders themselves cannot be touched, nor their list.
    for (code, args) in [(op::MKDIR, 2), (op::RMDIR, 0), (op::UNLINK, 0)] {
        for name in ["dati", "altro"] {
            assert_eq!(g.named(code, ROOT, &vec![0; args], &[name]), Err(EACCES));
        }
    }
    assert_eq!(g.named(op::SYMLINK, dati, &[], &["l", "/"]), Err(EPERM));

    // A read-only folder.
    let fissa = g.find("fissa");
    let file = g.find("fissa/ciao.txt");
    assert_eq!(g.open(file, 1), Err(EACCES));
    let h = g.open(file, 0).unwrap();
    assert_eq!(g.read(h, 0, 9).unwrap(), b"ciao");
    assert_eq!(g.named(op::UNLINK, fissa, &[], &["ciao.txt"]), Err(EACCES));
    let create = g.named(op::CREATE, fissa, &[2, 0o100644, 0, 0], &["n"]);
    assert_eq!(create, Err(EACCES));
    let to = [dati as u32, 0];
    let r = g.named(op::RENAME, fissa, &to, &["ciao.txt", "rubato"]);
    assert_eq!(r, Err(EACCES));
    let mut set = vec![0; 88];
    set[0] = SET_SIZE as u8;
    assert_eq!(g.ask(op::SETATTR, file, &set), Err(EACCES));
    let a = g.ask(op::GETATTR, file, &[0; 16]).unwrap();
    assert_eq!(u32_at(&a, 16 + 60) & 0o222, 0);
}

#[cfg(unix)]
#[test]
fn links_and_permissions_of_the_host() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let mut g = Guest::new();
    let host = g.dir.path().join("dati");
    symlink(g.dir.path(), host.join("fuori")).unwrap();
    symlink("../segreto", host.join("file")).unwrap();
    let link = g.find("dati/fuori");
    assert_eq!(g.lookup(link, "segreto"), Err(ENOTDIR));
    let file = g.find("dati/file");
    assert_eq!(g.open(file, 0), Err(EACCES));
    assert_eq!(g.ask(op::READLINK, file, &[]).unwrap(), b"../segreto");

    // chmod +x adds no rights to write.
    let path = host.join("ciao.txt");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    let node = g.find("dati/ciao.txt");
    let mut set = vec![0; 88];
    set[0] = SET_MODE as u8;
    set[68..72].copy_from_slice(&0o100777u32.to_le_bytes());
    g.ask(op::SETATTR, node, &set).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o750);
}

#[test]
fn saved_and_resumed() {
    let mut g = Guest::new();
    let dati = g.find("dati");
    let node = g.find("dati/ciao.txt");
    let h = g.open(node, 2).unwrap();
    let lost = g
        .named(op::CREATE, dati, &[2, 0o100644, 0, 0], &["via"])
        .map(|a| u64_at(&a, 128))
        .unwrap();
    let mut w = crate::state::StateWriter::new();
    g.server.save(&mut w);
    g.server = Server::new(folders(g.dir.path()));
    std::fs::remove_file(g.dir.path().join("dati/via")).unwrap();
    let bytes = w.into_bytes();
    let mut r = crate::state::StateReader::new(&bytes);
    g.server.load(&mut r).unwrap();
    g.write(h, 4, b"!").unwrap();
    assert_eq!(g.read(h, 0, 9).unwrap(), b"ciao!");
    assert_eq!(g.read(lost, 0, 9), Err(ESTALE));
    assert_eq!(g.find("dati/ciao.txt"), node);
}
