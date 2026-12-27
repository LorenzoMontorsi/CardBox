//! macOS-specific machine layer.
//!
//! Rust has no class inheritance (there is no `MachineMacOS : Machine`).
//! The idiomatic equivalent is **composition plus `Deref`**: this type owns a
//! plain [`Machine`] and forwards every method and field through
//! `Deref`/`DerefMut`, so callers use a `MachineMacOS` exactly as they would a
//! `Machine` — it "extends" it without duplicating it.
//!
//! The whole module is compiled only on macOS (`#![cfg(target_os = "macos")]`
//! below), so Windows and Linux never see it and the shared `machine.rs` stays
//! byte-for-byte identical for them. Any behaviour that is specific to a VM
//! running on macOS, and that genuinely belongs at the *machine* level (as
//! opposed to the Hypervisor.framework backend in `backend/hvf.rs`, which is
//! the right home for CPUID and guest-memory mapping), is added here.

#![cfg(target_os = "macos")]

use std::ops::{Deref, DerefMut};

use crate::machine::Machine;

/// A [`Machine`] with macOS-specific adjustments layered on top.
///
/// Build the machine the usual way and wrap it with [`MachineMacOS::wrap`];
/// the result behaves like a `Machine` thanks to the `Deref` implementations
/// below, so `machine.run()`, `machine.display()` and everything else keep
/// working unchanged.
pub struct MachineMacOS {
    inner: Machine,
}

impl MachineMacOS {
    /// Wraps an already-built [`Machine`], applying macOS-specific tweaks.
    pub fn wrap(inner: Machine) -> Self {
        let mut machine = Self { inner };
        machine.apply_macos_tweaks();
        machine
    }

    /// The home for macOS-only, machine-level adjustments.
    ///
    /// It is currently a no-op: the macOS boot fixes live where they belong,
    /// in the Hypervisor.framework backend (`backend/hvf.rs`) — long-mode/EFER
    /// handling, CR-access emulation, XSETBV/WBINVD, the RDTSCP control and the
    /// CPUID filtering that keeps the guest from probing unemulated host
    /// hardware. When a future tweak is truly machine-level on macOS (for
    /// instance a second, fixed mapping of the video RAM for the VBE linear
    /// framebuffer), it goes here, leaving the shared `machine.rs` untouched.
    fn apply_macos_tweaks(&mut self) {}

    /// Unwraps back to the plain [`Machine`].
    pub fn into_inner(self) -> Machine {
        self.inner
    }
}

impl Deref for MachineMacOS {
    type Target = Machine;

    fn deref(&self) -> &Machine {
        &self.inner
    }
}

impl DerefMut for MachineMacOS {
    fn deref_mut(&mut self) -> &mut Machine {
        &mut self.inner
    }
}
