//! Boots an ARM64 Linux kernel on Apple Silicon, with the serial console on
//! the terminal:
//!
//! `arm_linux <Image> [initrd|-] [RAM in MB] [kernel command line]`
//!
//! `ARM_CPUS` sets the number of processors, `ARM_DISKS` the disk images
//! (separated by `:`), `ARM_NAT=1` adds a network card, and
//! `ARM_TIMEOUT=<seconds>` stops the machine after that time. The program must
//! be signed with the hypervisor entitlement: run it through
//! `scripts/macos-runner.sh`.

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use cardbox_vmm::machine_arm::{ArmBoot, ArmConfig, ArmDisk, ArmMachine, ArmStop};
    use std::io::Read;

    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |n: usize| args.get(n).map(String::as_str);
    let boot = ArmBoot::Linux {
        kernel: std::fs::read(arg(0).ok_or("usage: arm_linux <Image> [initrd] [MB] [cmdline]")?)?,
        initrd: match arg(1) {
            None | Some("-") => None,
            Some(path) => Some(std::fs::read(path)?),
        },
        cmdline: arg(3).unwrap_or("console=ttyAMA0 earlycon").into(),
    };
    let config = ArmConfig {
        ram_mb: arg(2).unwrap_or("1024").parse()?,
        boot,
        cpus: std::env::var("ARM_CPUS").map_or(Ok(1), |v| v.parse())?,
        disks: std::env::var("ARM_DISKS")
            .iter()
            .flat_map(|v| v.split(':'))
            .map(|path| ArmDisk {
                path: path.into(),
                read_only: false,
            })
            .collect(),
        nat: std::env::var_os("ARM_NAT").map(|_| [0x52, 0x54, 0, 0x12, 0x34, 0x56]),
        screen: None,
    };
    let input = std::sync::Arc::new(std::sync::Mutex::new(None));
    let current = input.clone();
    std::thread::spawn(move || {
        let mut buf = [0; 256];
        while let Ok(n @ 1..) = std::io::stdin().read(&mut buf) {
            let serial: Option<cardbox_vmm::machine_arm::ArmSerialInput> =
                current.lock().unwrap().clone();
            if let Some(serial) = serial {
                serial.send(&buf[..n]);
            }
        }
    });
    loop {
        let machine = ArmMachine::new(&config, Box::new(std::io::stdout()))?;
        *input.lock().unwrap() = Some(machine.serial_input());
        if let Ok(seconds) = std::env::var("ARM_TIMEOUT") {
            let stop = machine.stop_handle();
            let time = std::time::Duration::from_secs(seconds.parse()?);
            std::thread::spawn(move || {
                std::thread::sleep(time);
                stop.stop();
            });
        }
        let stop = machine.run()?;
        eprintln!("\n[arm_linux] {stop:?}");
        if stop != ArmStop::Reset {
            return Ok(());
        }
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn main() {
    eprintln!("arm_linux needs a Mac with Apple Silicon");
}
