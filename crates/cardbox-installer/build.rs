use std::path::PathBuf;

fn main() {
    let config = slint_build::CompilerConfiguration::new().with_style("fluent-dark".into());
    slint_build::compile_with_config("ui/installer.slint", config).unwrap();

    embed_payload();

    #[cfg(windows)]
    {
        let var = |name: &str| std::env::var(name).unwrap_or_default();
        if var("CARGO_CFG_TARGET_ENV") == "msvc" && var("PROFILE") == "release" {
            windows_resource();
        }
    }
}

/// Generates `payload.rs`: the CardBox binaries, baked into the installer with
/// `include_bytes!`, so the shipped installer is a single self-contained file.
///
/// The binaries are taken from `CARDBOX_PAYLOAD_DIR` (default: the workspace
/// `target/release`). If one is missing there the crate still compiles, for
/// `check.sh`; but the packaging script names the folder, and then all of them
/// must be in it: an installer without them must never be shipped.
fn embed_payload() {
    // Embedding the ~130 MB of binaries is only wanted for the shipped (release)
    // installer; a debug or `check.sh` build keeps an empty payload and stays
    // fast, unless a payload folder is named explicitly.
    let explicit = std::env::var("CARDBOX_PAYLOAD_DIR").is_ok();
    let release = std::env::var("PROFILE").unwrap_or_default() == "release";
    if !release && !explicit {
        let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("payload.rs");
        std::fs::write(&out, "pub static PAYLOAD: &[(&str, &[u8])] = &[];\n")
            .expect("cannot write payload.rs");
        println!("cargo:rerun-if-env-changed=CARDBOX_PAYLOAD_DIR");
        return;
    }

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let exe = if target_os == "windows" { ".exe" } else { "" };
    let names = [
        format!("cardbox{exe}"),
        format!("cardbox-gui{exe}"),
        format!("cardbox-vm{exe}"),
    ];

    let dir = std::env::var("CARDBOX_PAYLOAD_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
            manifest.join("..").join("..").join("target").join("release")
        });

    let mut entries = String::from("pub static PAYLOAD: &[(&str, &[u8])] = &[\n");
    let mut found = 0;
    for name in &names {
        let path = dir.join(name);
        if path.is_file() {
            println!("cargo:rerun-if-changed={}", path.display());
            let p = path.to_string_lossy().replace('\\', "/");
            entries.push_str(&format!("    ({name:?}, include_bytes!({p:?})),\n"));
            found += 1;
        } else if explicit {
            panic!("the installer needs {}", path.display());
        } else {
            println!("cargo:warning=payload missing: {}", path.display());
        }
    }
    entries.push_str("];\n");
    if found == 0 {
        println!(
            "cargo:warning=cardbox-installer has an EMPTY payload; build the binaries first and \
             set CARDBOX_PAYLOAD_DIR, or use scripts/build-installer.*"
        );
    }

    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("payload.rs");
    std::fs::write(&out, entries).expect("cannot write payload.rs");
    println!("cargo:rerun-if-env-changed=CARDBOX_PAYLOAD_DIR");
}

/// Icon and version fields for the installer. A per-user install needs no
/// administrator rights, so the manifest asks only for `asInvoker`.
#[cfg(windows)]
fn windows_resource() {
    let mut res = winresource::WindowsResource::new();
    res.set_icon("../../assets/cardbox.ico");
    res.set("ProductName", "CardBox");
    res.set("FileDescription", "CardBox \u{2013} installazione");
    res.set("CompanyName", "CardBox");
    res.set("LegalCopyright", "CardBox \u{2013} licenza MIT o Apache-2.0");
    res.set("OriginalFilename", "CardBox-Setup.exe");
    res.set("InternalName", "CardBox-Setup");
    res.set_manifest(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
</assembly>"#,
    );
    res.compile().expect("cannot embed the Windows resource");
}
