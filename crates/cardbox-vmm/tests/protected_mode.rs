//! A 32-bit guest: the boot sector switches to protected mode, prints on
//! COM1 from 32-bit code, checks memory above 1 MiB and exits through the
//! debug port. Runs on the hardware backend, directly and through SeaBIOS.

use cardbox_core::disk::{DiskFormat, create_disk, open_disk};
use cardbox_core::{Accel, Firmware, VmConfig};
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

static HW_LOCK: Mutex<()> = Mutex::new(());

const MESSAGE: &[u8] = b"Protected mode OK\r\n";
const BASE: u32 = 0x7C00;

/// Hand-assembled boot sector (offsets are patched below).
fn boot_sector() -> Vec<u8> {
    let mut c: Vec<u8> = Vec::new();
    // --- 16-bit real mode ---
    c.extend([0xFA]); // cli
    c.extend([0x31, 0xC0]); // xor ax, ax
    c.extend([0x8E, 0xD8]); // mov ds, ax
    let lgdt_at = c.len() + 3;
    c.extend([0x0F, 0x01, 0x16, 0, 0]); // lgdt [gdtr]
    c.extend([0x0F, 0x20, 0xC0]); // mov eax, cr0
    c.extend([0x66, 0x83, 0xC8, 0x01]); // or eax, 1
    c.extend([0x0F, 0x22, 0xC0]); // mov cr0, eax
    let jmp_at = c.len() + 2;
    c.extend([0x66, 0xEA, 0, 0, 0, 0, 0x08, 0x00]); // jmp dword 0x08:pm32
    // --- 32-bit protected mode ---
    let pm32 = c.len();
    c.extend([0x66, 0xB8, 0x10, 0x00]); // mov ax, 0x10
    c.extend([0x8E, 0xD8, 0x8E, 0xC0, 0x8E, 0xD0]); // mov ds/es/ss, ax
    c.extend([0xBC, 0x00, 0x7C, 0x00, 0x00]); // mov esp, 0x7c00
    let msg_at = c.len() + 1;
    c.extend([0xBE, 0, 0, 0, 0]); // mov esi, msg
    c.extend([0x66, 0xBA, 0xF8, 0x03]); // mov dx, 0x3f8
    // print loop
    c.extend([0xAC]); // lodsb
    c.extend([0x84, 0xC0]); // test al, al
    c.extend([0x74, 0x03]); // jz +3
    c.extend([0xEE]); // out dx, al
    c.extend([0xEB, 0xF8]); // jmp lodsb
    // mov dword [0x200000], 0x12345678 ; mov eax, [0x200000] ; cmp
    c.extend([0xC7, 0x05, 0x00, 0x00, 0x20, 0x00, 0x78, 0x56, 0x34, 0x12]);
    c.extend([0xA1, 0x00, 0x00, 0x20, 0x00]);
    c.extend([0x3D, 0x78, 0x56, 0x34, 0x12]);
    c.extend([0x0F, 0x95, 0xC0]); // setne al  (0 = success)
    c.extend([0xE6, 0xF4]); // out 0xf4, al
    c.extend([0xF4]); // hlt
    // GDT: null, 4 GiB code, 4 GiB data.
    while c.len() % 8 != 0 {
        c.push(0);
    }
    let gdt = c.len();
    c.extend([0; 8]);
    c.extend([0xFF, 0xFF, 0x00, 0x00, 0x00, 0x9A, 0xCF, 0x00]);
    c.extend([0xFF, 0xFF, 0x00, 0x00, 0x00, 0x92, 0xCF, 0x00]);
    let gdtr = c.len();
    c.extend(23u16.to_le_bytes());
    c.extend((BASE + gdt as u32).to_le_bytes());
    let msg = c.len();
    c.extend(MESSAGE);
    c.push(0);

    let patch16 = |c: &mut Vec<u8>, at: usize, v: u32| {
        c[at..at + 2].copy_from_slice(&(v as u16).to_le_bytes())
    };
    let patch32 =
        |c: &mut Vec<u8>, at: usize, v: u32| c[at..at + 4].copy_from_slice(&v.to_le_bytes());
    patch16(&mut c, lgdt_at, BASE + gdtr as u32);
    patch32(&mut c, jmp_at, BASE + pm32 as u32);
    patch32(&mut c, msg_at, BASE + msg as u32);
    assert!(c.len() <= 510);
    c.resize(512, 0);
    c[510] = 0x55;
    c[511] = 0xAA;
    c
}

fn run(firmware: Firmware) {
    let _g = HW_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (name, status) = hardware_backend_status();
    if let Err(e) = status {
        eprintln!("skipping: {name} unavailable: {e}");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pm.img");
    create_disk(&path, 1 << 20, DiskFormat::Raw).unwrap();
    let mut disk = open_disk(&path, false).unwrap();
    disk.write_sectors(0, &boot_sector()).unwrap();
    let mut cfg = VmConfig::new("pm");
    cfg.memory_mb = 8;
    let out = Capture::default();
    let opts = MachineOptions::new(Box::new(out.clone()))
        .with_accel(Accel::Hw)
        .with_firmware(firmware);
    let mut m = Machine::new(&cfg, vec![(0, disk)], None, opts).unwrap();
    let stop = m.stop_handle();
    let watchdog = std::thread::spawn(move || {
        for _ in 0..200 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            if !stop.is_running() {
                return;
            }
        }
        stop.power_off();
    });
    let report = m.run().unwrap();
    let _ = watchdog.join();
    let text = String::from_utf8_lossy(&out.0.lock().unwrap()).into_owned();
    assert_eq!(report.reason, StopReason::GuestExit(0), "output: {text:?}");
    assert!(
        text.ends_with(std::str::from_utf8(MESSAGE).unwrap()),
        "output: {text:?}"
    );
    let regs = report.registers.unwrap();
    assert_eq!(regs.cs, 0x08, "stopped in the 32-bit code segment");
}

#[test]
fn protected_mode_direct_boot() {
    run(Firmware::Direct);
}

#[test]
fn protected_mode_through_bios() {
    run(Firmware::Bios);
}

/// OVMF finds its variable store and reaches the boot device selection.
#[test]
fn uefi_reaches_boot_selection() {
    uefi(Firmware::Uefi, false);
}

#[test]
fn uefi_32_bits() {
    uefi(Firmware::Uefi32, false);
}

#[test]
fn uefi_with_secure_boot_and_tpm() {
    uefi(Firmware::Uefi, true);
}

#[test]
fn uefi_32_bits_with_secure_boot_and_tpm() {
    uefi(Firmware::Uefi32, true);
}

fn uefi(firmware: Firmware, secure: bool) {
    let _g = HW_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (name, status) = hardware_backend_status();
    if let Err(e) = status {
        eprintln!("skipping: {name} unavailable: {e}");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let nvram = dir.path().join("nvram.fd");
    let mut cfg = VmConfig::new("uefi");
    cfg.memory_mb = 128;
    cfg.firmware = firmware;
    cfg.secure_boot = secure;
    cfg.tpm = secure;
    cfg.network.clear();
    let log = Capture::default();
    let mut opts = MachineOptions::new(Box::new(std::io::sink()))
        .with_accel(Accel::Hw)
        .with_nvram(nvram.clone());
    opts.firmware_log = Some(Box::new(log.clone()));
    let mut m = Machine::new(&cfg, Vec::new(), None, opts).unwrap();
    let stop = m.stop_handle();
    let text = move || String::from_utf8_lossy(&log.0.lock().unwrap()).into_owned();
    let seen = text.clone();
    let watchdog = std::thread::spawn(move || {
        // Up to 2 minutes: nested virtualization (a Linux VM on a Mac) is slow.
        for _ in 0..2400 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            if seen().contains("[Bds]") {
                break;
            }
        }
        stop.power_off();
    });
    let report = m.run().unwrap();
    let _ = watchdog.join();
    assert_eq!(report.reason, StopReason::PoweredOff);
    let text = text();
    let tail = &text[text.len().saturating_sub(500)..];
    assert!(text.contains("[Bds]"), "firmware log ends with: {tail}");
    assert!(
        text.contains("QemuFlashDetected => Yes"),
        "variables in RAM"
    );
    if secure {
        assert!(text.contains("Tcg2Dxe"), "the firmware sees the TPM");
    }
    assert_ne!(
        std::fs::read(nvram).unwrap(),
        cardbox_vmm::firmware::OVMF_VARS,
        "the firmware stored its variables"
    );
}
