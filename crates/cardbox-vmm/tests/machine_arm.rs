//! The ARM machine with a tiny kernel of its own. See `hvf_arm.rs` for how to
//! run it with the entitlement it needs.
#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use cardbox_vmm::VmmError;
use cardbox_vmm::machine_arm::{ArmBoot, ArmConfig, ArmMachine, ArmStop};
use std::io::Write;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

// A Linux Image header, then: check the device tree, start
// the second processor, wait for the virtual
// timer through the GIC, echo one character from the serial interrupt, and
// power off (or reset, if the character is 'r', or go on with timer interrupts
// if it is 't').
std::arch::global_asm!(
    r#"
    .text
    .p2align 3
    .globl _cardbox_arm_kernel_start
_cardbox_arm_kernel_start:
    b 1f
    .long 0
    .quad 0                 // text offset
    .quad 0x10000           // size in memory
    .quad 0, 0, 0, 0
    .ascii "ARM\x64"
    .long 0
1:  mov x20, #0x09000000    // UART
    ldr w1, [x0]            // device tree magic, big endian
    movz w2, #0x0DD0
    movk w2, #0xEDFE, lsl #16
    mov w0, #'D'
    cmp w1, w2
    b.ne 9f
    strb w0, [x20]

    movz x0, #0x0003        // PSCI CPU_ON: processor 1 prints '2'
    movk x0, #0xC400, lsl #16
    mov x1, #1
    adr x2, 7f
    adr x3, 8f
    str xzr, [x3]
    hvc #0
    cbnz x0, 9f
6:  ldr x0, [x3]
    cbz x0, 6b

    mov x1, #0x08000000     // distributor: affinity routing, group 1
    mov w2, #0x12
    str w2, [x1]
    mov w2, #(1 << 1)       // SPI 1 (interrupt 33), the UART
    str w2, [x1, #0x84]     // GICD_IGROUPR1
    str w2, [x1, #0x104]    // GICD_ISENABLER1
    mov x3, #0x6100
    str xzr, [x1, #0x6108]  // GICD_IROUTER33: this processor

    mov x1, #0x10000000     // redistributor
    str wzr, [x1, #0x14]    // GICR_WAKER
2:  ldr w2, [x1, #0x14]
    tbnz w2, #2, 2b
    add x1, x1, #0x10000    // private interrupts
    mov w2, #(1 << 27)      // the virtual timer
    str w2, [x1, #0x80]     // GICR_IGROUPR0
    str w2, [x1, #0x100]    // GICR_ISENABLER0
    mov x2, #1
    msr S3_0_C12_C12_5, x2  // ICC_SRE_EL1
    isb
    mov x2, #0xFF
    msr S3_0_C4_C6_0, x2    // ICC_PMR_EL1
    mov x2, #1
    msr S3_0_C12_C12_7, x2  // ICC_IGRPEN1_EL1
    isb

    mov x2, #0x4000         // about 0.7 ms
    msr cntv_tval_el0, x2
    mov x2, #1
    msr cntv_ctl_el0, x2
    isb
3:  wfi
    mrs x4, S3_0_C12_C12_0  // ICC_IAR1_EL1
    cmp x4, #27
    b.ne 3b
    msr cntv_ctl_el0, xzr
    isb
    msr S3_0_C12_C12_1, x4  // ICC_EOIR1_EL1
    mov w0, #'T'
    strb w0, [x20]

    mov w2, #(1 << 4)       // receive interrupt
    str w2, [x20, #0x38]
4:  wfi
    mrs x4, S3_0_C12_C12_0
    cmp x4, #33
    b.ne 4b
    ldrb w5, [x20]
    msr S3_0_C12_C12_1, x4
    strb w5, [x20]
    cmp w5, #'t'
    b.eq 5f
    movz x0, #0x0008
    movk x0, #0x8400, lsl #16 // PSCI SYSTEM_OFF
    cmp w5, #'r'
    cinc x0, x0, eq         // SYSTEM_RESET
    hvc #0
9:  b 9b
5:  mov x2, #50             // 't': a timer interrupt every 2 us, for ever
    msr cntv_tval_el0, x2
    mov x2, #1
    msr cntv_ctl_el0, x2
    isb
    wfi
    mrs x4, S3_0_C12_C12_0
    msr cntv_ctl_el0, xzr
    isb
    msr S3_0_C12_C12_1, x4
    b 5b
7:  mov x20, #0x09000000    // x0 is the argument
    mov w1, #'2'
    strb w1, [x20]
    mov x1, #1
    str x1, [x0]
    movz x0, #0x0002        // PSCI CPU_OFF
    movk x0, #0x8400, lsl #16
    hvc #0
    b 9b
    .p2align 3
8:  .quad 0
    .globl _cardbox_arm_kernel_end
_cardbox_arm_kernel_end:
"#
);

// Firmware that programs a word of the variables, checks the status and the
// contents, prints the first letter that the firmware configuration has, and
// powers off.
std::arch::global_asm!(
    r#"
    .text
    .p2align 3
    .globl _cardbox_arm_firmware_start
_cardbox_arm_firmware_start:
    mov x20, #0x09000000
    mov x1, #0x04000000     // variables
    ldr w3, [x1, #0x100]    // plain memory: still erased
    cmn w3, #1
    b.ne 9f
    movz w2, #0x40          // program, in both chips
    movk w2, #0x40, lsl #16
    str w2, [x1, #0x100]
    movz w3, #0x5678
    movk w3, #0x1234, lsl #16
    str w3, [x1, #0x100]
    ldr w4, [x1]            // the status: ready
    movz w5, #0x80
    movk w5, #0x80, lsl #16
    cmp w4, w5
    b.ne 9f
    movz w2, #0xFF          // back to the contents
    movk w2, #0xFF, lsl #16
    str w2, [x1]
    ldr w4, [x1, #0x100]
    cmp w4, w3
    b.ne 9f
    mov w0, #'V'
    strb w0, [x20]
    mov x1, #0x09020000     // firmware configuration: "QEMU"
    strh wzr, [x1, #8]
    ldrb w0, [x1]
    strb w0, [x20]
    movz x0, #0x0008
    movk x0, #0x8400, lsl #16 // PSCI SYSTEM_OFF
    hvc #0
9:  mov w0, #'!'
    strb w0, [x20]
    movz x0, #0x0008
    movk x0, #0x8400, lsl #16
    hvc #0
    b 9b
    .globl _cardbox_arm_firmware_end
_cardbox_arm_firmware_end:
"#
);

macro_rules! code_between {
    ($start:ident, $end:ident) => {{
        unsafe extern "C" {
            static $start: u8;
            static $end: u8;
        }
        // SAFETY: both labels are in one of the blocks above.
        unsafe {
            let (start, end) = (&raw const $start, &raw const $end);
            std::slice::from_raw_parts(start, end.offset_from(start) as usize).to_vec()
        }
    }};
}

fn kernel() -> Vec<u8> {
    code_between!(cardbox_arm_kernel_start, cardbox_arm_kernel_end)
}

fn firmware() -> Vec<u8> {
    code_between!(cardbox_arm_firmware_start, cardbox_arm_firmware_end)
}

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

fn config(kernel: Vec<u8>) -> ArmConfig {
    ArmConfig {
        ram_mb: 16,
        cpus: 2,
        ..ArmConfig::new(ArmBoot::Linux {
            kernel,
            initrd: None,
            cmdline: String::new(),
        })
    }
}

static HW_LOCK: Mutex<()> = Mutex::new(());

/// None (test skipped) when the program is not allowed to create VMs.
fn machine(out: &Capture) -> Option<(ArmMachine, MutexGuard<'static, ()>)> {
    machine_with(&config(kernel()), out)
}

fn machine_with(
    config: &ArmConfig,
    out: &Capture,
) -> Option<(ArmMachine, MutexGuard<'static, ()>)> {
    let guard = HW_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    match ArmMachine::new(config, Box::new(out.clone())) {
        Ok(m) => Some((m, guard)),
        Err(VmmError::HwUnavailable(e)) if std::env::var_os("CARDBOX_HVF").is_none() => {
            eprintln!("skipped: {e}");
            None
        }
        Err(e) => panic!("{e}"),
    }
}

/// Runs the machine, typing `key` (or stopping it) once it waits for it.
fn run(key: Option<u8>) -> Option<(ArmStop, Vec<u8>)> {
    let out = Capture::default();
    let (m, _guard) = machine(&out)?;
    let (input, stop) = (m.serial_input(), m.stop_handle());
    let seen = out.clone();
    let t = std::thread::spawn(move || {
        for _ in 0..500 {
            std::thread::sleep(Duration::from_millis(10));
            if seen.0.lock().unwrap().ends_with(b"T") {
                break;
            }
        }
        if let Some(k) = key {
            std::thread::sleep(Duration::from_millis(20));
            input.send(&[k]);
            // A guest that misses the interrupt must not hang the test.
            std::thread::sleep(Duration::from_secs(3));
        }
        stop.stop();
    });
    let r = m.run().unwrap();
    if key.is_none() {
        t.join().unwrap();
    }
    let out = out.0.lock().unwrap().clone();
    Some((r, out))
}

#[test]
fn timer_and_serial_interrupts_then_power_off() {
    if let Some(r) = run(Some(b'k')) {
        assert_eq!(r, (ArmStop::PowerOff, b"D2Tk".to_vec()));
    }
}

#[test]
fn reset() {
    if let Some(r) = run(Some(b'r')) {
        assert_eq!(r, (ArmStop::Reset, b"D2Tr".to_vec()));
    }
}

#[test]
fn stopped_while_idle() {
    if let Some(r) = run(None) {
        assert_eq!(r, (ArmStop::Stopped, b"D2T".to_vec()));
    }
}

/// macOS can lose a request to leave the guest while it handles interrupts.
#[test]
fn stopped_during_interrupts() {
    for _ in 0..40 {
        let out = Capture::default();
        let Some((m, _guard)) = machine(&out) else {
            return;
        };
        let (input, stop) = (m.serial_input(), m.stop_handle());
        let (ended, end) = std::sync::mpsc::channel();
        let t = std::thread::spawn(move || {
            while !out.0.lock().unwrap().ends_with(b"T") {
                std::thread::yield_now();
            }
            input.send(b"t");
            while !out.0.lock().unwrap().ends_with(b"t") {
                std::thread::yield_now();
            }
            std::thread::sleep(Duration::from_millis(2));
            stop.stop();
            let mut lost = 0;
            while end.recv_timeout(Duration::from_millis(500)).is_err() {
                lost += 1;
                stop.stop();
            }
            lost
        });
        assert_eq!(m.run().unwrap(), ArmStop::Stopped);
        ended.send(()).unwrap();
        assert_eq!(t.join().unwrap(), 0, "the machine ignored a stop");
    }
}

/// Flash changes reach the file, and are there at the next start.
#[test]
fn firmware_keeps_its_variables() {
    let vars = tempfile::NamedTempFile::new().unwrap();
    let mut image = vec![0xFF; 512 << 10];
    image[40..44].copy_from_slice(b"_FVH");
    std::fs::write(vars.path(), &image).unwrap();
    let config = ArmConfig {
        ram_mb: 16,
        ..ArmConfig::new(ArmBoot::Uefi {
            code: firmware(),
            vars: vars.path().into(),
            order: Vec::new(),
        })
    };
    // The second time the word is no longer erased, which the guest reports.
    for expected in [b"VQ".as_slice(), b"!"] {
        let out = Capture::default();
        let Some((m, _guard)) = machine_with(&config, &out) else {
            return;
        };
        let (stop, (ended, end)) = (m.stop_handle(), std::sync::mpsc::channel::<()>());
        std::thread::spawn(move || {
            if end.recv_timeout(Duration::from_secs(5)).is_err() {
                stop.stop();
            }
        });
        let r = m.run().unwrap();
        let _ = ended.send(());
        assert_eq!(out.0.lock().unwrap().as_slice(), expected);
        assert_eq!(r, ArmStop::PowerOff);
        image[0x100..0x104].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        assert!(std::fs::read(vars.path()).unwrap() == image);
    }
}

#[test]
fn rejects_other_files_as_kernel() {
    let config = config(vec![0x1F, 0x8B, 8, 0]);
    let e = ArmMachine::new(&config, Box::new(std::io::sink())).err();
    assert!(matches!(e, Some(VmmError::NotBootable(_))));
}
