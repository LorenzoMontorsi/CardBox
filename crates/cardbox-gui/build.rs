use slint_build::{CompilerConfiguration, DefaultTranslationContext};

fn main() {
    let config = CompilerConfiguration::new()
        .with_bundled_translations("lang")
        .with_default_translation_context(DefaultTranslationContext::None);
    slint_build::compile_with_config("ui/app.slint", config).expect("Slint build failed");
    // Only the shipped (release) MSVC build carries the icon and metadata.
    #[cfg(windows)]
    {
        let var = |name: &str| std::env::var(name).unwrap_or_default();
        if var("CARGO_CFG_TARGET_ENV") == "msvc" && var("PROFILE") == "release" {
            windows_resource();
        }
    }
}

/// Icon and version fields for the GUI binaries (cardbox-gui.exe, the manager,
/// and cardbox-vm.exe, the machine window). They make the unsigned binaries
/// describe themselves honestly, which some antivirus heuristics expect.
#[cfg(windows)]
fn windows_resource() {
    let mut res = winresource::WindowsResource::new();
    res.set_icon("../../assets/cardbox.ico");
    res.set("ProductName", "CardBox");
    res.set("FileDescription", "CardBox \u{2013} macchina virtuale");
    res.set("CompanyName", "CardBox");
    res.set("LegalCopyright", "CardBox \u{2013} licenza MIT o Apache-2.0");
    res.compile().expect("cannot embed the Windows resource");
}
