//! Boots the demo disk on every available backend.

use cardbox_core::disk::{DiskFormat, open_disk};
use cardbox_core::{Accel, VmConfig};
use cardbox_vmm::demo::{self, write_demo_disk};
use cardbox_vmm::{Machine, MachineOptions, StopReason, hardware_backend_status};
use std::io::Write;
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Hardware backends may allow only one VM per process (WHP does).
static HW_LOCK: Mutex<()> = Mutex::new(());

fn hw_available() -> bool {
    let (name, status) = hardware_backend_status();
    if let Err(e) = &status {
        eprintln!("skipping: {name} unavailable: {e}");
    }
    status.is_ok()
}

fn boot(accel: Accel) -> (String, &'static str) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("demo.cbd");
    write_demo_disk(&path, 1 << 20, DiskFormat::Cbd).unwrap();
    let mut cfg = VmConfig::new("demo");
    cfg.memory_mb = 2;
    let out = Capture::default();
    let opts = MachineOptions::new(Box::new(out.clone())).with_accel(accel);
    opts.serial_in.lock().unwrap().extend(b"hi\r\x1b");
    let disks = vec![(0, open_disk(&path, false).unwrap())];
    let mut m = Machine::new(&cfg, disks, None, opts).unwrap();
    let report = m.run().unwrap();
    assert_eq!(report.reason, StopReason::GuestExit(0));
    let text = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
    (text, report.backend)
}

fn expected() -> String {
    format!("{}{}hi\r\n{}", demo::BANNER, demo::SECTOR1_TEXT, demo::BYE)
}

#[test]
fn demo_boots_on_interpreter() {
    let (text, backend) = boot(Accel::Interp);
    assert_eq!(backend, "interpreter");
    assert_eq!(text, expected());
}

#[test]
fn demo_boots_on_hardware_backend_if_available() {
    if !hw_available() {
        return;
    }
    let _g = HW_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (text, backend) = boot(Accel::Hw);
    assert_ne!(backend, "interpreter");
    assert_eq!(text, expected());
}

fn power_off(accel: Accel) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("demo.img");
    write_demo_disk(&path, 1 << 20, DiskFormat::Raw).unwrap();
    let cfg = VmConfig::new("demo");
    // No input: the guest polls the UART forever until powered off.
    let opts = MachineOptions::new(Box::new(std::io::sink())).with_accel(accel);
    let mut m = Machine::new(
        &cfg,
        vec![(0, open_disk(&path, false).unwrap())],
        None,
        opts,
    )
    .unwrap();
    let stop = m.stop_handle();
    let t = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(200));
        stop.power_off();
    });
    let report = m.run().unwrap();
    t.join().unwrap();
    assert_eq!(report.reason, StopReason::PoweredOff);
    let expect_interp = accel == Accel::Interp;
    assert_eq!(report.backend == "interpreter", expect_interp);
}

#[test]
fn power_off_interpreter() {
    power_off(Accel::Interp);
}

#[test]
fn power_off_hardware() {
    if hw_available() {
        let _g = HW_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        power_off(Accel::Hw);
    }
}
