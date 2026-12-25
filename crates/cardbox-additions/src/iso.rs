//! Writes ISO 9660 images with the Joliet extension: one tree of folders
//! with short names for the standard, and one with the real names (up to
//! 64 characters), which every system of today reads.

use std::collections::BTreeMap;

const SECTOR: usize = 2048;
/// Every date in the image, so that equal contents make equal images.
const DATE: [u8; 7] = [126, 1, 1, 0, 0, 0, 0];

/// A folder: names, with what they are.
#[derive(Default)]
struct Dir {
    dirs: BTreeMap<String, Dir>,
    /// Index in the list of files.
    files: BTreeMap<String, usize>,
}

/// A folder of the flat list: folders of the same depth come together, as
/// the path table wants.
struct Flat<'a> {
    name: &'a str,
    parent: usize,
    dir: &'a Dir,
    /// Index of the first subfolder; the others follow.
    first_child: usize,
}

fn flatten(root: &Dir) -> Vec<Flat<'_>> {
    let mut all = vec![Flat {
        name: "",
        parent: 0,
        dir: root,
        first_child: 0,
    }];
    let mut i = 0;
    while i < all.len() {
        all[i].first_child = all.len();
        let dir = all[i].dir;
        for (name, dir) in &dir.dirs {
            all.push(Flat {
                name,
                parent: i,
                dir,
                first_child: 0,
            });
        }
        i += 1;
    }
    all
}

fn both16(v: u16) -> [u8; 4] {
    let (l, b) = (v.to_le_bytes(), v.to_be_bytes());
    [l[0], l[1], b[0], b[1]]
}

fn both32(v: u32) -> [u8; 8] {
    let mut b = [0; 8];
    b[..4].copy_from_slice(&v.to_le_bytes());
    b[4..].copy_from_slice(&v.to_be_bytes());
    b
}

/// A directory record.
fn record(name: &[u8], sector: u32, size: u32, folder: bool) -> Vec<u8> {
    let len = (33 + name.len()).next_multiple_of(2);
    let mut r = vec![len as u8, 0];
    r.extend(both32(sector));
    r.extend(both32(size));
    r.extend(DATE);
    r.extend([if folder { 2 } else { 0 }, 0, 0]);
    r.extend(both16(1));
    r.push(name.len() as u8);
    r.extend(name);
    r.resize(len, 0);
    r
}

/// The names of a tree, as written in the image.
struct Names {
    joliet: bool,
}

impl Names {
    /// `n` is the place among the entries: it keeps short names apart.
    fn encode(&self, name: &str, n: usize, folder: bool) -> Vec<u8> {
        if self.joliet {
            let name = if folder {
                name.to_string()
            } else {
                format!("{name};1")
            };
            return name.encode_utf16().flat_map(u16::to_be_bytes).collect();
        }
        let clean = |s: &str, max: usize| -> String {
            s.chars()
                .filter(char::is_ascii_alphanumeric)
                .take(max)
                .collect::<String>()
                .to_ascii_uppercase()
        };
        let (stem, extension) = match name.rsplit_once('.') {
            Some((s, e)) if !folder => (s, e),
            _ => (name, ""),
        };
        let stem = format!("{:0>2}{}", n, clean(stem, 6));
        if folder {
            stem.into_bytes()
        } else {
            format!("{stem}.{};1", clean(extension, 3)).into_bytes()
        }
    }
}

/// The records of a folder, in whole sectors: none crosses from one sector
/// to the next. `place` gives sector and size of a folder and of a file.
fn folder(
    dirs: &[Flat],
    i: usize,
    names: &Names,
    dir_place: &dyn Fn(usize) -> (u32, u32),
    file_place: &dyn Fn(usize) -> (u32, u32),
) -> Vec<u8> {
    let d = &dirs[i];
    let mut entries = Vec::new();
    for (n, name) in d.dir.dirs.keys().enumerate() {
        let (at, size) = dir_place(d.first_child + n);
        entries.push((names.encode(name, n, true), at, size, true));
    }
    for (n, (name, &file)) in d.dir.files.iter().enumerate() {
        let (at, size) = file_place(file);
        let n = d.dir.dirs.len() + n;
        entries.push((names.encode(name, n, false), at, size, false));
    }
    entries.sort();
    let (at, size) = dir_place(i);
    let (up, up_size) = dir_place(d.parent);
    let mut out = record(&[0], at, size, true);
    out.extend(record(&[1], up, up_size, true));
    for (name, at, size, folder) in entries {
        let r = record(&name, at, size, folder);
        if out.len() % SECTOR + r.len() > SECTOR {
            out.resize(out.len().next_multiple_of(SECTOR), 0);
        }
        out.extend(r);
    }
    out.resize(out.len().next_multiple_of(SECTOR), 0);
    out
}

fn path_table(dirs: &[Flat], names: &Names, place: &dyn Fn(usize) -> u32, big: bool) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, d) in dirs.iter().enumerate() {
        let name = if i == 0 {
            vec![0]
        } else {
            names.encode(d.name, i - dirs[d.parent].first_child, true)
        };
        let (at, parent) = (place(i), d.parent as u16 + 1);
        out.extend([name.len() as u8, 0]);
        if big {
            out.extend(at.to_be_bytes());
            out.extend(parent.to_be_bytes());
        } else {
            out.extend(at.to_le_bytes());
            out.extend(parent.to_le_bytes());
        }
        out.extend(&name);
        if name.len() % 2 == 1 {
            out.push(0);
        }
    }
    out
}

/// One of the two trees, with its place in the image.
struct Tree {
    names: Names,
    /// Sector and size of each folder.
    places: Vec<(u32, u32)>,
    /// Sectors of the two path tables (little and big endian), and size.
    tables: [u32; 2],
    table_size: u32,
}

fn descriptor(label: &str, tree: &Tree, sectors: u32) -> Vec<u8> {
    let joliet = tree.names.joliet;
    let text = |s: &str, len: usize| -> Vec<u8> {
        let mut b: Vec<u8> = if joliet {
            let blanks = std::iter::repeat(' ');
            let padded = s.chars().chain(blanks).take(len / 2);
            padded.flat_map(|c| (c as u16).to_be_bytes()).collect()
        } else {
            let mut b = s.as_bytes().to_vec();
            b.resize(len, b' ');
            b
        };
        b.resize(len, 0);
        b
    };
    let mut d = vec![if joliet { 2 } else { 1 }];
    d.extend(b"CD001\x01\0");
    d.extend(text("", 32));
    d.extend(text(label, 32));
    d.extend([0; 8]);
    d.extend(both32(sectors));
    let mut escapes = [0; 32];
    if joliet {
        escapes[..3].copy_from_slice(b"%/E"); // UCS-2 level 3
    }
    d.extend(escapes);
    d.extend(both16(1));
    d.extend(both16(1));
    d.extend(both16(SECTOR as u16));
    d.extend(both32(tree.table_size));
    d.extend(tree.tables[0].to_le_bytes());
    d.extend([0; 4]);
    d.extend(tree.tables[1].to_be_bytes());
    d.extend([0; 4]);
    d.extend(record(&[0], tree.places[0].0, tree.places[0].1, true));
    d.extend(text("", 128)); // volume set
    d.extend(text("CARDBOX", 128)); // publisher
    d.extend(text("", 128)); // preparer
    d.extend(text("CARDBOX", 128)); // application
    d.extend(text("", 37));
    d.extend(text("", 37));
    d.extend(text("", 37));
    for _ in 0..2 {
        d.extend(b"2026010100000000\0");
    }
    for _ in 0..2 {
        d.extend(b"0000000000000000\0");
    }
    d.push(1);
    d.resize(SECTOR, 0);
    d
}

/// Builds an image with `files`: (path with `/`, contents).
pub fn build(label: &str, files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut root = Dir::default();
    for (i, (path, _)) in files.iter().enumerate() {
        let (folders, name) = path.rsplit_once('/').unwrap_or(("", path));
        let mut d = &mut root;
        for f in folders.split('/').filter(|f| !f.is_empty()) {
            d = d.dirs.entry(f.to_string()).or_default();
        }
        d.files.insert(name.to_string(), i);
    }
    let dirs = flatten(&root);

    // Places: descriptors, then for each tree the path tables and the
    // folders, then the files, once for both.
    let sectors = |bytes: usize| bytes.div_ceil(SECTOR) as u32;
    let mut next = 19;
    let mut trees = Vec::new();
    for joliet in [false, true] {
        let names = Names { joliet };
        let table_size = path_table(&dirs, &names, &|_| 0, false).len();
        let tables = [next, next + sectors(table_size)];
        next += 2 * sectors(table_size);
        let mut places = Vec::new();
        for i in 0..dirs.len() {
            let size = folder(&dirs, i, &names, &|_| (0, 0), &|_| (0, 0)).len();
            places.push((next, size as u32));
            next += sectors(size);
        }
        trees.push(Tree {
            names,
            places,
            tables,
            table_size: table_size as u32,
        });
    }
    let mut file_places = Vec::new();
    for (_, data) in files {
        file_places.push((next, data.len() as u32));
        next += sectors(data.len());
    }

    let mut out = vec![0; 16 * SECTOR];
    for t in &trees {
        out.extend(descriptor(label, t, next));
    }
    out.extend(b"\xFFCD001\x01");
    let mut put = |at: u32, data: &[u8]| {
        debug_assert!(out.len() <= at as usize * SECTOR);
        out.resize(at as usize * SECTOR, 0);
        out.extend(data);
    };
    for t in &trees {
        for (big, &at) in t.tables.iter().enumerate() {
            let table = path_table(&dirs, &t.names, &|i| t.places[i].0, big == 1);
            put(at, &table);
        }
        for i in 0..dirs.len() {
            let data = folder(&dirs, i, &t.names, &|i| t.places[i], &|f| file_places[f]);
            put(t.places[i].0, &data);
        }
    }
    for ((_, data), &(at, _)) in files.iter().zip(&file_places) {
        put(at, data);
    }
    out.resize(next as usize * SECTOR, 0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn le32(b: &[u8]) -> usize {
        u32::from_le_bytes(b[..4].try_into().unwrap()) as usize
    }

    /// Reads a tree back: path and contents of each file.
    fn read(
        image: &[u8],
        at: usize,
        size: usize,
        wide: bool,
        prefix: &str,
    ) -> Vec<(String, Vec<u8>)> {
        let mut found = Vec::new();
        for sector in image[at * SECTOR..at * SECTOR + size].chunks(SECTOR) {
            let mut r = sector;
            while r.len() > 33 && r[0] != 0 {
                let name = &r[33..33 + r[32] as usize];
                let (at, size) = (le32(&r[2..]), le32(&r[10..]));
                if name != [0] && name != [1] {
                    let name = if wide {
                        let units: Vec<u16> = name
                            .chunks(2)
                            .map(|c| u16::from_be_bytes([c[0], c[1]]))
                            .collect();
                        String::from_utf16(&units).unwrap()
                    } else {
                        String::from_utf8(name.to_vec()).unwrap()
                    };
                    let path = format!("{prefix}{name}");
                    if r[25] & 2 != 0 {
                        found.extend(read(image, at, size, wide, &format!("{path}/")));
                    } else {
                        let data = image[at * SECTOR..at * SECTOR + size].to_vec();
                        found.push((path.trim_end_matches(";1").to_string(), data));
                    }
                }
                r = &r[r[0] as usize..];
            }
        }
        found
    }

    #[test]
    fn both_trees_read_back() {
        let long: Vec<String> = (0..90)
            .map(|i| format!("cartella/un nome piuttosto lungo {i:02} è qui.txt"))
            .collect();
        let big = vec![7u8; 5000];
        let mut files: Vec<(&str, &[u8])> = vec![
            ("Leggimi.txt", b"ciao"),
            ("a/b/c/profondo.bin", &big),
            ("a/vuoto", b""),
        ];
        files.extend(long.iter().map(|n| (n.as_str(), n.as_bytes())));
        let image = build("PROVA", &files);
        assert_eq!(image, build("PROVA", &files));
        assert_eq!(image.len() % SECTOR, 0);
        for (sector, wide) in [(16, false), (17, true)] {
            let d = &image[sector * SECTOR..][..SECTOR];
            assert_eq!(&d[1..6], b"CD001");
            assert_eq!(le32(&d[80..]) * SECTOR, image.len());
            let root = &d[156..];
            let mut got = read(&image, le32(&root[2..]), le32(&root[10..]), wide, "");
            assert_eq!(got.len(), files.len());
            if wide {
                got.sort();
                let mut want: Vec<(String, Vec<u8>)> = files
                    .iter()
                    .map(|(n, d)| (n.to_string(), d.to_vec()))
                    .collect();
                want.sort();
                assert_eq!(got, want);
            } else {
                let mut names: Vec<_> = got.iter().map(|g| &g.0).collect();
                names.sort();
                names.dedup();
                assert_eq!(names.len(), files.len(), "all different");
            }
        }
    }
}
