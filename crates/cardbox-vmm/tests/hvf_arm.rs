//! ARM64 guests on Apple Silicon through Hypervisor.framework.
//!
//! The test program needs the hypervisor entitlement, which cargo does not
//! give it; without it these tests are skipped. To really run them:
//!
//! ```sh
//! CARGO_TARGET_AARCH64_APPLE_DARWIN_RUNNER=scripts/macos-runner.sh \
//!     cargo test -p cardbox-vmm --test hvf_arm
//! ```
//!
//! The runner signs the program and sets `CARDBOX_HVF=1`, which turns a
//! missing entitlement into a failure.
#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use cardbox_vmm::VmmError;
use cardbox_vmm::backend::hvf_arm::*;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

const RAM: u64 = 0x4000_0000;
const UART: u64 = 0x0900_0000;

/// One VM per process.
static HW_LOCK: Mutex<()> = Mutex::new(());

/// None (test skipped) when the program is not allowed to create VMs.
fn vm(code: &[u8]) -> Option<(ArmVm, MutexGuard<'static, ()>)> {
    let guard = HW_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mem = ArmMemory::new(RAM, 2 << 20).unwrap();
    mem.load_image(RAM, code).unwrap();
    match ArmVm::new(mem) {
        Ok(vm) => Some((vm, guard)),
        Err(VmmError::HwUnavailable(e)) if std::env::var_os("CARDBOX_HVF").is_none() => {
            eprintln!("skipped: {e}");
            None
        }
        Err(e) => panic!("{e}"),
    }
}

/// The machine code between two labels of a `global_asm!` block.
macro_rules! guest {
    ($name:ident, $($line:literal),+ $(,)?) => {{
        mod code {
            std::arch::global_asm!(
                ".text", ".p2align 2",
                concat!(".globl _", stringify!($name), "_start"),
                concat!("_", stringify!($name), "_start:"),
                $($line,)+
                concat!(".globl _", stringify!($name), "_end"),
                concat!("_", stringify!($name), "_end:"),
            );
        }
        unsafe extern "C" {
            #[link_name = concat!(stringify!($name), "_start")]
            static START: u8;
            #[link_name = concat!(stringify!($name), "_end")]
            static END: u8;
        }
        // SAFETY: both labels are in the same block of code.
        unsafe {
            let (start, end) = (&raw const START, &raw const END);
            std::slice::from_raw_parts(start, end.offset_from(start) as usize)
        }
    }};
}

#[derive(Default)]
struct Uart {
    output: Vec<u8>,
    writes: Vec<(u64, u8, u64)>,
}

impl ArmBus for Uart {
    fn mmio_read(&mut self, addr: u64, size: u8) -> u64 {
        assert_eq!((addr, size), (UART + 0x18, 1));
        0x80
    }
    fn mmio_write(&mut self, addr: u64, size: u8, value: u64) {
        if addr == UART {
            self.output.push(value as u8);
        }
        self.writes.push((addr, size, value));
    }
}

const HVC0: ArmExit = ArmExit::Hypercall {
    conduit: Conduit::Hvc,
    imm: 0,
};

#[test]
fn prints_and_powers_off() {
    let code = guest!(
        cardbox_test_hi,
        "mov x1, #0x09000000",
        "mov w0, #'h'",
        "strb w0, [x1]",
        "mov w0, #'i'",
        "strb w0, [x1]",
        // Signed load from the device, then RAM (relative to x19 = RAM).
        "ldrsb x2, [x1, #0x18]",
        "str x2, [x19, #0x1000]",
        "ldr w3, [x19, #0x1000]",
        // Other sizes, and the zero register.
        "strh w3, [x1, #0x20]",
        "str x2, [x1, #0x28]",
        "str wzr, [x1, #0x30]",
        "mov x0, #0x8",
        "movk x0, #0x8400, lsl #16", // PSCI SYSTEM_OFF
        "hvc #0",
        "mov x5, #7",
        "smc #3",
    );
    let Some((vm, _guard)) = vm(code) else { return };
    let mut cpu = vm.create_vcpu(0).unwrap();
    cpu.set_boot_state(RAM, 0).unwrap();
    cpu.set_x(19, RAM).unwrap();
    let mut uart = Uart::default();

    assert_eq!(cpu.run(&mut uart).unwrap(), HVC0);
    assert_eq!(uart.output, b"hi");
    assert_eq!(cpu.x(0).unwrap(), 0x8400_0008);
    assert_eq!(cpu.x(2).unwrap(), 0xFFFF_FFFF_FFFF_FF80);
    assert_eq!(
        uart.writes[2..],
        [
            (UART + 0x20, 2, 0xFF80),
            (UART + 0x28, 8, 0xFFFF_FFFF_FFFF_FF80),
            (UART + 0x30, 4, 0),
        ]
    );
    let mut ram = [0; 8];
    assert!(vm.memory().read(RAM + 0x1000, &mut ram));
    assert_eq!(u64::from_le_bytes(ram), 0xFFFF_FFFF_FFFF_FF80);

    // The guest goes on after the hypercall; SMC skips itself too.
    let smc = ArmExit::Hypercall {
        conduit: Conduit::Smc,
        imm: 3,
    };
    assert_eq!(cpu.run(&mut uart).unwrap(), smc);
    assert_eq!(cpu.x(5).unwrap(), 7);
    assert_eq!(cpu.pc().unwrap(), RAM + code.len() as u64);
}

#[test]
fn another_thread_stops_a_busy_guest() {
    let code = guest!(cardbox_test_spin, "add x1, x1, #1", "b .-4");
    let Some((vm, _guard)) = vm(code) else { return };
    let mut cpu = vm.create_vcpu(0).unwrap();
    cpu.set_boot_state(RAM, 0).unwrap();
    let kicker = cpu.kicker();
    let k = kicker.clone();
    let start = Instant::now();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        k.kick();
    });
    assert_eq!(cpu.run(&mut Uart::default()).unwrap(), ArmExit::Kicked);
    assert!(start.elapsed() >= Duration::from_millis(50));
    assert!(cpu.x(1).unwrap() > 1000);
    t.join().unwrap();
    // Harmless once the vCPU is gone.
    drop(cpu);
    kicker.kick();
}

#[test]
fn a_vm_can_be_created_again() {
    let code = guest!(cardbox_test_hvc, "hvc #0");
    for _ in 0..3 {
        let Some((vm, _guard)) = vm(code) else { return };
        let mut cpu = vm.create_vcpu(0).unwrap();
        cpu.set_boot_state(RAM, 0x1234).unwrap();
        assert_eq!(cpu.run(&mut Uart::default()).unwrap(), HVC0);
        assert_eq!(cpu.x(0).unwrap(), 0x1234);
    }
}

struct Null;

impl ArmBus for Null {
    fn mmio_read(&mut self, _addr: u64, _size: u8) -> u64 {
        0
    }
    fn mmio_write(&mut self, _addr: u64, _size: u8, _value: u64) {}
}

/// Kicks a running guest many times, at different moments; returns how many
/// kicks had no effect.
fn lost_kicks(cpu: &mut ArmVcpu) -> usize {
    const KICKS: usize = 20_000;
    let kicker = cpu.kicker();
    let (returned, wait) = std::sync::mpsc::channel();
    let t = std::thread::spawn(move || {
        let mut lost = 0;
        for n in 0..KICKS {
            for _ in 0..n % 512 {
                std::hint::spin_loop();
            }
            kicker.kick();
            while wait.recv_timeout(Duration::from_millis(20)).is_err() {
                lost += 1;
                kicker.kick();
            }
        }
        lost
    });
    for _ in 0..KICKS {
        assert_eq!(cpu.run(&mut Null).unwrap(), ArmExit::Kicked);
        returned.send(()).unwrap();
    }
    t.join().unwrap()
}

#[test]
fn kicks_during_device_accesses() {
    let code = guest!(
        cardbox_test_mmio_loop,
        "mov x1, #0x09000000",
        "strb w0, [x1, #4]",
        "b .-4"
    );
    let Some((vm, _guard)) = vm(code) else { return };
    let mut cpu = vm.create_vcpu(0).unwrap();
    cpu.set_boot_state(RAM, 0).unwrap();
    assert_eq!(lost_kicks(&mut cpu), 0);
}

#[test]
fn kicks_during_interrupts_and_device_accesses() {
    let code = guest!(
        cardbox_test_timer_loop,
        "mov x1, #0x08000000", // distributor
        "mov w2, #0x12",
        "str w2, [x1]",
        "mov x1, #0x10000000", // redistributor
        "str wzr, [x1, #0x14]",
        "ldr w2, [x1, #0x14]",
        "tbnz w2, #2, .-4",
        "add x1, x1, #0x10000",
        "mov w2, #(1 << 27)", // the virtual timer
        "str w2, [x1, #0x80]",
        "str w2, [x1, #0x100]",
        "mov x2, #1",
        "msr S3_0_C12_C12_5, x2", // ICC_SRE_EL1
        "isb",
        "mov x2, #0xFF",
        "msr S3_0_C4_C6_0, x2", // ICC_PMR_EL1
        "mov x2, #1",
        "msr S3_0_C12_C12_7, x2", // ICC_IGRPEN1_EL1
        "isb",
        "91: mov x2, #50", // 2 us
        "msr cntv_tval_el0, x2",
        "mov x2, #1",
        "msr cntv_ctl_el0, x2",
        "isb",
        "wfi",
        "mrs x4, S3_0_C12_C12_0", // ICC_IAR1_EL1
        "msr cntv_ctl_el0, xzr",
        "isb",
        "msr S3_0_C12_C12_1, x4", // ICC_EOIR1_EL1
        "mov x5, #0x09000000",
        "strb w4, [x5]",
        "b 91b",
    );
    let Some((mut vm, _guard)) = vm(code) else {
        return;
    };
    vm.create_gic(&GicLayout {
        distributor: 0x0800_0000,
        redistributors: 0x1000_0000,
        messages: 0x0802_0000,
        first_message: 64,
        message_count: 32,
    })
    .unwrap();
    let mut cpu = vm.create_vcpu(0).unwrap();
    cpu.set_boot_state(RAM, 0).unwrap();
    cpu.set_counter_origin(host_counter()).unwrap();
    assert_eq!(lost_kicks(&mut cpu), 0);
}

/// Bytes that a device keeps.
struct Bytes([u8; 256]);

impl ArmBus for Bytes {
    fn mmio_read(&mut self, addr: u64, size: u8) -> u64 {
        let mut b = [0; 8];
        let at = (addr - UART) as usize;
        b[..size as usize].copy_from_slice(&self.0[at..at + size as usize]);
        u64::from_le_bytes(b)
    }

    fn mmio_write(&mut self, addr: u64, size: u8, value: u64) {
        let at = (addr - UART) as usize;
        self.0[at..at + size as usize].copy_from_slice(&value.to_le_bytes()[..size as usize]);
    }
}

/// Accesses the processor does not describe: pairs, vectors, writeback.
#[test]
fn undescribed_device_accesses() {
    let code = guest!(
        cardbox_test_pairs,
        "mov x10, #(3 << 20)",
        "msr cpacr_el1, x10",
        "isb",
        "ldp x1, x2, [x0], #16",
        "stp w1, w2, [x0, #48]!",
        "ldr q0, [x0, #-64]",
        "add v0.16b, v0.16b, v0.16b",
        "str q0, [x0, #64]",
        "ldrsb w3, [x0, #-16]!",
        "mov sp, x0",
        "ldr x4, [sp], #-8",
        "mov x5, sp",
        "hvc #0",
    );
    let Some((vm, _guard)) = vm(code) else {
        return;
    };
    let mut bus = Bytes(std::array::from_fn(|n| n as u8));
    bus.0[48] = 0x80;
    let mut cpu = vm.create_vcpu(0).unwrap();
    cpu.set_boot_state(RAM, UART).unwrap();
    let r = cpu.run(&mut bus).unwrap();
    assert!(matches!(r, ArmExit::Hypercall { .. }), "{r:?}");
    let word = |at: u64| u64::from_le_bytes(std::array::from_fn(|n| at as u8 + n as u8));
    assert_eq!((cpu.x(1).unwrap(), cpu.x(2).unwrap()), (word(0), word(8)));
    assert_eq!(bus.0[64..72], [0, 1, 2, 3, 8, 9, 10, 11]);
    let doubled: [u8; 16] = std::array::from_fn(|n| 2 * n as u8);
    assert_eq!(bus.0[128..144], doubled);
    assert_eq!(cpu.x(3).unwrap(), 0xFFFF_FF80);
    assert_eq!(cpu.x(4).unwrap(), word(48) & !0xFF | 0x80);
    assert_eq!(cpu.x(5).unwrap(), UART + 48 - 8);
}
