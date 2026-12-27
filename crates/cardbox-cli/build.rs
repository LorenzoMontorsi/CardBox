fn main() {
    // Only the shipped (release) MSVC build carries the icon and metadata; a
    // debug build does not need them.
    #[cfg(windows)]
    {
        let var = |name: &str| std::env::var(name).unwrap_or_default();
        if var("CARGO_CFG_TARGET_ENV") == "msvc" && var("PROFILE") == "release" {
            windows_resource();
        }
    }
}

/// Icon and version fields for cardbox.exe. They do not make an unsigned
/// binary trusted (only a signature would), but they make it describe itself
/// honestly, which some antivirus heuristics expect.
#[cfg(windows)]
fn windows_resource() {
    let mut res = winresource::WindowsResource::new();
    res.set_icon("../../assets/cardbox.ico");
    res.set("ProductName", "CardBox");
    res.set("FileDescription", "CardBox \u{2013} riga di comando");
    res.set("CompanyName", "CardBox");
    res.set("LegalCopyright", "CardBox \u{2013} licenza MIT o Apache-2.0");
    res.set("OriginalFilename", "cardbox.exe");
    res.set("InternalName", "cardbox");
    res.compile().expect("cannot embed the Windows resource");
}
