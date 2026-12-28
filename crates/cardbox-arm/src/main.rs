//! `cardbox-arm`: ARM64 virtual machines, on Macs with Apple Silicon.
//!
//! A program of its own, so that the x86 front ends stay as they are.

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod boot;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod cli;
/// The same as in the x86 front end.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[path = "../../cardbox-gui/src/host_audio.rs"]
mod host_audio;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod terminal;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() -> std::process::ExitCode {
    env_logger::init();
    match cli::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn main() -> std::process::ExitCode {
    eprintln!("cardbox-arm: Apple Silicon only / solo Apple Silicon");
    std::process::ExitCode::FAILURE
}
