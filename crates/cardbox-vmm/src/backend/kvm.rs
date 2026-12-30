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
use kvm_bindings::{kvm_cpuid_entry2, kvm_regs, kvm_segment, kvm_userspace_memory_region, CpuId};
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
    /// Time stamp counter and KVM clock at the start of a pause.
    paused_at: Option<(u64, u64)>,
}

const MSR_TSC: u32 = 0x10;

/// The bytes of a plain C structure from the kernel.
fn pod_bytes<T>(v: &T) -> Vec<u8> {
    // SAFETY: KVM structures are plain data without padding invariants.
    unsafe { std::slice::from_raw_parts((v as *const T).cast::<u8>(), std::mem::size_of::<T>()) }
        .to_vec()
}

/// The structure [`pod_bytes`] saved.
fn pod_from<T>(b: &[u8]) -> Result<T> {
    if b.len() != std::mem::size_of::<T>() {
        return Err(VmmError::State("processor state of the wrong size".into()));
    }
    // SAFETY: any bit pattern is a valid KVM structure.
    Ok(unsafe { std::ptr::read_unaligned(b.as_ptr().cast::<T>()) })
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

/// The leaves of the topology with all their levels. KVM lists only the
/// first one and leaves the rest to who makes the machine: without the level
/// of the cores each vCPU looks like a processor of its own, and Windows uses
/// one (Home) or two (Pro).
fn topology_levels(supported: &[kvm_cpuid_entry2]) -> Vec<kvm_cpuid_entry2> {
    let mut entries = supported.to_vec();
    for leaf in [0xB, 0x1F] {
        let Some(&first) = entries.iter().find(|e| e.function == leaf) else {
            continue;
        };
        entries.retain(|e| e.function != leaf);
        // Threads, cores, and the end; cpuid_topology fills them in.
        entries.extend((0..3).map(|index| kvm_cpuid_entry2 {
            index,
            flags: kvm_bindings::KVM_CPUID_FLAG_SIGNIFCANT_INDEX,
            ..first
        }));
    }
    entries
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
        // Intel VMX needs a page for its real-mode page table and three for
        // its TSS; put them below 0xFF000000, clear of the firmware (up to
        // 16 MB), as QEMU does.
        if kvm.check_extension(kvm_ioctls::Cap::SetIdentityMapAddr) {
            vm.set_identity_map_address(0xFEFF_C000)
                .map_err(|e| err("KVM_SET_IDENTITY_MAP_ADDR", e))?;
        }
        vm.set_tss_address(0xFEFF_D000)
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
        let supported = CpuId::from_entries(&topology_levels(supported.as_slice()))
            .map_err(|e| VmmError::Backend(format!("CPUID list: {e:?}")))?;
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
                    crate::cpu::host_is_amd(),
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
                paused_at: None,
            });
        }
        Ok(vcpus)
    }

    /// The MSRs KVM lists that this vCPU can read, for saved states.
    fn state_msrs(&self) -> Result<kvm_bindings::Msrs> {
        let list = self
            .vm
            ._kvm
            .get_msr_index_list()
            .map_err(|e| err("KVM_GET_MSR_INDEX_LIST", e))?;
        let mut readable = Vec::new();
        for &index in list.as_slice() {
            let entry = kvm_bindings::kvm_msr_entry {
                index,
                ..Default::default()
            };
            let mut one = kvm_bindings::Msrs::from_entries(&[entry])
                .map_err(|e| VmmError::Backend(format!("MSR list: {e:?}")))?;
            if self.vcpu.get_msrs(&mut one) == Ok(1) {
                readable.push(entry);
            }
        }
        kvm_bindings::Msrs::from_entries(&readable)
            .map_err(|e| VmmError::Backend(format!("MSR list: {e:?}")))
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

    // KVM keeps counting: note the counters and put them back.
    fn pause_clock(&mut self) {
        let entry = kvm_bindings::kvm_msr_entry {
            index: MSR_TSC,
            ..Default::default()
        };
        self.paused_at = (|| {
            let mut m = kvm_bindings::Msrs::from_entries(&[entry]).ok()?;
            (self.vcpu.get_msrs(&mut m) == Ok(1)).then_some(())?;
            let clock = self.vm.vm.get_clock().ok()?.clock;
            Some((m.as_slice()[0].data, clock))
        })();
    }

    fn resume_clock(&mut self) {
        let Some((data, clock)) = self.paused_at.take() else {
            return;
        };
        let entry = kvm_bindings::kvm_msr_entry {
            index: MSR_TSC,
            data,
            ..Default::default()
        };
        let set = kvm_bindings::Msrs::from_entries(&[entry]).map(|m| self.vcpu.set_msrs(&m));
        if !matches!(set, Ok(Ok(1))) {
            log::debug!("KVM: time stamp counter not put back");
        }
        // One clock for the machine: the first processor sets it.
        if let Ok(mut c) = self.vm.vm.get_clock() {
            if c.clock.saturating_sub(clock) > 100_000_000 {
                c.clock = clock;
                c.flags = 0;
                if let Err(e) = self.vm.vm.set_clock(&c) {
                    log::debug!("KVM_SET_CLOCK: {e}");
                }
            }
        }
    }

    fn save_state(&mut self) -> Result<Vec<u8>> {
        // An I/O or MMIO read whose data is in kvm_run completes only on
        // the next KVM_RUN: enter with immediate exit so it does.
        self.vcpu.set_kvm_immediate_exit(1);
        let _ = self.vcpu.run();
        self.vcpu.set_kvm_immediate_exit(0);
        let v = &self.vcpu;
        let mut w = crate::state::StateWriter::new();
        w.put(&pod_bytes(
            &v.get_regs().map_err(|e| err("KVM_GET_REGS", e))?,
        ));
        w.put(&pod_bytes(
            &v.get_sregs().map_err(|e| err("KVM_GET_SREGS", e))?,
        ));
        w.put(&pod_bytes(
            &v.get_xsave().map_err(|e| err("KVM_GET_XSAVE", e))?,
        ));
        w.put(&pod_bytes(
            &v.get_xcrs().map_err(|e| err("KVM_GET_XCRS", e))?,
        ));
        w.put(&pod_bytes(
            &v.get_debug_regs()
                .map_err(|e| err("KVM_GET_DEBUGREGS", e))?,
        ));
        w.put(&pod_bytes(
            &v.get_vcpu_events()
                .map_err(|e| err("KVM_GET_VCPU_EVENTS", e))?,
        ));
        let mut msrs = self.state_msrs()?;
        let n = v.get_msrs(&mut msrs).map_err(|e| err("KVM_GET_MSRS", e))?;
        let msrs: Vec<(u32, u64)> = msrs.as_slice()[..n]
            .iter()
            .map(|m| (m.index, m.data))
            .collect();
        w.put(&msrs);
        w.put(&self.apic);
        if self.apic {
            w.put(&pod_bytes(
                &v.get_mp_state().map_err(|e| err("KVM_GET_MP_STATE", e))?,
            ));
            w.put(&pod_bytes(
                &v.get_lapic().map_err(|e| err("KVM_GET_LAPIC", e))?,
            ));
        }
        let clock = self
            .vm
            .vm
            .get_clock()
            .map_err(|e| err("KVM_GET_CLOCK", e))?;
        w.put(&clock.clock);
        Ok(w.into_bytes())
    }

    fn load_state(&mut self, data: &[u8]) -> Result<()> {
        let v = &self.vcpu;
        let mut r = crate::state::StateReader::new(data);
        let regs: kvm_bindings::kvm_regs = pod_from(&r.get::<Vec<u8>>()?)?;
        let sregs: kvm_bindings::kvm_sregs = pod_from(&r.get::<Vec<u8>>()?)?;
        let xsave: kvm_bindings::kvm_xsave = pod_from(&r.get::<Vec<u8>>()?)?;
        let xcrs: kvm_bindings::kvm_xcrs = pod_from(&r.get::<Vec<u8>>()?)?;
        let debug: kvm_bindings::kvm_debugregs = pod_from(&r.get::<Vec<u8>>()?)?;
        let events: kvm_bindings::kvm_vcpu_events = pod_from(&r.get::<Vec<u8>>()?)?;
        let msrs: Vec<(u32, u64)> = r.get()?;
        let had_apic: bool = r.get()?;
        if had_apic != self.apic {
            return Err(VmmError::State(
                "the saved state was made with a different local APIC setup".into(),
            ));
        }
        v.set_regs(&regs).map_err(|e| err("KVM_SET_REGS", e))?;
        // SAFETY: a legacy 4 KiB XSAVE area, as KVM_GET_XSAVE returned it.
        unsafe { v.set_xsave(&xsave) }.map_err(|e| err("KVM_SET_XSAVE", e))?;
        v.set_xcrs(&xcrs).map_err(|e| err("KVM_SET_XCRS", e))?;
        v.set_sregs(&sregs).map_err(|e| err("KVM_SET_SREGS", e))?;
        let entries: Vec<kvm_bindings::kvm_msr_entry> = msrs
            .iter()
            .map(|&(index, data)| kvm_bindings::kvm_msr_entry {
                index,
                data,
                ..Default::default()
            })
            .collect();
        let list = kvm_bindings::Msrs::from_entries(&entries)
            .map_err(|e| VmmError::Backend(format!("MSR list: {e:?}")))?;
        let set = v.set_msrs(&list).map_err(|e| err("KVM_SET_MSRS", e))?;
        if set != entries.len() {
            log::debug!("KVM: MSR {:#x} not restored", entries[set].index);
        }
        if self.apic {
            let mp: kvm_bindings::kvm_mp_state = pod_from(&r.get::<Vec<u8>>()?)?;
            let lapic: kvm_bindings::kvm_lapic_state = pod_from(&r.get::<Vec<u8>>()?)?;
            v.set_mp_state(mp).map_err(|e| err("KVM_SET_MP_STATE", e))?;
            v.set_lapic(&lapic).map_err(|e| err("KVM_SET_LAPIC", e))?;
        }
        v.set_vcpu_events(&events)
            .map_err(|e| err("KVM_SET_VCPU_EVENTS", e))?;
        v.set_debug_regs(&debug)
            .map_err(|e| err("KVM_SET_DEBUGREGS", e))?;
        let clock: u64 = r.get()?;
        let mut c = self
            .vm
            .vm
            .get_clock()
            .map_err(|e| err("KVM_GET_CLOCK", e))?;
        let tsc = msrs.iter().find(|m| m.0 == MSR_TSC);
        self.paused_at = tsc.map(|m| (m.1, clock));
        if c.clock < clock {
            c.clock = clock;
            c.flags = 0;
            self.vm
                .vm
                .set_clock(&c)
                .map_err(|e| err("KVM_SET_CLOCK", e))?;
        }
        Ok(())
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

/// Notes the route of `pin`; false if KVM has nothing to hear. A masked pin
/// keeps its last one: guests mask a level-triggered pin before the EOI of an
/// interrupt they are serving (Linux, to move it to another processor), and
/// without the route KVM would not report that EOI. The pin would wait for it
/// forever, and with it all the devices that share it.
fn keep_route(
    routes: &mut [Option<ApicMessage>; PINS],
    pin: usize,
    msg: Option<ApicMessage>,
) -> bool {
    if msg.is_none() || routes[pin] == msg {
        return false;
    }
    routes[pin] = msg;
    true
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
        if !keep_route(&mut routes, pin, msg) {
            return;
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Linux moves an interrupt it is serving: it masks the pin, ends the
    /// interrupt, writes the new destination and unmasks.
    #[test]
    fn a_masked_pin_still_hears_the_end_of_its_interrupt() {
        let to = |destination| {
            Some(ApicMessage {
                vector: 0x31,
                delivery_mode: 0,
                destination,
                logical: false,
                level_triggered: true,
            })
        };
        let mut routes = [None; PINS];
        assert!(!keep_route(&mut routes, 11, None), "masked from the start");
        assert!(keep_route(&mut routes, 11, to(2)));
        assert!(!keep_route(&mut routes, 11, None));
        assert_eq!(routes[11], to(2), "KVM reports the EOI of this vector");
        assert!(keep_route(&mut routes, 11, to(0)));
        assert_eq!(routes[11], to(0));
    }

    #[test]
    fn the_guest_sees_cores_of_one_processor() {
        let entry = |function, index| kvm_cpuid_entry2 {
            function,
            index,
            ..Default::default()
        };
        // As KVM lists them: only the first level.
        let all = topology_levels(&[entry(0, 0), entry(1, 0), entry(0xB, 0)]);
        let levels: Vec<u32> = all
            .iter()
            .filter(|e| e.function == 0xB)
            .map(|e| e.index)
            .collect();
        assert_eq!(levels, [0, 1, 2]);
        assert!(all.iter().all(|e| e.function != 0x1F), "not in the list");
        let core = all
            .iter()
            .find(|e| (e.function, e.index) == (0xB, 1))
            .unwrap();
        assert_ne!(
            core.flags & kvm_bindings::KVM_CPUID_FLAG_SIGNIFCANT_INDEX,
            0
        );
        let [shift, count, kind, id] = crate::cpu::cpuid_topology(0xB, 1, 3, 4, false, [0; 4]);
        assert_eq!((shift, count, kind >> 8, id), (2, 4, 2, 3), "four cores");
        assert_eq!(topology_levels(&all), all, "again: the same");
    }
}
