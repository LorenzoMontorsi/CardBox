//! Lists the files of `guest-additions/` for `include_bytes!`.

use std::fmt::Write;
use std::path::{Path, PathBuf};

fn walk(dir: &Path, files: &mut Vec<PathBuf>) {
    println!("cargo:rerun-if-changed={}", dir.display());
    for e in std::fs::read_dir(dir).expect("guest-additions is missing") {
        let path = e.unwrap().path();
        if path.is_dir() {
            walk(&path, files);
        } else if !matches!(
            path.file_name().unwrap().to_str(),
            Some(".gitattributes" | "README.md")
        ) {
            files.push(path);
        }
    }
}

fn main() {
    let here = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let root = here.join("../../guest-additions");
    let mut files = Vec::new();
    walk(&root, &mut files);
    files.sort();
    let mut code = String::from("pub static FILES: &[(&str, &[u8])] = &[\n");
    for f in &files {
        let name: Vec<_> = f
            .strip_prefix(&root)
            .unwrap()
            .iter()
            .map(|p| p.to_str().unwrap())
            .collect();
        let path = f.to_str().unwrap();
        writeln!(code, "({:?}, include_bytes!({path:?})),", name.join("/")).unwrap();
    }
    code.push_str("];\n");
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("files.rs"), code).unwrap();
}
