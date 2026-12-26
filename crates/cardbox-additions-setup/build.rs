fn main() {
    // The same look on every system.
    let config = slint_build::CompilerConfiguration::new().with_style("fluent-dark".into());
    slint_build::compile_with_config("ui/setup.slint", config).unwrap();
    // Only the shipped (release) Windows build: in debug the admin manifest
    // would make the tests ask for elevation, and the icon/metadata are not
    // needed there.
    #[cfg(windows)]
    {
        let var = |name: &str| std::env::var(name).unwrap_or_default();
        if var("CARGO_CFG_TARGET_ENV") == "msvc" && var("PROFILE") == "release" {
            windows_resource();
        }
    }
}

/// Icon, version fields and the "run as administrator" manifest. Without
/// them an unsigned installer looks anonymous and some antivirus programs
/// flag it; these do not make it trusted (only a signature would), but they
/// make it describe itself honestly.
#[cfg(windows)]
fn windows_resource() {
    let mut res = winresource::WindowsResource::new();
    res.set_icon("setup.ico");
    res.set("ProductName", "CardBox Guest Additions");
    res.set(
        "FileDescription",
        "CardBox Guest Additions \u{2013} installazione",
    );
    res.set("CompanyName", "CardBox");
    res.set(
        "LegalCopyright",
        "CardBox \u{2013} licenza MIT o Apache-2.0",
    );
    res.set("OriginalFilename", "Setup.exe");
    res.set("InternalName", "Setup");
    // The drivers and the services need administrator rights.
    res.set_manifest(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="requireAdministrator" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
</assembly>"#,
    );
    res.compile().expect("cannot embed the Windows resource");
}
