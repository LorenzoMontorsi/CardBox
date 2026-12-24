//! Linux KVM backend.
//!
//! The local APIC is emulated in the kernel ("split irqchip"): the I/O APIC
//! stays in userspace and sends its messages as MSIs, and the 8259 PIC
//! output goes in with KVM_INTERRUPT as an ExtINT. GSI routes mirror the
//! I/O APIC redirection table so that KVM reports the EOI of
//! level-triggered vectors. Kernels without split irqchip run with no
//! local APIC (PIC only).

use super::{ApicMessage, ApicSink, CpuExit, IoHandler, Kicker, LocalApic, Vcpu};
use crate::cpu::{BootState, Registers};
use crate::devices::ioapic::PINS;
use crate::memory::{GuestMemory, Region};
use crate::{Result, VmmError};
use kvm_bindings::{kvm_regs, kvm_segment, kvm_userspace_memory_region};
use kvm_ioctls::{Kvm, VcpuExit, VcpuFd, VmFd};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once};

/// Signal used to knock the vCPU thread out of KVM_RUN.
const KICK_SIGNAL: libc::c_int = libc::SIGUSR2;

extern "C" fn on_kick(_: libc::c_int) {}

fn install_kick_handler() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_kick as extern "C" fn(libc::c_int) as usize;
        // No SA_RESTART: KVM_RUN must return EINTR.
        sa.sa_flags = 0;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(KICK_SIGNAL, &sa, std::ptr::null_mut());
    });
}

pub fn probe() -> std::result::Result<(), String> {
    let kvm = Kvm::new().map_err(|e| {
        format!(
            "cannot open /dev/kvm: {e} (is the kvm module loaded and are you in the 'kvm' group?)"
        )
    })?;
    let v = kvm.get_api_version();
    if v != 12 {
        return Err(format!("unsupported KVM API version {v}"));
    }
    Ok(())
}

/// The VM, shared by its vCPUs.
struct KvmVm {
    vm: Arc<VmFd>,
    _kvm: Kvm,
    mem: Arc<GuestMemory>,
    /// Where each memory region (slot) is mapped in the VM.
    mapped: Mutex<Vec<Option<u64>>>,
    mem_generation: AtomicU64,
}

impl KvmVm {
    /// Follows movable regions (PCI BARs) the guest has moved.
    fn sync_memory(&self) -> Result<()> {
        let generation = self.mem.generation();
        if generation == self.mem_generation.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut mapped = self.mapped.lock().unwrap();
        for (slot, r) in self.mem.regions().iter().enumerate() {
            let now = r.gpa();
            if now == mapped[slot] {
                continue;
            }
            if let Some(old) = mapped[slot].take() {
                set_slot(&self.vm, slot, r, old, 0)?;
            }
            if let Some(gpa) = now {
                set_slot(&self.vm, slot, r, gpa, r.size)?;
                mapped[slot] = Some(gpa);
            }
        }
        self.mem_generation.store(generation, Ordering::Release);
        Ok(())
    }
}

pub struct KvmVcpu {
    vcpu: VcpuFd,
    vm: Arc<KvmVm>,
    /// The kernel emulates the local APIC (split irqchip).
    apic: bool,
    /// pthread_t of the thread inside `run`, or 0. Locked while signalling
    /// so the thread cannot leave `run` (and possibly exit) mid-kick.
    thread: Arc<Mutex<u64>>,
}

fn err(what: &str, e: kvm_ioctls::Error) -> VmmError {
    VmmError::Backend(format!("{what}: {e}"))
}

/// Memory slot `slot` = region `r` at `gpa`; a size of 0 deletes the slot.
fn set_slot(vm: &VmFd, slot: usize, r: &Region, gpa: u64, size: u64) -> Result<()> {
    let region = kvm_userspace_memory_region {
        slot: slot as u32,
        flags: if r.read_only {
            kvm_bindings::KVM_MEM_READONLY
        } else {
            0
        },
        guest_phys_addr: gpa,
        memory_size: size,
        userspace_addr: r.host_ptr() as u64,
    };
    // SAFETY: the region stays valid while the GuestMemory is alive, which
    // the vCPU keeps for at least as long as the VM.
    unsafe { vm.set_user_memory_region(region) }.map_err(|e| err("KVM_SET_USER_MEMORY_REGION", e))
}

enum Event {
    In { port: u16, len: usize },
    Out { port: u16, data: Vec<u8> },
    MmioRead { addr: u64, len: usize },
    MmioWrite { addr: u64, data: Vec<u8> },
    Exit(CpuExit),
    Eoi(u8),
    Interrupted,
}

impl KvmVcpu {
    /// Creates the VM and `count` vCPUs (one without the in-kernel local
    /// APIC, which multiprocessing needs).
    pub fn create(mem: Arc<GuestMemory>, count: u32) -> Result<Vec<Self>> {
        probe().map_err(VmmError::HwUnavailable)?;
        let kvm = Kvm::new().map_err(|e| err("open /dev/kvm", e))?;
        let vm = kvm.create_vm().map_err(|e| err("KVM_CREATE_VM", e))?;
        // Intel VMX needs three pages for its real-mode TSS; put them just
        // below the BIOS ROM (0xFFFC0000), as QEMU does.
        vm.set_tss_address(0xFFFB_D000)
            .map_err(|e| err("KVM_SET_TSS_ADDR", e))?;
        let apic = std::env::var("CARDBOX_APIC").as_deref() != Ok("0") && {
            let mut cap = kvm_bindings::kvm_enable_cap {
                cap: kvm_bindings::KVM_CAP_SPLIT_IRQCHIP,
                ..Default::default()
            };
            cap.args[0] = PINS as u64; // routes reserved for the I/O APIC
            match vm.enable_cap(&cap) {
                Ok(()) => true,
                Err(e) => {
                    log::info!("KVM split irqchip unavailable ({e}): no local APIC");
                    false
                }
            }
        };
        log::debug!("KVM in-kernel local APIC: {apic}");
        let count = if apic {
            count.clamp(1, kvm.get_nr_vcpus().max(1) as u32)
        } else {
            if count > 1 {
                log::warn!("no local APIC: running 1 vCPU instead of {count}");
            }
            1
        };
        for (slot, r) in mem.regions().iter().enumerate() {
            if let Some(gpa) = r.gpa() {
                set_slot(&vm, slot, r, gpa, r.size)?;
            }
        }
        let supported = kvm
            .get_supported_cpuid(kvm_bindings::KVM_MAX_CPUID_ENTRIES)
            .map_err(|e| err("KVM_GET_SUPPORTED_CPUID", e))?;
        let shared = Arc::new(KvmVm {
            vm: Arc::new(vm),
            _kvm: kvm,
            mapped: Mutex::new(mem.regions().iter().map(|r| r.gpa()).collect()),
            mem_generation: AtomicU64::new(mem.generation()),
            mem,
        });
        install_kick_handler();
        let mut vcpus = Vec::new();
        for id in 0..count {
            // vCPU 0 is the bootstrap processor; the others wait for
            // INIT/SIPI in the in-kernel local APIC.
            let vcpu = shared
                .vm
                .create_vcpu(id as u64)
                .map_err(|e| err("KVM_CREATE_VCPU", e))?;
            // Expose what KVM supports, minus x2APIC, TSC deadline and
            // MONITOR/MWAIT (and the local APIC without split irqchip),
            // with this vCPU's place in the topology.
            let mut cpuid = supported.clone();
            for e in cpuid.as_mut_slice() {
                if e.function == 1 {
                    e.ecx &= !(1 << 3 | 1 << 21 | 1 << 24);
                    if !apic {
                        e.edx &= !(1 << 9);
                    }
                }
                [e.eax, e.ebx, e.ecx, e.edx] = crate::cpu::cpuid_topology(
                    e.function,
                    e.index,
                    id,
                    count,
                    [e.eax, e.ebx, e.ecx, e.edx],
                );
            }
            vcpu.set_cpuid2(&cpuid)
                .map_err(|e| err("KVM_SET_CPUID2", e))?;
            if !apic {
                // KVM derives CPUID.1:EDX.APIC from the APIC base MSR, which
                // comes out of reset enabled: disable it (keep the BSP flag).
                const MSR_IA32_APICBASE: u32 = 0x1B;
                let msrs = kvm_bindings::Msrs::from_entries(&[kvm_bindings::kvm_msr_entry {
                    index: MSR_IA32_APICBASE,
                    data: 0xFEE0_0000 | 1 << 8,
                    ..Default::default()
                }])
                .map_err(|e| VmmError::Backend(format!("MSR list: {e:?}")))?;
                vcpu.set_msrs(&msrs).map_err(|e| err("KVM_SET_MSRS", e))?;
            }
            vcpus.push(KvmVcpu {
                vcpu,
                vm: shared.clone(),
                apic,
                thread: Arc::new(Mutex::new(0)),
            });
        }
        Ok(vcpus)
    }

    fn next_event(&mut self) -> Result<Event> {
        Ok(match self.vcpu.run() {
            Ok(VcpuExit::IoIn(port, data)) => Event::In {
                port,
                len: data.len(),
            },
            Ok(VcpuExit::IoOut(port, data)) => Event::Out {
                port,
                data: data.to_vec(),
            },
            Ok(VcpuExit::Hlt) => Event::Exit(CpuExit::Halted),
            Ok(VcpuExit::IoapicEoi(vector)) => Event::Eoi(vector),
            Ok(VcpuExit::IrqWindowOpen) | Ok(VcpuExit::Intr) => Event::Interrupted,
            Ok(VcpuExit::Shutdown) => Event::Exit(CpuExit::Shutdown),
            Ok(VcpuExit::MmioRead(addr, data)) => Event::MmioRead {
                addr,
                len: data.len(),
            },
            Ok(VcpuExit::MmioWrite(addr, data)) => Event::MmioWrite {
                addr,
                data: data.to_vec(),
            },
            Ok(other) => return Err(VmmError::Backend(format!("unhandled KVM exit: {other:?}"))),
            Err(e) if e.errno() == libc::EINTR || e.errno() == libc::EAGAIN => Event::Interrupted,
            Err(e) => return Err(err("KVM_RUN", e)),
        })
    }

    /// Element size of the current I/O exit (string I/O moves several).
    fn io_size(&mut self) -> (usize, usize) {
        let run = self.vcpu.get_kvm_run();
        // SAFETY: the last exit was KVM_EXIT_IO.
        let io = unsafe { run.__bindgen_anon_1.io };
        (io.size as usize, io.data_offset as usize)
    }

    /// Without an in-kernel irqchip, userspace injects PIC vectors with
    /// KVM_INTERRUPT when the vCPU is ready, or asks for an exit when it is.
    fn inject_interrupt(&mut self, io: &mut dyn IoHandler) {
        let pending = io.interrupt_pending();
        let run = self.vcpu.get_kvm_run();
        let ready = run.ready_for_interrupt_injection != 0 && run.if_flag != 0;
        run.request_interrupt_window = (pending && !ready) as u8;
        if pending && ready {
            if let Some(vector) = io.acknowledge_interrupt() {
                let irq = kvm_bindings::kvm_interrupt { irq: vector as u32 };
                // KVM_INTERRUPT = _IOW(KVMIO, 0x86, struct kvm_interrupt)
                const KVM_INTERRUPT: libc::c_ulong = 0x4004_AE86;
                // SAFETY: valid vCPU fd and a properly sized argument.
                let r = unsafe { libc::ioctl(self.vcpu.as_raw_fd(), KVM_INTERRUPT as _, &irq) };
                if r != 0 {
                    log::warn!("KVM_INTERRUPT failed: {}", std::io::Error::last_os_error());
                }
            }
        }
    }

    fn run_loop(&mut self, io: &mut dyn IoHandler) -> Result<CpuExit> {
        loop {
            if io.should_stop() {
                return Ok(CpuExit::StopRequested);
            }
            self.vm.sync_memory()?;
            self.inject_interrupt(io);
            match self.next_event()? {
                Event::In { port, len } => {
                    let (size, offset) = self.io_size();
                    let mut bytes = Vec::with_capacity(len);
                    for _ in 0..len / size.max(1) {
                        let v = io.io_in(port, size as u8);
                        bytes.extend_from_slice(&v.to_le_bytes()[..size]);
                    }
                    let run = self.vcpu.get_kvm_run() as *mut _ as *mut u8;
                    // SAFETY: KVM placed `len` bytes of I/O data at `offset`
                    // inside the mmap'd kvm_run area.
                    unsafe {
                        std::ptr::copy_nonoverlapping(bytes.as_ptr(), run.add(offset), bytes.len())
                    };
                }
                Event::Out { port, data } => {
                    let (size, _) = self.io_size();
                    for chunk in data.chunks(size.max(1)) {
                        let mut b = [0u8; 4];
                        b[..chunk.len()].copy_from_slice(chunk);
                        io.io_out(port, size as u8, u32::from_le_bytes(b));
                    }
                }
                Event::MmioRead { addr, len } => {
                    let mut data = vec![0u8; len];
                    io.mmio_read(addr, &mut data);
                    let run = self.vcpu.get_kvm_run();
                    // SAFETY: the last exit was KVM_EXIT_MMIO.
                    let mmio = unsafe { &mut run.__bindgen_anon_1.mmio };
                    mmio.data[..len].copy_from_slice(&data);
                }
                Event::MmioWrite { addr, data } => io.mmio_write(addr, &data),
                Event::Exit(CpuExit::Halted) => {
                    if self.vcpu.get_kvm_run().if_flag == 0 {
                        return Ok(CpuExit::Halted);
                    }
                    io.wait_for_interrupt();
                }
                Event::Exit(e) => return Ok(e),
                Event::Eoi(vector) => io.apic_eoi(vector),
                Event::Interrupted => {}
            }
        }
    }
}

fn real_mode_segment(seg: &mut kvm_segment, selector: u16) {
    seg.selector = selector;
    seg.base = (selector as u64) << 4;
    seg.limit = 0xFFFF;
}

impl Vcpu for KvmVcpu {
    fn backend_name(&self) -> &'static str {
        "kvm"
    }

    fn set_boot_state(&mut self, s: &BootState) -> Result<()> {
        let mut sregs = self.vcpu.get_sregs().map_err(|e| err("KVM_GET_SREGS", e))?;
        real_mode_segment(&mut sregs.cs, s.cs);
        sregs.cs.base = s.cs_base as u64;
        real_mode_segment(&mut sregs.ds, s.ds);
        real_mode_segment(&mut sregs.es, s.es);
        real_mode_segment(&mut sregs.ss, s.ss);
        real_mode_segment(&mut sregs.fs, 0);
        real_mode_segment(&mut sregs.gs, 0);
        self.vcpu
            .set_sregs(&sregs)
            .map_err(|e| err("KVM_SET_SREGS", e))?;
        let regs = kvm_regs {
            rip: s.ip as u64,
            rsp: s.sp as u64,
            rdx: s.dx as u64,
            rflags: 0x2,
            ..Default::default()
        };
        self.vcpu
            .set_regs(&regs)
            .map_err(|e| err("KVM_SET_REGS", e))
    }

    fn run(&mut self, io: &mut dyn IoHandler) -> Result<CpuExit> {
        // SAFETY: pthread_self has no preconditions.
        *self.thread.lock().unwrap() = unsafe { libc::pthread_self() } as u64;
        let r = self.run_loop(io);
        *self.thread.lock().unwrap() = 0;
        r
    }

    fn registers(&mut self) -> Result<Registers> {
        let r = self.vcpu.get_regs().map_err(|e| err("KVM_GET_REGS", e))?;
        let s = self.vcpu.get_sregs().map_err(|e| err("KVM_GET_SREGS", e))?;
        Ok(Registers {
            rax: r.rax,
            rbx: r.rbx,
            rcx: r.rcx,
            rdx: r.rdx,
            rsi: r.rsi,
            rdi: r.rdi,
            rsp: r.rsp,
            rbp: r.rbp,
            rip: r.rip,
            rflags: r.rflags,
            cs: s.cs.selector,
            ds: s.ds.selector,
            es: s.es.selector,
            ss: s.ss.selector,
        })
    }

    fn apic_sink(&self) -> Option<ApicSink> {
        self.apic.then(|| {
            Arc::new(KvmLapic {
                vm: self.vm.vm.clone(),
                routes: Mutex::new([None; PINS]),
            }) as ApicSink
        })
    }

    fn kicker(&self) -> Kicker {
        let thread = self.thread.clone();
        Arc::new(move || {
            let t = thread.lock().unwrap();
            if *t != 0 {
                // SAFETY: `t` is the pthread_t of a thread inside `run`; it
                // cannot leave `run` while we hold the lock.
                unsafe { libc::pthread_kill(*t as libc::pthread_t, KICK_SIGNAL) };
            }
        })
    }
}

/// The in-kernel local APIC, reached from device threads.
struct KvmLapic {
    vm: Arc<VmFd>,
    routes: Mutex<[Option<ApicMessage>; PINS]>,
}

/// MSI address and data for an APIC message.
fn msi(m: &ApicMessage) -> (u32, u32) {
    let addr = 0xFEE0_0000 | (m.destination as u32) << 12 | (m.logical as u32) << 2;
    let data = m.vector as u32
        | (m.delivery_mode as u32) << 8
        | 1 << 14 // assert
        | (m.level_triggered as u32) << 15;
    (addr, data)
}

impl LocalApic for KvmLapic {
    fn deliver(&self, m: ApicMessage) {
        let (address_lo, data) = msi(&m);
        let msg = kvm_bindings::kvm_msi {
            address_lo,
            data,
            ..Default::default()
        };
        if let Err(e) = self.vm.signal_msi(msg) {
            log::debug!("KVM_SIGNAL_MSI({m:?}) failed: {e}");
        }
    }

    fn route_changed(&self, pin: usize, msg: Option<ApicMessage>) {
        let mut routes = self.routes.lock().unwrap();
        routes[pin] = msg;
        let entries: Vec<kvm_bindings::kvm_irq_routing_entry> = routes
            .iter()
            .enumerate()
            .filter_map(|(gsi, m)| {
                let (address_lo, data) = msi(m.as_ref()?);
                // SAFETY: plain C struct; all-zero is a valid value.
                let mut e: kvm_bindings::kvm_irq_routing_entry = unsafe { std::mem::zeroed() };
                e.gsi = gsi as u32;
                e.type_ = kvm_bindings::KVM_IRQ_ROUTING_MSI;
                e.u.msi.address_lo = address_lo;
                e.u.msi.data = data;
                Some(e)
            })
            .collect();
        match kvm_bindings::KvmIrqRouting::from_entries(&entries) {
            Ok(table) => {
                if let Err(e) = self.vm.set_gsi_routing(&table) {
                    log::debug!("KVM_SET_GSI_ROUTING failed: {e}");
                }
            }
            Err(e) => log::debug!("GSI routing table: {e:?}"),
        }
    }
}
