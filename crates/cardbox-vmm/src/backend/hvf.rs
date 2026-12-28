//! macOS Hypervisor.framework backend (Intel x86-64).
//!
//! On Intel Macs `Hypervisor.framework` exposes the raw Intel VMX interface:
//! unlike KVM and WHP it emulates neither the local APIC nor x86
//! instructions, so this backend sets up the VMCS itself and runs the guest
//! with the legacy 8259 PIC only (one vCPU), injecting PIC vectors through
//! the VM-entry interruption-information field.
//!
//! Memory is mapped with `hv_vm_map`, which builds the EPT; the VMX
//! "unrestricted guest" feature lets the guest start in real mode, so the
//! firmware boots without the shadow page tables an older VMM would need.
//!
//! Staged bring-up: port I/O (including string I/O), HLT, CPUID, the MSRs
//! the machine needs and PIC interrupt injection are handled here. MMIO
//! (EPT violations) needs an instruction emulator and is not done yet; such
//! an exit ends the run with an error, so [`crate::backend::create_vcpus`]
//! with [`Accel::Auto`](cardbox_core::Accel) falls back to the interpreter.
//!
//! A vCPU in Hypervisor.framework belongs to the thread that created it and
//! can only be created, run and destroyed there. CardBox creates the vCPU
//! objects on one thread and runs each on another, so `hv_vcpu_create` is
//! deferred to the first [`Vcpu::run`] call (on the right thread) and the
//! vCPU is destroyed when that call returns.

#![allow(non_upper_case_globals)]
// Many VMCS field and control-bit constants are kept for the stages still to
// come (MMIO emulation, APIC, SMP) even where this stage does not use them.
#![allow(dead_code)]

use super::{CpuExit, IoHandler, Kicker, Vcpu};
use crate::cpu::{BootState, Registers};
use crate::memory::{GuestMemory, Region};
use crate::{Result, VmmError};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

// ---------------------------------------------------------------------------
// Hypervisor.framework FFI (Intel).
// ---------------------------------------------------------------------------

type HvReturn = u32;
type HvVcpuid = u32;

const HV_SUCCESS: HvReturn = 0;

#[link(name = "Hypervisor", kind = "framework")]
unsafe extern "C" {
    fn hv_vm_create(flags: u64) -> HvReturn;
    fn hv_vm_destroy() -> HvReturn;
    fn hv_vm_map(uva: *mut std::ffi::c_void, gpa: u64, size: usize, flags: u64) -> HvReturn;
    fn hv_vm_unmap(gpa: u64, size: usize) -> HvReturn;

    fn hv_vcpu_create(vcpu: *mut HvVcpuid, flags: u64) -> HvReturn;
    fn hv_vcpu_destroy(vcpu: HvVcpuid) -> HvReturn;
    fn hv_vcpu_run(vcpu: HvVcpuid) -> HvReturn;
    fn hv_vcpu_interrupt(vcpus: *const HvVcpuid, vcpu_count: u32) -> HvReturn;
    fn hv_vcpu_read_register(vcpu: HvVcpuid, reg: u32, value: *mut u64) -> HvReturn;
    fn hv_vcpu_write_register(vcpu: HvVcpuid, reg: u32, value: u64) -> HvReturn;
    fn hv_vcpu_enable_native_msr(vcpu: HvVcpuid, msr: u32, enable: bool) -> HvReturn;
    fn hv_vmx_vcpu_read_vmcs(vcpu: HvVcpuid, field: u32, value: *mut u64) -> HvReturn;
    fn hv_vmx_vcpu_write_vmcs(vcpu: HvVcpuid, field: u32, value: u64) -> HvReturn;
    fn hv_vmx_read_capability(field: u32, value: *mut u64) -> HvReturn;
    fn hv_vcpu_read_fpstate(vcpu: HvVcpuid, buffer: *mut std::ffi::c_void, size: usize) -> HvReturn;
    fn hv_vcpu_write_fpstate(vcpu: HvVcpuid, buffer: *const std::ffi::c_void, size: usize) -> HvReturn;
}

// Memory protection flags for hv_vm_map.
const HV_MEMORY_READ: u64 = 1 << 0;
const HV_MEMORY_WRITE: u64 = 1 << 1;
const HV_MEMORY_EXEC: u64 = 1 << 2;

// hv_x86_reg_t: general-purpose registers and RIP/RFLAGS.
const HV_X86_RIP: u32 = 0;
const HV_X86_RFLAGS: u32 = 1;
const HV_X86_RAX: u32 = 2;
const HV_X86_RCX: u32 = 3;
const HV_X86_RDX: u32 = 4;
const HV_X86_RBX: u32 = 5;
const HV_X86_RSI: u32 = 6;
const HV_X86_RDI: u32 = 7;
const HV_X86_RSP: u32 = 8;
const HV_X86_RBP: u32 = 9;
const HV_X86_R8: u32 = 10; // R8..R15 = 10..17
const HV_X86_TPR: u32 = 49; // the TPR shadow (virtual-APIC page)
const HV_X86_XCR0: u32 = 50; // last of hv_x86_reg_t, after CR/DR/TPR

// hv_vmx_capability_t.
const HV_VMX_CAP_PINBASED: u32 = 0;
const HV_VMX_CAP_PROCBASED: u32 = 1;
const HV_VMX_CAP_PROCBASED2: u32 = 2;
const HV_VMX_CAP_ENTRY: u32 = 3;
const HV_VMX_CAP_EXIT: u32 = 4;

// ---------------------------------------------------------------------------
// VMCS field encodings (Intel SDM).
// ---------------------------------------------------------------------------

const VMCS_PIN_BASED_CTLS: u32 = 0x4000;
const VMCS_PRI_PROC_BASED_CTLS: u32 = 0x4002;
const VMCS_EXCEPTION_BITMAP: u32 = 0x4004;
const VMCS_EXIT_CTLS: u32 = 0x400C;
const VMCS_ENTRY_CTLS: u32 = 0x4012;
const VMCS_ENTRY_INTR_INFO: u32 = 0x4016;
const VMCS_ENTRY_EXCEPTION_ERROR: u32 = 0x4018;
const VMCS_ENTRY_INST_LENGTH: u32 = 0x401A;
const VMCS_SEC_PROC_BASED_CTLS: u32 = 0x401E;
const VMCS_TPR_THRESHOLD: u32 = 0x401C;

const VMCS_TSC_OFFSET: u32 = 0x2010;
const VMCS_EXIT_REASON: u32 = 0x4402;
const VMCS_EXIT_INSTRUCTION_LENGTH: u32 = 0x440C;
const VMCS_EXIT_INTR_INFO: u32 = 0x4404;
const VMCS_EXIT_INTR_ERROR: u32 = 0x4406;
const VMCS_IDT_VECTORING_INFO: u32 = 0x4408;
const VMCS_IDT_VECTORING_ERROR: u32 = 0x440A;
const VMCS_EXIT_QUALIFICATION: u32 = 0x6400;
const VMCS_GUEST_PHYSICAL_ADDRESS: u32 = 0x2400;

// Guest state (selectors, limits, access rights, bases).
const VMCS_GUEST_ES: u32 = 0x800;
const VMCS_GUEST_CS: u32 = 0x802;
const VMCS_GUEST_SS: u32 = 0x804;
const VMCS_GUEST_DS: u32 = 0x806;
const VMCS_GUEST_FS: u32 = 0x808;
const VMCS_GUEST_GS: u32 = 0x80A;
const VMCS_GUEST_LDTR: u32 = 0x80C;
const VMCS_GUEST_TR: u32 = 0x80E;

const VMCS_GUEST_IA32_EFER: u32 = 0x2806;

const VMCS_GUEST_ES_LIMIT: u32 = 0x4800;
const VMCS_GUEST_CS_LIMIT: u32 = 0x4802;
const VMCS_GUEST_SS_LIMIT: u32 = 0x4804;
const VMCS_GUEST_DS_LIMIT: u32 = 0x4806;
const VMCS_GUEST_FS_LIMIT: u32 = 0x4808;
const VMCS_GUEST_GS_LIMIT: u32 = 0x480A;
const VMCS_GUEST_LDTR_LIMIT: u32 = 0x480C;
const VMCS_GUEST_TR_LIMIT: u32 = 0x480E;
const VMCS_GUEST_GDTR_LIMIT: u32 = 0x4810;
const VMCS_GUEST_IDTR_LIMIT: u32 = 0x4812;

const VMCS_GUEST_ES_AR: u32 = 0x4814;
const VMCS_GUEST_CS_AR: u32 = 0x4816;
const VMCS_GUEST_SS_AR: u32 = 0x4818;
const VMCS_GUEST_DS_AR: u32 = 0x481A;
const VMCS_GUEST_FS_AR: u32 = 0x481C;
const VMCS_GUEST_GS_AR: u32 = 0x481E;
const VMCS_GUEST_LDTR_AR: u32 = 0x4820;
const VMCS_GUEST_TR_AR: u32 = 0x4822;
const VMCS_GUEST_INTERRUPTIBILITY: u32 = 0x4824;
const VMCS_GUEST_ACTIVITY_STATE: u32 = 0x4826;

const VMCS_CR0_MASK: u32 = 0x6000;
const VMCS_CR4_MASK: u32 = 0x6002;
const VMCS_CR0_SHADOW: u32 = 0x6004;
const VMCS_CR4_SHADOW: u32 = 0x6006;

const VMCS_GUEST_CR0: u32 = 0x6800;
const VMCS_GUEST_CR3: u32 = 0x6802;
const VMCS_GUEST_CR4: u32 = 0x6804;
const VMCS_GUEST_ES_BASE: u32 = 0x6806;
const VMCS_GUEST_CS_BASE: u32 = 0x6808;
const VMCS_GUEST_SS_BASE: u32 = 0x680A;
const VMCS_GUEST_DS_BASE: u32 = 0x680C;
const VMCS_GUEST_FS_BASE: u32 = 0x680E;
const VMCS_GUEST_GS_BASE: u32 = 0x6810;
const VMCS_GUEST_LDTR_BASE: u32 = 0x6812;
const VMCS_GUEST_TR_BASE: u32 = 0x6814;
const VMCS_GUEST_GDTR_BASE: u32 = 0x6816;
const VMCS_GUEST_IDTR_BASE: u32 = 0x6818;
const VMCS_GUEST_DR7: u32 = 0x681A;

// Pin-based controls.
const PIN_EXTINT_EXITING: u32 = 1 << 0;
const PIN_NMI_EXITING: u32 = 1 << 3;

// Primary processor-based controls.
const CPU_INTR_WINDOW_EXITING: u32 = 1 << 2;
const CPU_HLT_EXITING: u32 = 1 << 7;
const CPU_CR8_LOAD_EXITING: u32 = 1 << 19;
const CPU_CR8_STORE_EXITING: u32 = 1 << 20;
const CPU_TPR_SHADOW: u32 = 1 << 21;
const CPU_UNCOND_IO_EXITING: u32 = 1 << 24;
const CPU_ACTIVATE_SECONDARY: u32 = 1 << 31;

// Secondary processor-based controls.
const CPU2_ENABLE_EPT: u32 = 1 << 1;
const CPU2_ENABLE_RDTSCP: u32 = 1 << 3;
const CPU2_UNRESTRICTED_GUEST: u32 = 1 << 7;

// VM-entry controls.
const ENTRY_GUEST_IA32E: u32 = 1 << 9;
const ENTRY_LOAD_EFER: u32 = 1 << 15;

// VM-exit controls.
const EXIT_HOST_IA32E: u32 = 1 << 9;
const EXIT_SAVE_EFER: u32 = 1 << 20;
const EXIT_LOAD_EFER: u32 = 1 << 21;

// Basic exit reasons.
const EXIT_EXCEPTION: u64 = 0;
const EXIT_EXT_INTR: u64 = 1;
const EXIT_TRIPLE_FAULT: u64 = 2;
const EXIT_INTR_WINDOW: u64 = 7;
const EXIT_CPUID: u64 = 10;
const EXIT_HLT: u64 = 12;
const EXIT_CR_ACCESS: u64 = 28;
const EXIT_IO: u64 = 30;
const EXIT_TPR_BELOW_THRESHOLD: u64 = 43;
const EXIT_RDMSR: u64 = 31;
const EXIT_WRMSR: u64 = 32;
const EXIT_EPT_VIOLATION: u64 = 48;
const EXIT_EPT_MISCONFIG: u64 = 49;
const EXIT_WBINVD: u64 = 54;
const EXIT_XSETBV: u64 = 55;

// Interruptibility-state blocking bits.
const INT_BLOCK_STI: u64 = 1 << 0;
const INT_BLOCK_MOVSS: u64 = 1 << 1;
const INT_BLOCK_NMI: u64 = 1 << 3;
/// VM-entry interruption information: valid NMI (type 2, vector 2).
const NMI_ENTRY: u64 = (1 << 31) | (2 << 8) | 2;

const RFLAGS_IF: u64 = 1 << 9;
const RFLAGS_DF: u64 = 1 << 10;
const EFER_LME: u64 = 1 << 8;
const EFER_LMA: u64 = 1 << 10;

/// VM-entry interruption-information for an external interrupt: valid,
/// type 0 (external), with the vector in the low byte.
fn ext_int_entry(vector: u8) -> u64 {
    (1 << 31) | (vector as u64)
}

/// Hardware-exception entry for a #GP (vector 13) that delivers an error
/// code of 0.
const GP_FAULT_ENTRY: u64 = (1 << 31) | (1 << 11) | (3 << 8) | 13;

/// MSRs passed straight through to the hardware, so the guest reads and
/// writes them without a VM exit. IA32_EFER is deliberately left out: this
/// backend traps it to keep the VM-entry "IA-32e mode guest" control in
/// step with EFER.LME across the switch to long mode.
const NATIVE_MSRS: &[u32] = &[
    0x174,        // IA32_SYSENTER_CS
    0x175,        // IA32_SYSENTER_ESP
    0x176,        // IA32_SYSENTER_EIP
    0xC000_0081,  // STAR
    0xC000_0082,  // LSTAR
    0xC000_0083,  // CSTAR
    0xC000_0084,  // SF_MASK
    0xC000_0100,  // FS_BASE
    0xC000_0101,  // GS_BASE
    0xC000_0102,  // KERNEL_GS_BASE
    0xC000_0103,  // TSC_AUX
    0x10,         // TSC
];

// ---------------------------------------------------------------------------

fn cap2ctrl(cap: u64, desired: u32) -> u32 {
    // Low 32 bits: controls that must be 1. High 32 bits: controls that may
    // be 1.
    (desired | cap as u32) & (cap >> 32) as u32
}

fn read_cap(field: u32) -> Result<u64> {
    let mut v = 0u64;
    let r = unsafe { hv_vmx_read_capability(field, &mut v) };
    if r != HV_SUCCESS {
        return Err(VmmError::Backend(format!(
            "hv_vmx_read_capability({field}) failed: {r:#x}"
        )));
    }
    Ok(v)
}

pub fn probe() -> std::result::Result<(), String> {
    // kern.hv_support is 1 when the CPU and OS support Hypervisor.framework.
    let mut supported: i32 = 0;
    let mut len = std::mem::size_of::<i32>();
    let name = c"kern.hv_support";
    let r = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            &mut supported as *mut i32 as *mut std::ffi::c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if r != 0 {
        return Err("kern.hv_support is unavailable (no Hypervisor.framework)".into());
    }
    if supported == 0 {
        return Err("the CPU or macOS does not support Hypervisor.framework".into());
    }
    Ok(())
}

/// The process-wide VM. Hypervisor.framework allows one per task, so (like
/// WHP) CardBox runs one virtual machine per process.
struct Vm {
    mem: Arc<GuestMemory>,
    /// Guest memory has been mapped (by the first vCPU created).
    memory_mapped: Mutex<bool>,
    /// Where each region is mapped, guarded for the movable BARs.
    mapped: Mutex<Vec<Option<u64>>>,
    mem_generation: AtomicU64,
    /// Hyper-V enlightenments shared by all processors (None: turned off).
    hv: Option<Mutex<hyperv::Partition>>,
}

static VM_LIVE: AtomicBool = AtomicBool::new(false);

impl Vm {
    fn map_region(r: &Region, gpa: u64) -> Result<()> {
        // Read-only regions (the UEFI flash) fault on writes, which then go
        // to their device, as with KVM_MEM_READONLY.
        let flags = if r.read_only {
            HV_MEMORY_READ | HV_MEMORY_EXEC
        } else {
            HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC
        };
        let rc = unsafe { hv_vm_map(r.host_ptr() as *mut _, gpa, r.size as usize, flags) };
        if rc != HV_SUCCESS {
            return Err(VmmError::Backend(format!(
                "hv_vm_map(gpa {gpa:#x}, size {:#x}) failed: {rc:#x}",
                r.size
            )));
        }
        log::trace!(
            "HVF mapped region gpa {gpa:#x} size {:#x} uva {:p} ro {}",
            r.size,
            r.host_ptr(),
            r.read_only
        );
        Ok(())
    }

    /// Follows movable regions (PCI BARs) the guest has moved.
    fn sync_memory(&self) -> Result<()> {
        let generation = self.mem.generation();
        if generation == self.mem_generation.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut mapped = self.mapped.lock().unwrap();
        for (i, r) in self.mem.regions().iter().enumerate() {
            let now = r.gpa();
            if now == mapped[i] {
                continue;
            }
            if let Some(old) = mapped[i].take() {
                let rc = unsafe { hv_vm_unmap(old, r.size as usize) };
                if rc != HV_SUCCESS {
                    return Err(VmmError::Backend(format!("hv_vm_unmap failed: {rc:#x}")));
                }
            }
            if let Some(gpa) = now {
                Self::map_region(r, gpa)?;
                mapped[i] = Some(gpa);
            }
        }
        self.mem_generation.store(generation, Ordering::Release);
        Ok(())
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        unsafe {
            let _ = hv_vm_destroy();
        }
        VM_LIVE.store(false, Ordering::SeqCst);
    }
}

/// Shared with the kicker so it can interrupt the run from another thread.
/// The vCPU id is published once the owning thread has created it.
struct KickSlot {
    id: AtomicU32,
    live: AtomicBool,
}

pub struct HvfVcpu {
    vm: Arc<Vm>,
    mem: Arc<GuestMemory>,
    /// Processor number and APIC ID; 0 is the bootstrap processor.
    index: u32,
    /// Processors in the machine.
    cpus: u32,
    /// An application processor has received its startup IPI (the
    /// bootstrap processor always runs).
    started: bool,
    /// All the local APICs, for the I/O APIC.
    apic_bus: Option<Arc<lapic::Bus>>,
    /// The Hypervisor.framework vCPU id, created lazily on the run thread.
    id: Option<HvVcpuid>,
    kick: Arc<KickSlot>,
    /// Boot state stored by `set_boot_state`, applied on the run thread.
    boot: Option<BootState>,
    stats: Stats,
    /// Diagnostic port-I/O histogram, filled only when CB_HVF_IOHIST is set.
    io_hist: std::collections::HashMap<u16, u64>,
    /// The same for MSR accesses (number, write).
    msr_hist: std::collections::HashMap<(u32, bool), u64>,
    /// CB_HVF_IOHIST is set (read once: it is checked on hot paths).
    hist_on: bool,
    /// CR8 goes to the TPR shadow without exits (see `setup_vmcs`).
    tpr_shadow: bool,
    /// CB_HVF_SAMPLE is set (read once: it is checked on every exit).
    sample_on: bool,
    /// Diagnostic sampling (CB_HVF_SAMPLE): when the next sample is due.
    sample_at: Option<std::time::Instant>,
    /// The local APIC, emulated here (see `lapic`); None runs PIC-only
    /// (CARDBOX_HVF_APIC=0).
    lapic: Option<Arc<lapic::Lapic>>,
}

/// Seconds since the first call, for the diagnostic I/O trace.
fn trace_clock() -> f64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_secs_f64()
}

/// Diagnostics (CB_HVF_IOTRACE=SECONDS): log every port access and injected
/// interrupt, with a timestamp, for a quarter of a second from SECONDS after
/// the start.
fn io_trace_on() -> bool {
    static AT: std::sync::OnceLock<Option<f64>> = std::sync::OnceLock::new();
    let at = AT.get_or_init(|| std::env::var("CB_HVF_IOTRACE").ok()?.parse().ok());
    at.is_some_and(|at| (at..at + 0.25).contains(&trace_clock()))
}

// SAFETY: the vCPU id is only used from its owning run thread; the kick slot
// is atomic and the shared VM is Send+Sync by construction.
unsafe impl Send for HvfVcpu {}

#[derive(Default, Debug)]
struct Stats {
    exits: u64,
    io: u64,
    string_io: u64,
    halt: u64,
    cpuid: u64,
    msr: u64,
    mmio: u64,
    injected: u64,
    intr_window: u64,
}

impl HvfVcpu {
    pub fn create(mem: Arc<GuestMemory>, count: u32) -> Result<Vec<Self>> {
        probe().map_err(VmmError::HwUnavailable)?;
        // The backend is incomplete (no MMIO instruction emulator yet), so it
        // is opt-in: without the flag it reports unavailable and Accel::Auto
        // falls back to the interpreter. `--accel hw` with the flag forces it.
        if std::env::var("CARDBOX_HVF").is_err() {
            return Err(VmmError::HwUnavailable(
                "the HVF backend is experimental; set CARDBOX_HVF=1 to try it".into(),
            ));
        }
        let apic = std::env::var("CARDBOX_HVF_APIC").map_or(true, |v| v != "0");
        // Several processors talk through their local APICs.
        let count = if apic { count.clamp(1, 32) } else { 1 };
        if VM_LIVE.swap(true, Ordering::SeqCst) {
            return Err(VmmError::HwUnavailable(
                "another Hypervisor.framework VM is already running in this process".into(),
            ));
        }
        let rc = unsafe { hv_vm_create(0) };
        if rc != HV_SUCCESS {
            VM_LIVE.store(false, Ordering::SeqCst);
            // HV_DENIED (0xfae94007): the executable lacks the hypervisor
            // entitlement.
            let hint = if rc == 0xfae9_4007 {
                " (the executable needs the com.apple.security.hypervisor entitlement)"
            } else {
                ""
            };
            return Err(VmmError::HwUnavailable(format!(
                "hv_vm_create failed: {rc:#x}{hint}"
            )));
        }
        // Memory is mapped lazily on the run thread (see `ensure_created`),
        // after the vCPU exists, which some Hypervisor.framework versions
        // need for the EPT to take the mappings.
        let vm = Arc::new(Vm {
            memory_mapped: Mutex::new(false),
            hv: std::env::var("CARDBOX_HVF_HYPERV")
                .map_or(true, |v| v != "0")
                .then(|| Mutex::new(hyperv::Partition::default())),
            mapped: Mutex::new(mem.regions().iter().map(|r| r.gpa()).collect()),
            mem_generation: AtomicU64::new(mem.generation()),
            mem: mem.clone(),
        });
        let kicks: Vec<Arc<KickSlot>> = (0..count)
            .map(|_| {
                Arc::new(KickSlot {
                    id: AtomicU32::new(0),
                    live: AtomicBool::new(false),
                })
            })
            .collect();
        let bus = apic.then(|| lapic::Bus::new(&kicks));
        let hist_on = std::env::var_os("CB_HVF_IOHIST").is_some();
        Ok(kicks
            .into_iter()
            .enumerate()
            .map(|(i, kick)| HvfVcpu {
                vm: vm.clone(),
                mem: mem.clone(),
                index: i as u32,
                cpus: count,
                started: i == 0,
                lapic: bus.as_ref().map(|b| b.cpu(i)),
                apic_bus: bus.clone(),
                id: None,
                kick,
                boot: None,
                stats: Stats::default(),
                io_hist: std::collections::HashMap::new(),
                msr_hist: std::collections::HashMap::new(),
                hist_on,
                tpr_shadow: false,
                sample_on: std::env::var_os("CB_HVF_SAMPLE").is_some(),
                sample_at: None,
            })
            .collect())
    }

    fn id(&self) -> HvVcpuid {
        self.id.expect("vCPU used before it was created")
    }

    fn vmread(&self, field: u32) -> Result<u64> {
        let mut v = 0u64;
        let r = unsafe { hv_vmx_vcpu_read_vmcs(self.id(), field, &mut v) };
        if r != HV_SUCCESS {
            return Err(VmmError::Backend(format!(
                "hv_vmx_vcpu_read_vmcs({field:#x}) failed: {r:#x}"
            )));
        }
        Ok(v)
    }

    fn vmwrite(&self, field: u32, value: u64) -> Result<()> {
        let r = unsafe { hv_vmx_vcpu_write_vmcs(self.id(), field, value) };
        if r != HV_SUCCESS {
            return Err(VmmError::Backend(format!(
                "hv_vmx_vcpu_write_vmcs({field:#x}, {value:#x}) failed: {r:#x}"
            )));
        }
        Ok(())
    }

    fn reg(&self, reg: u32) -> Result<u64> {
        let mut v = 0u64;
        let r = unsafe { hv_vcpu_read_register(self.id(), reg, &mut v) };
        if r != HV_SUCCESS {
            return Err(VmmError::Backend(format!(
                "hv_vcpu_read_register({reg}) failed: {r:#x}"
            )));
        }
        Ok(v)
    }

    fn set_reg(&self, reg: u32, value: u64) -> Result<()> {
        let r = unsafe { hv_vcpu_write_register(self.id(), reg, value) };
        if r != HV_SUCCESS {
            return Err(VmmError::Backend(format!(
                "hv_vcpu_write_register({reg}, {value:#x}) failed: {r:#x}"
            )));
        }
        Ok(())
    }

    /// Creates the Hypervisor.framework vCPU on the current (run) thread and
    /// sets up the VMCS controls and the initial guest state.
    fn ensure_created(&mut self) -> Result<()> {
        if self.id.is_some() {
            return Ok(());
        }
        let mut id: HvVcpuid = 0;
        let rc = unsafe { hv_vcpu_create(&mut id, 0) };
        if rc != HV_SUCCESS {
            return Err(VmmError::Backend(format!(
                "hv_vcpu_create failed: {rc:#x}"
            )));
        }
        self.id = Some(id);
        for &msr in NATIVE_MSRS {
            unsafe {
                let _ = hv_vcpu_enable_native_msr(id, msr, true);
            }
        }
        // Spectre controls: Windows writes them on every kernel entry, so a
        // trap each time would slow it to a crawl. Native when the host allows.
        for msr in [0x48u32, 0x49] {
            let rc = unsafe { hv_vcpu_enable_native_msr(id, msr, true) };
            if rc != HV_SUCCESS {
                log::warn!("HVF: MSR {msr:#x} cannot be native ({rc:#x})");
            }
        }
        // Map guest memory now, on the run thread, after a vCPU exists;
        // once for the VM, by whichever processor comes first.
        {
            let mut done = self.vm.memory_mapped.lock().unwrap_or_else(|e| e.into_inner());
            if !*done {
                for r in self.mem.regions() {
                    if let Some(gpa) = r.gpa() {
                        Vm::map_region(r, gpa)?;
                    }
                }
                *done = true;
            }
        }
        self.setup_vmcs()?;
        let boot = self.boot.take().unwrap_or_else(BootState::reset);
        self.apply_boot_state(&boot)?;
        self.kick.id.store(id, Ordering::SeqCst);
        self.kick.live.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn setup_vmcs(&mut self) -> Result<()> {
        // Read-modify-write every control field: Hypervisor.framework has
        // already set up EPT, the EPT pointer and the unrestricted guest, so
        // add only the exits CardBox needs and keep everything else it
        // configured. Writing a field from scratch would drop bits it relies
        // on, leaving the EPT empty.
        let add = |cur: u64, cap: u64, bits: u32| cap2ctrl(cap, cur as u32 | bits) as u64;

        // Hypervisor.framework's defaults already carry what CardBox needs in
        // the pin, secondary, entry and exit controls (external-interrupt and
        // NMI exiting, EPT, unrestricted guest, load/save EFER, host 64-bit),
        // and it manages the EPT pointer tied to the secondary controls.
        // Writing those fields back disturbs its EPT, so only the primary
        // controls are changed, to add HLT and I/O exiting.
        let proc1 = self.vmread(VMCS_PRI_PROC_BASED_CTLS)?;
        let cap = read_cap(HV_VMX_CAP_PROCBASED)?;
        let mut want = proc1 as u32 | CPU_HLT_EXITING | CPU_UNCOND_IO_EXITING | CPU_ACTIVATE_SECONDARY;
        // Windows x64 keeps its IRQL in CR8 and changes it all the time: with
        // the TPR shadow those moves stay in the guest instead of exiting
        // (one exit each, the bulk of them, otherwise). CARDBOX_HVF_TPR=0
        // keeps the exits.
        let shadow = self.lapic.is_some()
            && std::env::var("CARDBOX_HVF_TPR").map_or(true, |v| v != "0")
            && (cap >> 32) as u32 & CPU_TPR_SHADOW != 0
            && cap as u32 & (CPU_CR8_LOAD_EXITING | CPU_CR8_STORE_EXITING) == 0;
        if shadow {
            want = (want | CPU_TPR_SHADOW) & !(CPU_CR8_LOAD_EXITING | CPU_CR8_STORE_EXITING);
        }
        self.vmwrite(VMCS_PRI_PROC_BASED_CTLS, cap2ctrl(cap, want) as u64)?;
        self.tpr_shadow = shadow
            && self.vmread(VMCS_PRI_PROC_BASED_CTLS)? as u32 & CPU_TPR_SHADOW != 0;
        if self.tpr_shadow {
            self.vmwrite(VMCS_TPR_THRESHOLD, 0)?;
        }

        // Enable RDTSCP in the secondary controls: otherwise the instruction
        // faults with #UD in the guest, and Linux executes it very early (the
        // TSC read used by migration/stop-machine threads), panicking at about
        // 0.1 s. Read-modify-write so Hypervisor.framework's own secondary bits
        // (EPT, unrestricted guest) and its EPT pointer are preserved.
        let proc2 = self.vmread(VMCS_SEC_PROC_BASED_CTLS)?;
        self.vmwrite(
            VMCS_SEC_PROC_BASED_CTLS,
            add(proc2, read_cap(HV_VMX_CAP_PROCBASED2)?, CPU2_ENABLE_RDTSCP),
        )?;

        // Do not intercept guest exceptions: the guest handles its own.
        // CB_HVF_EXC (diagnostics) traps all but #PF, logs and re-injects them.
        let trace = std::env::var_os("CB_HVF_EXC").is_some();
        self.vmwrite(VMCS_EXCEPTION_BITMAP, if trace { !(1u64 << 14) & 0xFFFF_FFFF } else { 0 })?;
        // Hypervisor.framework manages the VMCS link pointer itself and
        // rejects a write to it, so leave it alone.

        // CR0/CR4: VMX forces the guest's real CR0.NE and CR4.VMXE on, so the
        // VMM owns just those bits (guest/host mask) and hides them behind the
        // read shadow. Everything else — above all CR0.PE and CR0.PG for the
        // switch to protected and long mode — is left to the guest (which the
        // unrestricted guest allows), so those writes do not exit. Seed the read
        // shadows with the values the guest expects (NE on, VMXE off): a
        // mov-to-CR only exits when it writes an owned bit to a value different
        // from the shadow, so matching the shadow keeps Linux's own CR0 (NE=1)
        // and CR4 (VMXE=0) writes from faulting. handle_cr_access() covers the
        // rest.
        self.vmwrite(VMCS_CR0_MASK, 0x20 /* NE */)?;
        self.vmwrite(VMCS_CR0_SHADOW, 0x20 /* NE on, as the guest sees it */)?;
        self.vmwrite(VMCS_CR4_MASK, 0x2000 /* VMXE */)?;
        self.vmwrite(VMCS_CR4_SHADOW, 0 /* VMXE off, as the guest sees it */)?;
        Ok(())
    }

    /// Writes one segment's selector, base, limit and access rights.
    fn set_segment(
        &self,
        sel_f: u32,
        base_f: u32,
        limit_f: u32,
        ar_f: u32,
        selector: u16,
        base: u64,
        limit: u32,
        ar: u32,
    ) -> Result<()> {
        self.vmwrite(sel_f, selector as u64)?;
        self.vmwrite(base_f, base)?;
        self.vmwrite(limit_f, limit as u64)?;
        self.vmwrite(ar_f, ar as u64)
    }

    fn apply_boot_state(&mut self, s: &BootState) -> Result<()> {
        // Real mode: data AR 0x93, code AR 0x9B, base = selector << 4.
        self.set_segment(
            VMCS_GUEST_CS,
            VMCS_GUEST_CS_BASE,
            VMCS_GUEST_CS_LIMIT,
            VMCS_GUEST_CS_AR,
            s.cs,
            s.cs_base as u64,
            0xFFFF,
            0x9B,
        )?;
        for (sel_f, base_f, limit_f, ar_f, sel) in [
            (VMCS_GUEST_DS, VMCS_GUEST_DS_BASE, VMCS_GUEST_DS_LIMIT, VMCS_GUEST_DS_AR, s.ds),
            (VMCS_GUEST_ES, VMCS_GUEST_ES_BASE, VMCS_GUEST_ES_LIMIT, VMCS_GUEST_ES_AR, s.es),
            (VMCS_GUEST_SS, VMCS_GUEST_SS_BASE, VMCS_GUEST_SS_LIMIT, VMCS_GUEST_SS_AR, s.ss),
            (VMCS_GUEST_FS, VMCS_GUEST_FS_BASE, VMCS_GUEST_FS_LIMIT, VMCS_GUEST_FS_AR, 0),
            (VMCS_GUEST_GS, VMCS_GUEST_GS_BASE, VMCS_GUEST_GS_LIMIT, VMCS_GUEST_GS_AR, 0),
        ] {
            self.set_segment(sel_f, base_f, limit_f, ar_f, sel, (sel as u64) << 4, 0xFFFF, 0x93)?;
        }
        // LDTR unusable; TR a usable 16-bit busy TSS (VMX requires it).
        self.set_segment(
            VMCS_GUEST_LDTR,
            VMCS_GUEST_LDTR_BASE,
            VMCS_GUEST_LDTR_LIMIT,
            VMCS_GUEST_LDTR_AR,
            0,
            0,
            0xFFFF,
            0x1_0000,
        )?;
        self.set_segment(
            VMCS_GUEST_TR,
            VMCS_GUEST_TR_BASE,
            VMCS_GUEST_TR_LIMIT,
            VMCS_GUEST_TR_AR,
            0,
            0,
            0xFFFF,
            0x8B,
        )?;
        self.vmwrite(VMCS_GUEST_GDTR_BASE, 0)?;
        self.vmwrite(VMCS_GUEST_GDTR_LIMIT, 0xFFFF)?;
        self.vmwrite(VMCS_GUEST_IDTR_BASE, 0)?;
        self.vmwrite(VMCS_GUEST_IDTR_LIMIT, 0xFFFF)?;

        self.vmwrite(VMCS_GUEST_CR0, 0x20)?; // NE
        self.vmwrite(VMCS_CR0_SHADOW, 0x20)?; // guest reads NE=1, writes it back unchanged
        self.vmwrite(VMCS_GUEST_CR3, 0)?;
        self.vmwrite(VMCS_GUEST_CR4, 0x2000)?; // VMXE
        self.vmwrite(VMCS_CR4_SHADOW, 0)?;
        self.vmwrite(VMCS_GUEST_IA32_EFER, 0)?;
        self.vmwrite(VMCS_GUEST_DR7, 0x400)?;
        self.vmwrite(VMCS_GUEST_INTERRUPTIBILITY, 0)?;
        self.vmwrite(VMCS_GUEST_ACTIVITY_STATE, 0)?;
        self.sync_entry_long_mode()?;

        self.set_reg(HV_X86_RIP, s.ip as u64)?;
        self.set_reg(HV_X86_RSP, s.sp as u64)?;
        self.set_reg(HV_X86_RDX, s.dx as u64)?;
        self.set_reg(HV_X86_RFLAGS, 0x2)?;
        for r in [
            HV_X86_RAX, HV_X86_RBX, HV_X86_RCX, HV_X86_RSI, HV_X86_RDI, HV_X86_RBP,
        ] {
            self.set_reg(r, 0)?;
        }
        self.reset_fpu();
        Ok(())
    }

    /// Before an entry: the TPR shadow takes the APIC's task priority (which
    /// an APIC register write may have changed), and the threshold makes the
    /// guest exit when it lowers it below an interrupt that waits for that.
    fn push_tpr(&self) -> Result<()> {
        let Some(apic) = self.lapic.as_ref().filter(|_| self.tpr_shadow) else {
            return Ok(());
        };
        let tpr = apic.tpr();
        self.set_reg(HV_X86_TPR, tpr as u64)?;
        let class = apic.blocked_class().map_or(0, |c| c.min((tpr >> 4) as u8));
        self.vmwrite(VMCS_TPR_THRESHOLD, class as u64)
    }

    /// After an exit: the guest's CR8 moves landed in the TPR shadow.
    fn pull_tpr(&self) -> Result<()> {
        if let Some(apic) = self.lapic.as_ref().filter(|_| self.tpr_shadow) {
            apic.set_tpr(self.reg(HV_X86_TPR)? as u32);
        }
        Ok(())
    }

    /// An application processor starts, after INIT and a startup IPI, in
    /// real mode at `page` << 12 (CS = page << 8, IP = 0).
    fn start_at(&mut self, page: u8) -> Result<()> {
        let cs = (page as u16) << 8;
        let state = BootState {
            cs,
            cs_base: (cs as u32) << 4,
            ..Default::default()
        };
        self.vmwrite(VMCS_ENTRY_INTR_INFO, 0)?;
        self.apply_boot_state(&state)?;
        self.started = true;
        log::debug!("HVF: processor {} started at {:#x}", self.index, (cs as u32) << 4);
        Ok(())
    }

    /// Destroys the vCPU on its own thread (it is created again, waiting
    /// for a startup, if the processor runs again).
    fn destroy_vcpu(&mut self) {
        self.kick.live.store(false, Ordering::SeqCst);
        if let Some(id) = self.id.take() {
            unsafe {
                let _ = hv_vcpu_destroy(id);
            }
        }
        self.started = false;
    }

    /// Puts the FPU/SSE state in its power-on values. A new vCPU of
    /// Hypervisor.framework starts with it all zero: MXCSR 0 unmasks every
    /// SIMD exception, and with CR4.OSXMMEXCPT still clear an inexact SSE
    /// result then raises #UD (the Windows x64 boot loader dies on a divsd).
    fn reset_fpu(&self) {
        #[repr(C, align(64))]
        struct Area([u8; 4096]);
        let mut a = Area([0; 4096]);
        let size = [4096usize, 2048, 1024, 832, 576, 512].into_iter().find(|&n| {
            let rc = unsafe { hv_vcpu_read_fpstate(self.id(), a.0.as_mut_ptr().cast(), n) };
            rc == HV_SUCCESS
        });
        let Some(size) = size else {
            log::warn!("HVF: cannot read the FPU state");
            return;
        };
        a.0[..512].fill(0);
        a.0[0..2].copy_from_slice(&0x037Fu16.to_le_bytes()); // FCW
        a.0[24..28].copy_from_slice(&0x1F80u32.to_le_bytes()); // MXCSR
        a.0[28..32].copy_from_slice(&0xFFFFu32.to_le_bytes()); // MXCSR_MASK
        if size > 512 {
            a.0[512] |= 3; // XSTATE_BV: x87 and SSE state present
        }
        let rc = unsafe { hv_vcpu_write_fpstate(self.id(), a.0.as_ptr().cast(), size) };
        if rc != HV_SUCCESS {
            log::warn!("HVF: cannot write the FPU state ({rc:#x})");
        } else {
            log::debug!("HVF: FPU state reset ({size} bytes)");
        }
    }

    /// Keeps the VM-entry "IA-32e mode guest" control and EFER.LMA in step with
    /// the guest's real mode, so entry does not fail (reason 33) across the
    /// switch to long mode. Long mode is active exactly when paging is on and
    /// EFER.LME is set. EFER.LMA is read-only -- the CPU maintains it -- but the
    /// VMCS copy is not reliably refreshed from hardware (save-EFER does not
    /// bring the hardware bit back), so derive it here from CR0.PG and EFER.LME
    /// rather than trusting the saved LMA, and write it back so the entry check
    /// "IA-32e mode guest == EFER.LMA" holds. Called before every entry.
    fn sync_entry_long_mode(&self) -> Result<()> {
        let efer = self.vmread(VMCS_GUEST_IA32_EFER)?;
        let pg = self.vmread(VMCS_GUEST_CR0)? & (1 << 31) != 0;
        let long = pg && efer & EFER_LME != 0;
        let want = if long { efer | EFER_LMA } else { efer & !EFER_LMA };
        if want != efer {
            self.vmwrite(VMCS_GUEST_IA32_EFER, want)?;
        }
        let entry = self.vmread(VMCS_ENTRY_CTLS)? as u32;
        let entry = if long {
            entry | ENTRY_GUEST_IA32E
        } else {
            entry & !ENTRY_GUEST_IA32E
        };
        self.vmwrite(VMCS_ENTRY_CTLS, entry as u64)
    }

    /// Emulates a mov-to-CR0/CR4 that exited because it wrote a VMM-owned bit
    /// (CR0.NE or CR4.VMXE) to a value different from the read shadow. VMX keeps
    /// owned bits at their real value, so apply the write ourselves: force the
    /// owned bit on in the real register (VMX requires NE=1 and VMXE=1) and copy
    /// the guest's intended value into the read shadow, so later reads and
    /// writes agree and do not keep faulting. CR0.PG or CR4.PAE may change, so
    /// re-sync the long-mode entry control afterwards.
    fn handle_cr_access(&self) -> Result<()> {
        let q = self.vmread(VMCS_EXIT_QUALIFICATION)?;
        let cr = q & 0xF;
        let access = (q >> 4) & 0x3;
        let rip = self.reg(HV_X86_RIP)?;
        if let (8, 0 | 1) = (cr, access) {
            // CR8, the task priority in 64-bit mode (Windows x64 keeps its
            // IRQL there): it lives in the emulated local APIC.
            let reg = Self::gp_hv(((q >> 8) & 0xF) as u8);
            let apic = self.lapic.as_ref();
            if access == 0 {
                if let Some(a) = apic {
                    a.set_cr8(self.reg(reg)?);
                }
            } else {
                self.set_reg(reg, apic.map_or(0, |a| a.cr8()))?;
            }
            return self.advance_rip();
        }
        if access != 0 {
            return Err(VmmError::Backend(format!(
                "HVF: unsupported CR access (cr{cr}, type {access}) at rip {rip:#x}"
            )));
        }
        let value = self.reg(Self::gp_hv(((q >> 8) & 0xF) as u8))?;
        match cr {
            0 => {
                self.vmwrite(VMCS_GUEST_CR0, value | 0x20)?;
                self.vmwrite(VMCS_CR0_SHADOW, value)?;
            }
            4 => {
                self.vmwrite(VMCS_GUEST_CR4, value | 0x2000)?;
                self.vmwrite(VMCS_CR4_SHADOW, value)?;
            }
            _ => {
                return Err(VmmError::Backend(format!(
                    "HVF: unexpected CR{cr}-access exit at rip {rip:#x}"
                )));
            }
        }
        self.sync_entry_long_mode()?;
        self.advance_rip()
    }

    /// Diagnostics (CB_HVF_SAMPLE): every two seconds, log where the guest
    /// is running, to find a guest that spins or stalls without a failing
    /// exit (for example one writing to unmapped memory page by page).
    fn sample(&mut self, reason: u64) {
        let now = std::time::Instant::now();
        if self.sample_at.is_some_and(|t| now < t) {
            return;
        }
        self.sample_at = Some(now + std::time::Duration::from_secs(2));
        let g = |f: u32| self.vmread(f).unwrap_or(0);
        let r = |x: u32| self.reg(x).unwrap_or(0);
        let gpa = g(VMCS_GUEST_PHYSICAL_ADDRESS);
        log::warn!(
            "sample: cpu{} reason={reason} qual={:#x} gpa={gpa:#x} mapped={} rip={:#x} cs={:#x} cr0={:#x} \
             cr3={:#x} cr4={:#x} efer={:#x} rflags={:#x} rax={:#x} rcx={:#x} tpr={:#x} {:?}",
            self.index,
            g(VMCS_EXIT_QUALIFICATION),
            self.mem.is_mapped(gpa, 1),
            r(HV_X86_RIP),
            g(VMCS_GUEST_CS),
            g(VMCS_GUEST_CR0),
            g(VMCS_GUEST_CR3),
            g(VMCS_GUEST_CR4),
            g(VMCS_GUEST_IA32_EFER),
            r(HV_X86_RFLAGS),
            r(HV_X86_RAX),
            r(HV_X86_RCX),
            if self.tpr_shadow { r(HV_X86_TPR) } else { self.lapic.as_ref().map_or(0, |a| a.tpr() as u64) },
            self.stats
        );
        if !self.io_hist.is_empty() {
            let mut top: Vec<_> = self.io_hist.iter().map(|(p, n)| (*n, *p)).collect();
            top.sort_unstable_by(|a, b| b.cmp(a));
            let top: Vec<String> = top.iter().take(12).map(|(n, p)| format!("{p:#x}:{n}")).collect();
            log::warn!("sample: ports {}", top.join(" "));
        }
        if !self.msr_hist.is_empty() {
            let mut top: Vec<_> = self.msr_hist.iter().map(|(k, n)| (*n, *k)).collect();
            top.sort_unstable_by(|a, b| b.cmp(a));
            let top: Vec<String> = top
                .iter()
                .take(8)
                .map(|(n, (m, w))| format!("{}{m:#x}:{n}", if *w { "w" } else { "r" }))
                .collect();
            log::warn!("sample: msrs {}", top.join(" "));
        }
        let rip = r(HV_X86_RIP).wrapping_add(g(VMCS_GUEST_CS_BASE));
        let mut code = [0u8; 48];
        if self.read_linear(rip.wrapping_sub(32), &mut code).is_ok() {
            log::warn!("sample: code at rip-32: {code:02x?}");
        }
        let sp = r(HV_X86_RSP).wrapping_add(g(VMCS_GUEST_SS_BASE));
        let mut stack = [0u8; 32];
        if self.read_linear(sp, &mut stack).is_ok() {
            let ret = u32::from_le_bytes([stack[0], stack[1], stack[2], stack[3]]) as u64;
            let mut caller = [0u8; 96];
            let _ = self.read_linear(ret.wrapping_sub(64), &mut caller);
            log::warn!("sample: stack {stack:02x?} code at ret-64: {caller:02x?}");
        }
    }

    fn advance_rip(&self) -> Result<()> {
        let len = self.vmread(VMCS_EXIT_INSTRUCTION_LENGTH)?;
        let rip = self.reg(HV_X86_RIP)?;
        self.set_reg(HV_X86_RIP, rip.wrapping_add(len))
    }

    // ---- MMIO instruction emulation -------------------------------------
    //
    // Hypervisor.framework does not emulate the faulting instruction for us
    // (unlike KVM/WHP), so on an EPT violation to an unmapped address we read
    // the instruction at CS:RIP, decode the common load/store forms and route
    // the access through the device model.

    /// The x86 register number behind a 0..15 encoding index.
    fn gp_hv(index: u8) -> u32 {
        const M: [u32; 8] = [
            HV_X86_RAX, HV_X86_RCX, HV_X86_RDX, HV_X86_RBX, HV_X86_RSP, HV_X86_RBP, HV_X86_RSI,
            HV_X86_RDI,
        ];
        if index < 8 {
            M[index as usize]
        } else {
            HV_X86_R8 + (index as u32 - 8)
        }
    }

    /// Reads a general register at an operand size of 1/2/4/8 bytes. Without a
    /// REX prefix, 8-bit indices 4..7 are AH/CH/DH/BH (bits 8..15).
    fn gp_read(&self, index: u8, size: u8, rex: bool) -> Result<u64> {
        if size == 1 && !rex && (4..8).contains(&index) {
            let v = self.reg(Self::gp_hv(index - 4))?;
            return Ok((v >> 8) & 0xFF);
        }
        let v = self.reg(Self::gp_hv(index))?;
        Ok(match size {
            1 => v & 0xFF,
            2 => v & 0xFFFF,
            4 => v & 0xFFFF_FFFF,
            _ => v,
        })
    }

    /// Writes a general register at an operand size of 1/2/4/8 bytes. A 32-bit
    /// write zeroes the upper half, as on x86-64.
    fn gp_write(&self, index: u8, size: u8, rex: bool, value: u64) -> Result<()> {
        if size == 1 && !rex && (4..8).contains(&index) {
            let hv = Self::gp_hv(index - 4);
            let old = self.reg(hv)?;
            return self.set_reg(hv, (old & !0xFF00) | ((value & 0xFF) << 8));
        }
        let hv = Self::gp_hv(index);
        let new = match size {
            1 => (self.reg(hv)? & !0xFF) | (value & 0xFF),
            2 => (self.reg(hv)? & !0xFFFF) | (value & 0xFFFF),
            4 => value & 0xFFFF_FFFF,
            _ => value,
        };
        self.set_reg(hv, new)
    }

    /// Translates a guest linear address to a guest-physical one, walking the
    /// page tables when paging is on (identity otherwise).
    fn translate(&self, va: u64) -> Result<u64> {
        let cr0 = self.vmread(VMCS_GUEST_CR0)?;
        if cr0 & 0x8000_0000 == 0 {
            return Ok(va); // paging off: linear == physical
        }
        let cr3 = self.vmread(VMCS_GUEST_CR3)?;
        let cr4 = self.vmread(VMCS_GUEST_CR4)?;
        let efer = self.vmread(VMCS_GUEST_IA32_EFER)?;
        let pae = cr4 & 0x20 != 0;
        let lma = efer & EFER_LMA != 0;
        let rd64 = |addr: u64| -> u64 {
            let mut b = [0u8; 8];
            self.mem.read(addr, &mut b);
            u64::from_le_bytes(b)
        };
        let bad = || VmmError::Backend(format!("HVF: page fault translating {va:#x}"));
        const ADDR: u64 = 0x000F_FFFF_FFFF_F000;
        if lma {
            let e = rd64((cr3 & ADDR) + ((va >> 39) & 0x1FF) * 8);
            if e & 1 == 0 {
                return Err(bad());
            }
            let e = rd64((e & ADDR) + ((va >> 30) & 0x1FF) * 8);
            if e & 1 == 0 {
                return Err(bad());
            }
            if e & 0x80 != 0 {
                return Ok((e & 0x000F_FFFF_C000_0000) | (va & 0x3FFF_FFFF));
            }
            let e = rd64((e & ADDR) + ((va >> 21) & 0x1FF) * 8);
            if e & 1 == 0 {
                return Err(bad());
            }
            if e & 0x80 != 0 {
                return Ok((e & 0x000F_FFFF_FFE0_0000) | (va & 0x1F_FFFF));
            }
            let e = rd64((e & ADDR) + ((va >> 12) & 0x1FF) * 8);
            if e & 1 == 0 {
                return Err(bad());
            }
            Ok((e & ADDR) | (va & 0xFFF))
        } else if pae {
            let e = rd64((cr3 & 0xFFFF_FFE0) + ((va >> 30) & 3) * 8);
            if e & 1 == 0 {
                return Err(bad());
            }
            let e = rd64((e & ADDR) + ((va >> 21) & 0x1FF) * 8);
            if e & 1 == 0 {
                return Err(bad());
            }
            if e & 0x80 != 0 {
                return Ok((e & 0x000F_FFFF_FFE0_0000) | (va & 0x1F_FFFF));
            }
            let e = rd64((e & ADDR) + ((va >> 12) & 0x1FF) * 8);
            if e & 1 == 0 {
                return Err(bad());
            }
            Ok((e & ADDR) | (va & 0xFFF))
        } else {
            let rd32 = |addr: u64| -> u64 {
                let mut b = [0u8; 4];
                self.mem.read(addr, &mut b);
                u32::from_le_bytes(b) as u64
            };
            let e = rd32((cr3 & 0xFFFF_F000) + ((va >> 22) & 0x3FF) * 4);
            if e & 1 == 0 {
                return Err(bad());
            }
            if e & 0x80 != 0 && cr4 & 0x10 != 0 {
                // 4 MiB page (PSE); bits 20..13 of the entry are PA bits 39..32.
                return Ok(((e & 0xFFC0_0000) | ((e & 0x1FE000) << 19)) | (va & 0x3F_FFFF));
            }
            let e = rd32((e & 0xFFFF_F000) + ((va >> 12) & 0x3FF) * 4);
            if e & 1 == 0 {
                return Err(bad());
            }
            Ok((e & 0xFFFF_F000) | (va & 0xFFF))
        }
    }

    /// Reads `buf.len()` instruction bytes at a guest linear address, crossing
    /// page boundaries through the translation.
    fn read_linear(&self, linear: u64, buf: &mut [u8]) -> Result<()> {
        let mut done = 0;
        while done < buf.len() {
            let va = linear.wrapping_add(done as u64);
            let pa = self.translate(va)?;
            let off = (va & 0xFFF) as usize;
            let n = (buf.len() - done).min(0x1000 - off);
            self.mem.read(pa, &mut buf[done..done + n]);
            done += n;
        }
        Ok(())
    }

    /// Writes `buf.len()` bytes at a guest linear address, crossing page
    /// boundaries through the translation.
    fn write_linear(&self, linear: u64, buf: &[u8]) -> Result<()> {
        let mut done = 0;
        while done < buf.len() {
            let va = linear.wrapping_add(done as u64);
            let pa = self.translate(va)?;
            let off = (va & 0xFFF) as usize;
            let n = (buf.len() - done).min(0x1000 - off);
            self.mem.write(pa, &buf[done..done + n]);
            done += n;
        }
        Ok(())
    }

    fn emulate_mmio(&mut self, gpa: u64, io: &mut dyn IoHandler) -> Result<()> {
        let rip = self.reg(HV_X86_RIP)?;
        let cs_base = self.vmread(VMCS_GUEST_CS_BASE)?;
        let mut b = [0u8; 16];
        self.read_linear(cs_base.wrapping_add(rip), &mut b)?;

        let cs_ar = self.vmread(VMCS_GUEST_CS_AR)?;
        let efer = self.vmread(VMCS_GUEST_IA32_EFER)?;
        let long = efer & EFER_LMA != 0 && cs_ar & (1 << 13) != 0;
        let def_op = if long || cs_ar & (1 << 14) != 0 { 4u8 } else { 2 };
        let def_ad = if long {
            8u8
        } else if cs_ar & (1 << 14) != 0 {
            4
        } else {
            2
        };

        // Prefixes.
        let mut i = 0usize;
        let mut op66 = false;
        let mut ad67 = false;
        let mut rep = false;
        let mut seg: Option<u32> = None;
        loop {
            match b[i] {
                0x66 => op66 = true,
                0x67 => ad67 = true,
                0xF2 | 0xF3 => rep = true,
                0xF0 => {}
                0x2E => seg = Some(VMCS_GUEST_CS_BASE),
                0x36 => seg = Some(VMCS_GUEST_SS_BASE),
                0x3E => seg = Some(VMCS_GUEST_DS_BASE),
                0x26 => seg = Some(VMCS_GUEST_ES_BASE),
                0x64 => seg = Some(VMCS_GUEST_FS_BASE),
                0x65 => seg = Some(VMCS_GUEST_GS_BASE),
                _ => break,
            }
            i += 1;
        }
        let mut rex = 0u8;
        if long && (0x40..=0x4F).contains(&b[i]) {
            rex = b[i];
            i += 1;
        }
        let rex_w = rex & 8 != 0;
        let rex_r = (rex & 4 != 0) as u8;
        // REX.B/.X would extend the ModR/M r/m and SIB fields; the memory
        // operand is the known faulting GPA, so only REX.R (the reg field) and
        // REX.W (operand size) matter here.
        let has_rex = rex != 0;

        let opsize = if rex_w {
            8
        } else if op66 {
            if def_op == 4 {
                2
            } else {
                4
            }
        } else {
            def_op
        };
        let adsize = if ad67 {
            match def_ad {
                8 => 4,
                4 => 2,
                _ => 4,
            }
        } else {
            def_ad
        };

        // Opcode (one or two bytes).
        let op = b[i];
        i += 1;
        let (two, op2) = if op == 0x0F {
            let o = b[i];
            i += 1;
            (true, o)
        } else {
            (false, 0)
        };

        // String copy (MOVS): memory-to-memory with one side at this MMIO
        // address. It does not fit the register/immediate Op model below, so
        // handle it and return. SI/DI/CX are address-sized; a REP prefix
        // repeats CX times, the direction flag picks the step, and the source
        // honours a segment override (the destination is always ES:DI).
        if !two && (op == 0xA4 || op == 0xA5) {
            let sz = if op == 0xA4 { 1u8 } else { opsize };
            let n = sz as usize;
            let amask: u64 = match adsize {
                2 => 0xFFFF,
                4 => 0xFFFF_FFFF,
                _ => u64::MAX,
            };
            let df = self.reg(HV_X86_RFLAGS)? & RFLAGS_DF != 0;
            let step = if df {
                (!(sz as u64)).wrapping_add(1)
            } else {
                sz as u64
            };
            let ds_base = self.vmread(seg.unwrap_or(VMCS_GUEST_DS_BASE))?;
            let es_base = self.vmread(VMCS_GUEST_ES_BASE)?;
            let full_si = self.reg(HV_X86_RSI)?;
            let full_di = self.reg(HV_X86_RDI)?;
            let full_cx = self.reg(HV_X86_RCX)?;
            let mut si = full_si & amask;
            let mut di = full_di & amask;
            let count = if rep { full_cx & amask } else { 1 };
            // Whichever side translates to the faulting page is the MMIO one;
            // the other is ordinary RAM.
            let store = (self.translate(es_base.wrapping_add(di))? & !0xFFF) == (gpa & !0xFFF);
            let mut buf = [0u8; 8];
            for _ in 0..count {
                let sp = self.translate(ds_base.wrapping_add(si))?;
                let dp = self.translate(es_base.wrapping_add(di))?;
                if store {
                    self.mem.read(sp, &mut buf[..n]);
                    io.mmio_write(dp, &buf[..n]);
                } else {
                    io.mmio_read(sp, &mut buf[..n]);
                    self.mem.write(dp, &buf[..n]);
                }
                si = si.wrapping_add(step) & amask;
                di = di.wrapping_add(step) & amask;
            }
            self.set_reg(HV_X86_RSI, (full_si & !amask) | (si & amask))?;
            self.set_reg(HV_X86_RDI, (full_di & !amask) | (di & amask))?;
            if rep {
                self.set_reg(HV_X86_RCX, full_cx & !amask)?;
            }
            self.stats.mmio += 1;
            let rip = self.reg(HV_X86_RIP)?;
            return self.set_reg(HV_X86_RIP, rip.wrapping_add(i as u64));
        }

        // Decode the access. `mem_sz` is the width at the MMIO address; for
        // MOVZX/MOVSX the destination register is `opsize` wide.
        enum Op {
            Load { reg: u8, mem_sz: u8, dst_sz: u8, signed: bool },
            Store { mem_sz: u8, value: u64 },
            /// Arithmetic/logic with a memory operand (`kind` as in the
            /// 0x00-0x3F opcodes: ADD OR ADC SBB AND SUB XOR CMP; 8 = TEST),
            /// the result in memory or in register `reg`.
            Alu { kind: u8, mem_sz: u8, src: u64, to_mem: bool, reg: u8 },
            Xchg { reg: u8, mem_sz: u8 },
            /// BT/BTS/BTR/BTC (`kind` 0-3): test a bit into CF, then keep,
            /// set, clear or flip it. The offset is within the operand, as
            /// the faulting address already points at the right one.
            Bit { kind: u8, mem_sz: u8, bit: u64 },
        }

        let access = if !two && (0xA0..=0xA3).contains(&op) {
            // Accumulator <-> moffs: no ModR/M, an absolute address follows.
            i += adsize as usize;
            match op {
                0xA0 => Op::Load { reg: 0, mem_sz: 1, dst_sz: 1, signed: false },
                0xA1 => Op::Load { reg: 0, mem_sz: opsize, dst_sz: opsize, signed: false },
                0xA2 => Op::Store { mem_sz: 1, value: self.gp_read(0, 1, has_rex)? },
                _ => Op::Store { mem_sz: opsize, value: self.gp_read(0, opsize, has_rex)? },
            }
        } else {
            // ModR/M.
            let modrm = b[i];
            i += 1;
            let md = modrm >> 6;
            let reg = ((modrm >> 3) & 7) | (rex_r << 3);
            if md == 3 {
                return Err(VmmError::Backend(format!(
                    "HVF: MMIO at gpa {gpa:#x} with register ModR/M (op {op:#x}/{op2:#x}) at rip {rip:#x}"
                )));
            }
            // Skip SIB + displacement to find the instruction length.
            if adsize >= 4 {
                let mut sib_base = 8u8; // sentinel = no SIB
                if modrm & 7 == 4 {
                    sib_base = b[i] & 7;
                    i += 1;
                }
                match md {
                    0 => {
                        if modrm & 7 == 5 || sib_base == 5 {
                            i += 4; // disp32 (RIP-relative when no SIB in long mode)
                        }
                    }
                    1 => i += 1, // disp8
                    2 => i += 4, // disp32
                    _ => {}
                }
            } else {
                // 16-bit addressing: no SIB.
                match md {
                    0 => {
                        if modrm & 7 == 6 {
                            i += 2;
                        }
                    }
                    1 => i += 1,
                    2 => i += 2,
                    _ => {}
                }
            }
            if two {
                match op2 {
                    0xB6 => Op::Load { reg, mem_sz: 1, dst_sz: opsize, signed: false },
                    0xB7 => Op::Load { reg, mem_sz: 2, dst_sz: opsize, signed: false },
                    0xBE => Op::Load { reg, mem_sz: 1, dst_sz: opsize, signed: true },
                    0xBF => Op::Load { reg, mem_sz: 2, dst_sz: opsize, signed: true },
                    0xBA if reg & 7 >= 4 => {
                        // BT/BTS/BTR/BTC m, imm8 (Windows x64 polls the
                        // local APIC's ICR delivery status this way).
                        let bit = b[i] as u64;
                        i += 1;
                        Op::Bit { kind: reg & 3, mem_sz: opsize, bit }
                    }
                    0xA3 | 0xAB | 0xB3 | 0xBB => {
                        let bit = self.gp_read(reg, opsize, has_rex)?;
                        Op::Bit { kind: (op2 >> 3) & 3, mem_sz: opsize, bit }
                    }
                    _ => {
                        return Err(VmmError::Backend(format!(
                            "HVF: unsupported MMIO opcode 0f {op2:#x} at rip {rip:#x} gpa {gpa:#x}"
                        )))
                    }
                }
            } else {
                let imm = |i: &mut usize, n: usize| -> u64 {
                    let mut v = [0u8; 8];
                    v[..n].copy_from_slice(&b[*i..*i + n]);
                    *i += n;
                    let x = u64::from_le_bytes(v);
                    let bits = n as u32 * 8;
                    // Sign-extend to 64 bits; `alu` truncates to the size.
                    ((x << (64 - bits)) as i64 >> (64 - bits)) as u64
                };
                let width = |op: u8| if op & 1 == 0 { 1 } else { opsize };
                match op {
                    0x00..=0x3F if op & 7 <= 3 => {
                        let mem_sz = width(op);
                        let to_mem = op & 2 == 0;
                        let src = if to_mem { self.gp_read(reg, mem_sz, has_rex)? } else { 0 };
                        Op::Alu { kind: op >> 3, mem_sz, src, to_mem, reg }
                    }
                    0x80 | 0x81 | 0x83 => {
                        let mem_sz = width(op);
                        let n = if op == 0x81 { opsize.min(4) as usize } else { 1 };
                        let src = imm(&mut i, n);
                        Op::Alu { kind: reg & 7, mem_sz, src, to_mem: true, reg }
                    }
                    0x84 | 0x85 => {
                        let mem_sz = width(op);
                        let src = self.gp_read(reg, mem_sz, has_rex)?;
                        Op::Alu { kind: 8, mem_sz, src, to_mem: true, reg }
                    }
                    0xF6 | 0xF7 if reg & 7 == 0 => {
                        let mem_sz = width(op);
                        let src = imm(&mut i, mem_sz.min(4) as usize);
                        Op::Alu { kind: 8, mem_sz, src, to_mem: true, reg }
                    }
                    0x86 | 0x87 => Op::Xchg { reg, mem_sz: width(op) },
                    0x88 => Op::Store { mem_sz: 1, value: self.gp_read(reg, 1, has_rex)? },
                    0x89 => Op::Store { mem_sz: opsize, value: self.gp_read(reg, opsize, has_rex)? },
                    0x8A => Op::Load { reg, mem_sz: 1, dst_sz: 1, signed: false },
                    0x8B => Op::Load { reg, mem_sz: opsize, dst_sz: opsize, signed: false },
                    0xC6 => {
                        let imm = b[i] as u64;
                        i += 1;
                        Op::Store { mem_sz: 1, value: imm }
                    }
                    0xC7 => {
                        let n = opsize.min(4) as usize;
                        let mut v = [0u8; 8];
                        v[..n].copy_from_slice(&b[i..i + n]);
                        i += n;
                        // imm32 is sign-extended to a 64-bit operand.
                        let mut imm = u64::from_le_bytes(v);
                        if opsize == 8 && imm & 0x8000_0000 != 0 {
                            imm |= 0xFFFF_FFFF_0000_0000;
                        }
                        Op::Store { mem_sz: opsize, value: imm }
                    }
                    _ => {
                        return Err(VmmError::Backend(format!(
                            "HVF: unsupported MMIO opcode {op:#x} at rip {rip:#x} gpa {gpa:#x}"
                        )))
                    }
                }
            }
        };

        let len = i as u64;
        match access {
            Op::Load { reg, mem_sz, dst_sz, signed } => {
                let mut data = [0u8; 8];
                io.mmio_read(gpa, &mut data[..mem_sz as usize]);
                let mut val = u64::from_le_bytes(data);
                if signed && mem_sz < 8 {
                    let shift = 64 - mem_sz * 8;
                    val = ((val << shift) as i64 >> shift) as u64;
                }
                self.gp_write(reg, dst_sz, has_rex, val)?;
            }
            Op::Store { mem_sz, value } => {
                let data = value.to_le_bytes();
                io.mmio_write(gpa, &data[..mem_sz as usize]);
            }
            Op::Alu { kind, mem_sz, src, to_mem, reg } => {
                let n = mem_sz as usize;
                let mut data = [0u8; 8];
                io.mmio_read(gpa, &mut data[..n]);
                let m = u64::from_le_bytes(data);
                let rflags = self.reg(HV_X86_RFLAGS)?;
                let (a, b) = if to_mem { (m, src) } else { (self.gp_read(reg, mem_sz, has_rex)?, m) };
                let (result, flags) = alu(kind, a, b, mem_sz, rflags & 1 != 0);
                // CMP (7) and TEST (8) only set the flags.
                if kind < 7 {
                    if to_mem {
                        io.mmio_write(gpa, &result.to_le_bytes()[..n]);
                    } else {
                        self.gp_write(reg, mem_sz, has_rex, result)?;
                    }
                }
                self.set_reg(HV_X86_RFLAGS, (rflags & !ALU_FLAGS) | flags)?;
            }
            Op::Xchg { reg, mem_sz } => {
                let n = mem_sz as usize;
                let mut data = [0u8; 8];
                io.mmio_read(gpa, &mut data[..n]);
                let v = self.gp_read(reg, mem_sz, has_rex)?;
                io.mmio_write(gpa, &v.to_le_bytes()[..n]);
                self.gp_write(reg, mem_sz, has_rex, u64::from_le_bytes(data))?;
            }
            Op::Bit { kind, mem_sz, bit } => {
                let n = mem_sz as usize;
                let mut data = [0u8; 8];
                io.mmio_read(gpa, &mut data[..n]);
                let m = u64::from_le_bytes(data);
                let mask = 1u64 << (bit % (mem_sz as u64 * 8));
                let new = match kind {
                    1 => m | mask,
                    2 => m & !mask,
                    3 => m ^ mask,
                    _ => m,
                };
                if kind != 0 {
                    io.mmio_write(gpa, &new.to_le_bytes()[..n]);
                }
                let rflags = self.reg(HV_X86_RFLAGS)?;
                self.set_reg(HV_X86_RFLAGS, (rflags & !1) | u64::from(m & mask != 0))?;
            }
        }
        self.stats.mmio += 1;

        let rip = self.reg(HV_X86_RIP)?;
        self.set_reg(HV_X86_RIP, rip.wrapping_add(len))
    }

    /// Whether the guest can take an external interrupt right now.
    fn interruptible(&self) -> Result<bool> {
        let rflags = self.reg(HV_X86_RFLAGS)?;
        let state = self.vmread(VMCS_GUEST_INTERRUPTIBILITY)?;
        Ok(rflags & RFLAGS_IF != 0 && state & (INT_BLOCK_STI | INT_BLOCK_MOVSS) == 0)
    }

    /// Injects a pending PIC vector, or asks for an interrupt-window exit.
    fn inject_interrupt(&mut self, io: &mut dyn IoHandler) -> Result<()> {
        let apic = self.lapic.clone();
        // An event left over from an exit in the middle of its delivery
        // (see `requeue_vectoring`) goes first; nothing else fits this entry.
        let busy = self.vmread(VMCS_ENTRY_INTR_INFO)? & (1 << 31) != 0;
        if let Some(a) = &apic {
            let nmi_ok = self.vmread(VMCS_GUEST_INTERRUPTIBILITY)?
                & (INT_BLOCK_NMI | INT_BLOCK_STI | INT_BLOCK_MOVSS)
                == 0;
            if !busy && nmi_ok && a.take_nmi() {
                return self.vmwrite(VMCS_ENTRY_INTR_INFO, NMI_ENTRY);
            }
        }
        let pic_ok = apic.as_ref().is_none_or(|a| a.pic_passes());
        let wanted = |io: &mut dyn IoHandler| {
            apic.as_ref().is_some_and(|a| a.pending(false).is_some())
                || (pic_ok && io.interrupt_pending())
        };
        if !wanted(io) {
            return Ok(());
        }
        if busy || !self.interruptible()? {
            return self.set_intr_window(true);
        }
        // Local APIC vectors (I/O APIC, timer, IPIs) before the PIC's.
        let vector = match apic.as_ref().and_then(|a| a.pending(true)) {
            Some(v) => Some(v),
            None if pic_ok => io.acknowledge_interrupt(),
            None => None,
        };
        if let Some(vector) = vector {
            self.vmwrite(VMCS_ENTRY_INTR_INFO, ext_int_entry(vector))?;
            self.stats.injected += 1;
            if io_trace_on() {
                log::warn!("{:.6} inject vector {vector:#x}", trace_clock());
            }
        }
        // Another one waiting comes back at the next interrupt window.
        let more = wanted(io);
        self.set_intr_window(more)
    }

    /// An exit that interrupted the delivery of an event (an interrupt, an
    /// exception, a software INT) — a host interrupt or a not-yet-built EPT
    /// page for the stack or the IDT — leaves it in the IDT-vectoring
    /// information: inject it again on the next entry, or it is lost.
    fn requeue_vectoring(&self) -> Result<()> {
        let info = self.vmread(VMCS_IDT_VECTORING_INFO)?;
        if info & (1 << 31) == 0 {
            return Ok(());
        }
        if info & (1 << 11) != 0 {
            let err = self.vmread(VMCS_IDT_VECTORING_ERROR)?;
            self.vmwrite(VMCS_ENTRY_EXCEPTION_ERROR, err)?;
        }
        // Software interrupts and exceptions need their instruction length.
        if matches!(info >> 8 & 7, 4..=6) {
            let len = self.vmread(VMCS_EXIT_INSTRUCTION_LENGTH)?;
            self.vmwrite(VMCS_ENTRY_INST_LENGTH, len)?;
        }
        self.vmwrite(VMCS_ENTRY_INTR_INFO, info & !(1 << 12))
    }

    /// HLT with interrupts on: sleep until something can be delivered.
    fn halt(&mut self, io: &mut dyn IoHandler) {
        let Some(apic) = self.lapic.clone().filter(|a| !a.pic_only()) else {
            return io.wait_for_interrupt();
        };
        let start = std::time::Instant::now();
        while !io.should_stop() && start.elapsed() < std::time::Duration::from_millis(100) {
            if apic.pending(false).is_some()
                || apic.has_event()
                || (apic.pic_passes() && io.interrupt_pending())
            {
                return;
            }
            apic.wait(std::time::Duration::from_millis(2));
        }
    }

    fn set_intr_window(&mut self, on: bool) -> Result<()> {
        let ctls = self.vmread(VMCS_PRI_PROC_BASED_CTLS)? as u32;
        let new = if on {
            ctls | CPU_INTR_WINDOW_EXITING
        } else {
            ctls & !CPU_INTR_WINDOW_EXITING
        };
        if new != ctls {
            if on {
                self.stats.intr_window += 1;
            }
            self.vmwrite(VMCS_PRI_PROC_BASED_CTLS, new as u64)?;
        }
        Ok(())
    }

    fn handle_cpuid(&mut self) -> Result<()> {
        let leaf = self.reg(HV_X86_RAX)? as u32;
        let subleaf = self.reg(HV_X86_RCX)? as u32;
        if (0x4000_0000..0x4000_0100).contains(&leaf) {
            // The hypervisor's own leaves: Hyper-V's, or none.
            let r = if self.vm.hv.is_some() { hyperv::cpuid(leaf, self.cpus) } else { [0; 4] };
            self.set_reg(HV_X86_RAX, r[0] as u64)?;
            self.set_reg(HV_X86_RBX, r[1] as u64)?;
            self.set_reg(HV_X86_RCX, r[2] as u64)?;
            self.set_reg(HV_X86_RDX, r[3] as u64)?;
            self.stats.cpuid += 1;
            return self.advance_rip();
        }
        // SAFETY: CPUID is always available on x86-64.
        #[allow(unused_unsafe)]
        let host = unsafe { std::arch::x86_64::__cpuid_count(leaf, subleaf) };
        let mut r = [host.eax, host.ebx, host.ecx, host.edx];
        if leaf == 1 {
            // Hide x2APIC, TSC deadline, MONITOR/MWAIT and the local APIC
            // (PIC only).
            r[2] &= !(1 << 3 | 1 << 21 | 1 << 24);
            if self.lapic.is_none() {
                r[3] &= !(1 << 9);
            }
            // Not the host's APIC ID: cpuid_topology below puts this one's.
            r[1] &= 0x00FF_FFFF;
            // Advertise that a hypervisor is present (ECX bit 31). Linux then
            // takes its virtualization-aware paths and skips probing host
            // model-specific hardware it would otherwise assume is wired up —
            // in particular the Intel uncore PMU, whose driver oopses the
            // kernel at ~0.17 s (allocate_boxes) because CardBox emulates none
            // of those counters.
            r[2] |= 1 << 31;
        }
        if leaf == 6 {
            // Thermal and power management: report only ARAT (EAX bit 2, the
            // APIC timer keeps running in deep C-states), as KVM does. The
            // host's digital thermal sensor (EAX bit 0) and package thermal
            // (bit 6) bits made Linux load `coretemp`, whose CPU-online
            // callback oopses on the unemulated thermal hardware inside the
            // cpuhp thread; the module load then hangs forever, a udev worker
            // stays blocked and `udevadm settle` (run by parted in the Mint
            // installer) never returns. APERF/MPERF (ECX bit 0) are not
            // emulated either.
            r = [r[0] & (1 << 2), 0, 0, 0];
        }
        if leaf == 0xA {
            // No architectural performance-monitoring unit is emulated, so
            // report none (version 0, no counters). This keeps perf and the
            // NMI watchdog from driving PMU MSRs that read back as zero.
            r = [0, 0, 0, 0];
        }
        let amd = crate::cpu::host_is_amd();
        r = crate::cpu::cpuid_topology(leaf, subleaf, self.index, self.cpus, amd, r);
        self.set_reg(HV_X86_RAX, r[0] as u64)?;
        self.set_reg(HV_X86_RBX, r[1] as u64)?;
        self.set_reg(HV_X86_RCX, r[2] as u64)?;
        self.set_reg(HV_X86_RDX, r[3] as u64)?;
        self.stats.cpuid += 1;
        self.advance_rip()
    }

    fn handle_rdmsr(&mut self) -> Result<()> {
        let msr = self.reg(HV_X86_RCX)? as u32;
        if self.hist_on {
            *self.msr_hist.entry((msr, false)).or_insert(0) += 1;
        }
        self.stats.msr += 1;
        if msr == 0xC000_0080 {
            // IA32_EFER, trapped (not native).
            let efer = self.vmread(VMCS_GUEST_IA32_EFER)?;
            self.set_reg(HV_X86_RAX, efer & 0xFFFF_FFFF)?;
            self.set_reg(HV_X86_RDX, efer >> 32)?;
            return self.advance_rip();
        }
        if let (0x1B, Some(apic)) = (msr, &self.lapic) {
            // IA32_APIC_BASE.
            let v = apic.base_msr();
            self.set_reg(HV_X86_RAX, v & 0xFFFF_FFFF)?;
            self.set_reg(HV_X86_RDX, v >> 32)?;
            return self.advance_rip();
        }
        if let Some(v) = self.hv_rdmsr(msr)? {
            self.set_reg(HV_X86_RAX, v & 0xFFFF_FFFF)?;
            self.set_reg(HV_X86_RDX, v >> 32)?;
            return self.advance_rip();
        }
        // Unknown MSRs read as zero rather than faulting: injecting a #GP
        // during early firmware, before its handler is ready, triples the
        // fault. MTRRs and the like are reported absent, which guests accept.
        let v = crate::cpu::extra_msr(msr).unwrap_or(0);
        self.set_reg(HV_X86_RAX, v & 0xFFFF_FFFF)?;
        self.set_reg(HV_X86_RDX, v >> 32)?;
        self.advance_rip()
    }

    fn handle_wrmsr(&mut self) -> Result<()> {
        let msr = self.reg(HV_X86_RCX)? as u32;
        if self.hist_on {
            *self.msr_hist.entry((msr, true)).or_insert(0) += 1;
        }
        let value = (self.reg(HV_X86_RAX)? & 0xFFFF_FFFF) | (self.reg(HV_X86_RDX)? << 32);
        self.stats.msr += 1;
        if msr == 0xC000_0080 {
            // IA32_EFER: store the writable bits. LMA (long-mode active) is
            // read-only and derived from CR0.PG & EFER.LME, so clear it here and
            // let sync_entry_long_mode set it (and the matching VM-entry
            // control) from the guest's real mode.
            self.vmwrite(VMCS_GUEST_IA32_EFER, value & !EFER_LMA)?;
            self.sync_entry_long_mode()?;
            return self.advance_rip();
        }
        if let (0x1B, Some(apic)) = (msr, &self.lapic) {
            apic.set_base_msr(value);
            return self.advance_rip();
        }
        if self.hv_wrmsr(msr, value) {
            return self.advance_rip();
        }
        // Unknown MSR writes are ignored (see handle_rdmsr).
        let _ = value;
        self.advance_rip()
    }

    /// An exception trapped for CB_HVF_EXC: log it and give it back to the guest.
    fn trace_exception(&mut self) -> Result<()> {
        let info = self.vmread(VMCS_EXIT_INTR_INFO)?;
        let rip = self.reg(HV_X86_RIP)?;
        let err = if info & (1 << 11) != 0 { Some(self.vmread(VMCS_EXIT_INTR_ERROR)?) } else { None };
        let mut code = [0u8; 16];
        let cs_base = self.vmread(VMCS_GUEST_CS_BASE)?;
        let _ = self.read_linear(cs_base.wrapping_add(rip), &mut code);
        log::warn!(
            "HVF exception {} rip={rip:#x} err={err:x?} rax={:#x} rcx={:#x} rdx={:#x} code={code:02x?}",
            info & 0xFF,
            self.reg(HV_X86_RAX)?,
            self.reg(HV_X86_RCX)?,
            self.reg(HV_X86_RDX)?,
        );
        if let Some(e) = err {
            self.vmwrite(VMCS_ENTRY_EXCEPTION_ERROR, e)?;
        }
        if matches!(info >> 8 & 7, 4..=6) {
            let len = self.vmread(VMCS_EXIT_INSTRUCTION_LENGTH)?;
            self.vmwrite(VMCS_ENTRY_INST_LENGTH, len)?;
        }
        self.vmwrite(VMCS_ENTRY_INTR_INFO, info & 0x8000_0FFF)
    }

    /// The guest's TSC now (the host's plus this vCPU's offset).
    fn guest_tsc(&self) -> Result<u64> {
        // SAFETY: RDTSC is always available on x86-64.
        let host = unsafe { std::arch::x86_64::_rdtsc() };
        Ok(host.wrapping_add(self.vmread(VMCS_TSC_OFFSET)?))
    }

    /// Reads of the Hyper-V MSRs; None for any other MSR.
    fn hv_rdmsr(&self, msr: u32) -> Result<Option<u64>> {
        let Some(hv) = &self.vm.hv else { return Ok(None) };
        let p = hv.lock().unwrap_or_else(|e| e.into_inner());
        Ok(Some(match msr {
            hyperv::MSR_GUEST_OS_ID => p.guest_os_id,
            hyperv::MSR_HYPERCALL => p.hypercall,
            hyperv::MSR_VP_INDEX => self.index as u64,
            hyperv::MSR_TIME_REF_COUNT => {
                drop(p);
                let now = hyperv::ref_time(self.guest_tsc()?);
                let mut p = hv.lock().unwrap_or_else(|e| e.into_inner());
                now.wrapping_sub(p.base(now))
            }
            hyperv::MSR_REFERENCE_TSC => p.reference_tsc,
            hyperv::MSR_TSC_FREQUENCY => hyperv::tsc_hz(),
            hyperv::MSR_APIC_FREQUENCY => lapic::TIMER_HZ,
            _ => return Ok(None),
        }))
    }

    /// Writes of the Hyper-V MSRs; false for any other MSR.
    fn hv_wrmsr(&self, msr: u32, value: u64) -> bool {
        let Some(hv) = &self.vm.hv else { return false };
        let now = self.guest_tsc().map(hyperv::ref_time).unwrap_or(0);
        let mut p = hv.lock().unwrap_or_else(|e| e.into_inner());
        match msr {
            hyperv::MSR_GUEST_OS_ID => {
                p.guest_os_id = value;
                if value == 0 {
                    p.hypercall &= !1;
                }
            }
            hyperv::MSR_HYPERCALL => {
                // The page is only enabled once the guest said who it is.
                p.hypercall = if p.guest_os_id == 0 { value & !1 } else { value };
                if p.hypercall & 1 != 0 {
                    self.mem.write(p.hypercall & !0xFFF, &hyperv::HYPERCALL_PAGE);
                }
            }
            hyperv::MSR_REFERENCE_TSC => {
                p.reference_tsc = value;
                if value & 1 != 0 {
                    let page = hyperv::tsc_page(p.base(now));
                    self.mem.write(value & !0xFFF, &page);
                }
            }
            hyperv::MSR_VP_INDEX
            | hyperv::MSR_TIME_REF_COUNT
            | hyperv::MSR_TSC_FREQUENCY
            | hyperv::MSR_APIC_FREQUENCY => {} // read-only
            _ => return false,
        }
        true
    }

    /// The guest's control registers and segments, for a diagnostic.
    fn state_dump(&self, what: &str) -> String {
        let g = |f: u32| self.vmread(f).unwrap_or(0);
        let seg = |s: u32, b: u32, l: u32, a: u32| {
            format!("sel={:#06x} base={:#x} lim={:#x} ar={:#x}", g(s), g(b), g(l), g(a))
        };
        format!(
            "{what} rip={:#x} qual={:#x}\n \
             cr0={:#x} cr3={:#x} cr4={:#x} efer={:#x} rflags={:#x} entryctls={:#x}\n \
             cs {}\n ss {}\n ds {}\n es {}\n fs {}\n gs {}\n tr {}\n ldtr {}\n \
             gdtr base={:#x} lim={:#x} idtr base={:#x} lim={:#x}",
            self.reg(HV_X86_RIP).unwrap_or(0),
            g(VMCS_EXIT_QUALIFICATION),
            g(VMCS_GUEST_CR0),
            g(VMCS_GUEST_CR3),
            g(VMCS_GUEST_CR4),
            g(VMCS_GUEST_IA32_EFER),
            self.reg(HV_X86_RFLAGS).unwrap_or(0),
            g(VMCS_ENTRY_CTLS),
            seg(VMCS_GUEST_CS, VMCS_GUEST_CS_BASE, VMCS_GUEST_CS_LIMIT, VMCS_GUEST_CS_AR),
            seg(VMCS_GUEST_SS, VMCS_GUEST_SS_BASE, VMCS_GUEST_SS_LIMIT, VMCS_GUEST_SS_AR),
            seg(VMCS_GUEST_DS, VMCS_GUEST_DS_BASE, VMCS_GUEST_DS_LIMIT, VMCS_GUEST_DS_AR),
            seg(VMCS_GUEST_ES, VMCS_GUEST_ES_BASE, VMCS_GUEST_ES_LIMIT, VMCS_GUEST_ES_AR),
            seg(VMCS_GUEST_FS, VMCS_GUEST_FS_BASE, VMCS_GUEST_FS_LIMIT, VMCS_GUEST_FS_AR),
            seg(VMCS_GUEST_GS, VMCS_GUEST_GS_BASE, VMCS_GUEST_GS_LIMIT, VMCS_GUEST_GS_AR),
            seg(VMCS_GUEST_TR, VMCS_GUEST_TR_BASE, VMCS_GUEST_TR_LIMIT, VMCS_GUEST_TR_AR),
            seg(VMCS_GUEST_LDTR, VMCS_GUEST_LDTR_BASE, VMCS_GUEST_LDTR_LIMIT, VMCS_GUEST_LDTR_AR),
            g(VMCS_GUEST_GDTR_BASE),
            g(VMCS_GUEST_GDTR_LIMIT),
            g(VMCS_GUEST_IDTR_BASE),
            g(VMCS_GUEST_IDTR_LIMIT),
        )
    }

    fn inject_gp(&mut self) -> Result<()> {
        self.vmwrite(VMCS_ENTRY_EXCEPTION_ERROR, 0)?;
        self.vmwrite(VMCS_ENTRY_INST_LENGTH, 0)?;
        self.vmwrite(VMCS_ENTRY_INTR_INFO, GP_FAULT_ENTRY)
    }

    /// Port I/O: simple IN/OUT inline, INS/OUTS element by element.
    fn handle_io(&mut self, io: &mut dyn IoHandler) -> Result<()> {
        let q = self.vmread(VMCS_EXIT_QUALIFICATION)?;
        let size = ((q & 7) + 1) as u8;
        let is_in = q & (1 << 3) != 0;
        let string = q & (1 << 4) != 0;
        let rep = q & (1 << 5) != 0;
        let port = ((q >> 16) & 0xFFFF) as u16;
        if self.hist_on {
            *self.io_hist.entry(port).or_insert(0) += 1;
        }
        if string {
            return self.handle_string_io(io, size, is_in, rep, port);
        }
        let mask = crate::devices::size_mask(size) as u64;
        let trace = io_trace_on();
        if is_in {
            let v = io.io_in(port, size) as u64 & mask;
            if trace {
                log::warn!("{:.6} IO in  {port:#06x}/{size} = {v:#x}", trace_clock());
            }
            let rax = self.reg(HV_X86_RAX)?;
            self.set_reg(HV_X86_RAX, (rax & !mask) | v)?;
        } else {
            let rax = self.reg(HV_X86_RAX)?;
            let v = rax & mask;
            if trace {
                log::warn!("{:.6} IO out {port:#06x}/{size} = {v:#x}", trace_clock());
            }
            io.io_out(port, size, v as u32);
        }
        self.stats.io += 1;
        self.advance_rip()
    }

    /// INS/OUTS, usually with REP: moves the elements one at a time through
    /// the linear address, translated to guest-physical through the page
    /// tables when paging is on and taken as identity otherwise — so it serves
    /// BIOS and early boot as well as the paged kernel.
    fn handle_string_io(
        &mut self,
        io: &mut dyn IoHandler,
        size: u8,
        is_in: bool,
        rep: bool,
        port: u16,
    ) -> Result<()> {
        let rflags = self.reg(HV_X86_RFLAGS)?;
        let down = rflags & (1 << 10) != 0;
        let step = if down {
            -(size as i64)
        } else {
            size as i64
        };
        let index_reg = if is_in { HV_X86_RDI } else { HV_X86_RSI };
        // The count (CX) and index (SI/DI) are only as wide as the address
        // size: 16-bit in real mode, 32-bit in protected mode, 64-bit in long
        // mode, toggled by a 0x67 prefix. Honouring the prefix matters above
        // all in big-real mode (a 16-bit code segment), where SeaBIOS uses a
        // 0x67 to address a 32-bit ES:EDI buffer above 1 MiB for CD data;
        // without it the index would be truncated to 16 bits and the data
        // written to the wrong address (and the stale upper bits of RCX would
        // make the loop run far too many times).
        let cs_ar = self.vmread(VMCS_GUEST_CS_AR)?;
        let long = self.vmread(VMCS_GUEST_IA32_EFER)? & EFER_LMA != 0 && cs_ar & (1 << 13) != 0;
        let def_ad = if long {
            8u8
        } else if cs_ar & (1 << 14) != 0 {
            4
        } else {
            2
        };
        let cs_base = self.vmread(VMCS_GUEST_CS_BASE)?;
        let mut ins = [0u8; 8];
        self.read_linear(cs_base.wrapping_add(self.reg(HV_X86_RIP)?), &mut ins)?;
        let mut ad67 = false;
        let mut seg: Option<u32> = None;
        for &b in &ins {
            match b {
                0x67 => ad67 = true,
                0x66 | 0xF0 | 0xF2 | 0xF3 => {}
                0x2E => seg = Some(VMCS_GUEST_CS_BASE),
                0x36 => seg = Some(VMCS_GUEST_SS_BASE),
                0x3E => seg = Some(VMCS_GUEST_DS_BASE),
                0x26 => seg = Some(VMCS_GUEST_ES_BASE),
                0x64 => seg = Some(VMCS_GUEST_FS_BASE),
                0x65 => seg = Some(VMCS_GUEST_GS_BASE),
                0x40..=0x4F if long => {}
                _ => break,
            }
        }
        // A string read (OUTS) takes its source from DS:SI unless a
        // segment-override prefix names another segment — SeaBIOS writes an
        // ATAPI command packet from a stack (SS:) buffer exactly this way,
        // and ignoring the override reads zeroes and sends a garbled packet.
        // A string write (INS) always targets ES:DI and ignores any override.
        let base = if is_in {
            self.vmread(VMCS_GUEST_ES_BASE)?
        } else {
            self.vmread(seg.unwrap_or(VMCS_GUEST_DS_BASE))?
        };
        let adsize = if ad67 {
            match def_ad {
                8 => 4,
                4 => 2,
                _ => 4,
            }
        } else {
            def_ad
        };
        let amask: u64 = match adsize {
            2 => 0xFFFF,
            4 => 0xFFFF_FFFF,
            _ => u64::MAX,
        };
        let full_cx = self.reg(HV_X86_RCX)?;
        let mut count = if rep { full_cx & amask } else { 1 };
        let full_index = self.reg(index_reg)?;
        let mut index = full_index & amask;
        let mut buf = [0u8; 4];
        let n = size as usize;
        let mut chunk = Vec::new();
        while count > 0 {
            // `base + index` is the linear address; translate it through the
            // guest page tables (identity when paging is off) so the transfer
            // lands at the right guest-physical page.
            let addr = base.wrapping_add(index);
            // Fast path, upwards: every element left in this page at once,
            // with one translation, one bulk transfer and one copy. A CD
            // read in PIO mode moves 62 KB with one REP INSW; element by
            // element (a page walk and a device call for each 2 bytes) that
            // took ~70 ms, and the Windows installer, which reads its CD
            // this way, crawled.
            let off = addr & 0xFFF;
            let fit = (0x1000 - off) / n as u64;
            let k = fit.min(count);
            if !down && k > 1 && index + k * n as u64 - 1 <= amask {
                let pa = self.translate(addr)?;
                let bytes = k as usize * n;
                chunk.resize(bytes, 0);
                if is_in {
                    io.io_in_bulk(port, size, &mut chunk);
                    self.mem.write(pa, &chunk);
                } else {
                    self.mem.read(pa, &mut chunk);
                    io.io_out_bulk(port, size, &chunk);
                }
                index = (index + k * n as u64) & amask;
                count -= k;
                continue;
            }
            if is_in {
                let v = io.io_in(port, size);
                buf[..n].copy_from_slice(&v.to_le_bytes()[..n]);
                self.write_linear(addr, &buf[..n])?;
            } else {
                self.read_linear(addr, &mut buf[..n])?;
                io.io_out(port, size, u32::from_le_bytes(buf));
            }
            index = index.wrapping_add(step as u64) & amask;
            count -= 1;
        }
        self.set_reg(index_reg, (full_index & !amask) | (index & amask))?;
        if rep {
            self.set_reg(HV_X86_RCX, full_cx & !amask)?;
        }
        self.stats.string_io += 1;
        self.advance_rip()
    }
}

impl Vcpu for HvfVcpu {
    fn backend_name(&self) -> &'static str {
        "hvf"
    }

    fn set_boot_state(&mut self, state: &BootState) -> Result<()> {
        // Applied on the run thread, where the vCPU is created.
        self.boot = Some(*state);
        if let Some(_id) = self.id {
            let s = *state;
            self.apply_boot_state(&s)?;
        }
        Ok(())
    }

    fn run(&mut self, io: &mut dyn IoHandler) -> Result<CpuExit> {
        let r = self.run_on_thread(io);
        if self.index > 0 {
            // An application processor runs on a thread of its own that ends
            // with this call: its vCPU can only be destroyed there.
            self.destroy_vcpu();
        }
        r
    }

    fn registers(&mut self) -> Result<Registers> {
        self.registers_now()
    }

    fn apic_sink(&self) -> Option<crate::devices::ioapic::ApicSink> {
        self.apic_sink_now()
    }

    fn kicker(&self) -> Kicker {
        self.kicker_now()
    }
}

impl HvfVcpu {
    fn run_on_thread(&mut self, io: &mut dyn IoHandler) -> Result<CpuExit> {
        self.ensure_created()?;
        // The EPT is materialised lazily: the first access to a mapped page
        // exits here once, and re-entering lets Hypervisor.framework fault it
        // in. Only the same fault repeating with no progress is a real
        // problem (an unmapped address, i.e. MMIO).
        let mut last_ept: Option<(u64, u64)> = None;
        let mut ept_stuck = 0u32;
        loop {
            if io.should_stop() {
                return Ok(CpuExit::StopRequested);
            }
            if let Some(apic) = self.lapic.clone().filter(|_| self.index > 0) {
                // An application processor: an INIT stops it, and it waits
                // for a startup IPI before running (again).
                if apic.take_init() {
                    apic.reset();
                    self.started = false;
                }
                if !self.started {
                    match apic.wait_sipi(std::time::Duration::from_millis(50)) {
                        Some(page) => {
                            self.start_at(page)?;
                            last_ept = None;
                        }
                        None => continue,
                    }
                } else {
                    apic.clear_sipi();
                }
            }
            self.vm.sync_memory()?;
            self.inject_interrupt(io)?;
            // The guest may have turned on long mode since the last entry
            // (CR0.PG is not trapped), so keep the "IA-32e mode guest" entry
            // control in step with the saved EFER.LMA or entry fails.
            self.sync_entry_long_mode()?;

            self.push_tpr()?;
            let rc = unsafe { hv_vcpu_run(self.id()) };
            if rc != HV_SUCCESS {
                return Err(VmmError::Backend(format!("hv_vcpu_run failed: {rc:#x}")));
            }
            self.pull_tpr()?;
            self.stats.exits += 1;
            let reason = self.vmread(VMCS_EXIT_REASON)? & 0xFFFF;
            self.requeue_vectoring()?;
            if self.sample_on {
                self.sample(reason);
            }
            match reason {
                EXIT_IO => self.handle_io(io)?,
                EXIT_HLT => {
                    self.stats.halt += 1;
                    if self.reg(HV_X86_RFLAGS)? & RFLAGS_IF == 0 {
                        if let Some(apic) = self.lapic.clone().filter(|_| self.index > 0) {
                            // An application processor parked with
                            // interrupts off: only an INIT or an NMI wakes it.
                            self.advance_rip()?;
                            while !io.should_stop() && !apic.has_event() {
                                apic.wait_event(std::time::Duration::from_millis(50));
                            }
                            continue;
                        }
                        return Ok(CpuExit::Halted);
                    }
                    self.advance_rip()?;
                    self.halt(io);
                }
                EXIT_CPUID => self.handle_cpuid()?,
                EXIT_RDMSR => self.handle_rdmsr()?,
                EXIT_WRMSR => self.handle_wrmsr()?,
                EXIT_INTR_WINDOW => self.set_intr_window(false)?,
                // The guest lowered its priority below a waiting interrupt:
                // the next entry delivers it.
                EXIT_TPR_BELOW_THRESHOLD => {}
                EXIT_EXT_INTR => {} // a host interrupt: re-enter the guest
                EXIT_TRIPLE_FAULT => {
                    log::warn!("{}", self.state_dump("triple fault"));
                    return Ok(CpuExit::Shutdown);
                }
                EXIT_EPT_VIOLATION | EXIT_EPT_MISCONFIG => {
                    let gpa = self.vmread(VMCS_GUEST_PHYSICAL_ADDRESS)?;
                    let rip = self.reg(HV_X86_RIP).unwrap_or(0);
                    // A write to a read-only region: the device takes it.
                    let qual = self.vmread(VMCS_EXIT_QUALIFICATION)?;
                    let rom_write = qual & 2 != 0
                        && self.mem.regions().iter().any(|r| {
                            r.read_only
                                && r.gpa().is_some_and(|g| (g..g + r.size).contains(&gpa))
                        });
                    if self.mem.is_mapped(gpa, 1) && !rom_write {
                        // A mapped page: let Hypervisor.framework fault it in.
                        let key = (rip, gpa);
                        if last_ept == Some(key) {
                            ept_stuck += 1;
                        } else {
                            ept_stuck = 0;
                            last_ept = Some(key);
                        }
                        if ept_stuck < 8 {
                            continue;
                        }
                        return Err(VmmError::Backend(format!(
                            "HVF: stuck EPT fault at gpa {gpa:#x} rip {rip:#x}"
                        )));
                    }
                    // Unmapped: a real MMIO access. Decode the faulting
                    // instruction and route it through the device model.
                    if std::env::var_os("CB_HVF_MMIO").is_some() {
                        let regs: Vec<String> = self
                            .mem
                            .regions()
                            .iter()
                            .map(|r| format!("{:x?}+{:#x}", r.gpa(), r.size))
                            .collect();
                        log::debug!("MMIO unmapped gpa {gpa:#x} rip {rip:#x}; regions: {regs:?}");
                    }
                    match self.lapic.clone() {
                        Some(apic) if apic.page() == Some(gpa & !0xFFF) => {
                            let mut aio = ApicIo { io, apic: &apic };
                            self.emulate_mmio(gpa, &mut aio)?;
                        }
                        _ => self.emulate_mmio(gpa, io)?,
                    }
                }
                EXIT_EXCEPTION => self.trace_exception()?,
                EXIT_CR_ACCESS => {
                    self.handle_cr_access()?;
                }
                EXIT_WBINVD => {
                    // Cache write-back/invalidate: a no-op for an emulated
                    // guest with coherent memory. Step over it.
                    self.advance_rip()?;
                }
                EXIT_XSETBV => {
                    // XSETBV loads an extended control register (XCR0) to turn
                    // on XSAVE state such as AVX; it always exits. Mirror the
                    // write to the guest's XCR0 (ECX selects the register, 0 is
                    // XCR0) so the feature works, then step over it.
                    if self.reg(HV_X86_RCX)? as u32 == 0 {
                        let value = (self.reg(HV_X86_RAX)? & 0xFFFF_FFFF)
                            | (self.reg(HV_X86_RDX)? << 32);
                        self.set_reg(HV_X86_XCR0, value)?;
                    }
                    self.advance_rip()?;
                }
                33 => {
                    let dump = self.state_dump("VM-entry fail (invalid guest state)");
                    log::error!("{dump}");
                    return Err(VmmError::Backend(format!(
                        "HVF: VM-entry failure (invalid guest state) at rip {:#x}",
                        self.reg(HV_X86_RIP).unwrap_or(0)
                    )));
                }
                other => {
                    return Err(VmmError::Backend(format!(
                        "HVF: unhandled exit reason {other} at rip {:#x}",
                        self.reg(HV_X86_RIP).unwrap_or(0)
                    )));
                }
            }
        }
    }

    fn registers_now(&mut self) -> Result<Registers> {
        let g = |r: u32| self.reg(r);
        Ok(Registers {
            rax: g(HV_X86_RAX)?,
            rbx: g(HV_X86_RBX)?,
            rcx: g(HV_X86_RCX)?,
            rdx: g(HV_X86_RDX)?,
            rsi: g(HV_X86_RSI)?,
            rdi: g(HV_X86_RDI)?,
            rsp: g(HV_X86_RSP)?,
            rbp: g(HV_X86_RBP)?,
            rip: g(HV_X86_RIP)?,
            rflags: g(HV_X86_RFLAGS)?,
            cs: self.vmread(VMCS_GUEST_CS)? as u16,
            ds: self.vmread(VMCS_GUEST_DS)? as u16,
            es: self.vmread(VMCS_GUEST_ES)? as u16,
            ss: self.vmread(VMCS_GUEST_SS)? as u16,
        })
    }

    fn apic_sink_now(&self) -> Option<crate::devices::ioapic::ApicSink> {
        self.apic_bus
            .clone()
            .map(|b| b as crate::devices::ioapic::ApicSink)
    }

    fn kicker_now(&self) -> Kicker {
        let slot = self.kick.clone();
        Arc::new(move || {
            if slot.live.load(Ordering::SeqCst) {
                let id = slot.id.load(Ordering::SeqCst);
                unsafe {
                    let _ = hv_vcpu_interrupt(&id, 1);
                }
            }
        })
    }
}

impl Drop for HvfVcpu {
    fn drop(&mut self) {
        log::debug!("HVF exit statistics: {:?}", self.stats);
        if !self.io_hist.is_empty() {
            let mut top: Vec<_> = self.io_hist.iter().collect();
            top.sort_by(|a, b| b.1.cmp(a.1));
            let top: Vec<String> = top
                .iter()
                .take(16)
                .map(|(p, c)| format!("{:#06x}:{}", p, c))
                .collect();
            log::debug!("HVF port-I/O histogram (top): {}", top.join(" "));
        }
        self.kick.live.store(false, Ordering::SeqCst);
        if let Some(id) = self.id {
            // Destroyed on the owning thread: `run` returns on it before the
            // vCPU object is dropped.
            unsafe {
                let _ = hv_vcpu_destroy(id);
            }
        }
    }
}

/// The arithmetic flags: CF PF AF ZF SF OF.
const ALU_FLAGS: u64 = 1 | 1 << 2 | 1 << 4 | 1 << 6 | 1 << 7 | 1 << 11;

/// An ALU operation of the 0x00-0x3F family (`kind` 0 ADD, 1 OR, 2 ADC,
/// 3 SBB, 4 AND, 5 SUB, 6 XOR, 7 CMP; 8 TEST) on `size` bytes: the result and
/// the flags it sets, as the processor computes them.
fn alu(kind: u8, a: u64, b: u64, size: u8, carry: bool) -> (u64, u64) {
    let bits = size as u32 * 8;
    let mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
    let sign = 1u64 << (bits - 1);
    let (a, b) = (a & mask, b & mask);
    let c = carry as u64;
    let (r, cf, of) = match kind {
        0 | 2 => {
            let c = if kind == 2 { c } else { 0 };
            let full = a as u128 + b as u128 + c as u128;
            let r = full as u64 & mask;
            (r, full > mask as u128, (a ^ r) & (b ^ r) & sign != 0)
        }
        3 | 5 | 7 => {
            let c = if kind == 3 { c } else { 0 };
            let r = a.wrapping_sub(b).wrapping_sub(c) & mask;
            let borrow = (a as u128) < b as u128 + c as u128;
            (r, borrow, (a ^ b) & (a ^ r) & sign != 0)
        }
        1 => (a | b, false, false),
        6 => (a ^ b, false, false),
        _ => (a & b, false, false), // AND, TEST
    };
    let mut f = 0u64;
    if cf {
        f |= 1;
    }
    if (r as u8).count_ones() % 2 == 0 {
        f |= 1 << 2;
    }
    if matches!(kind, 0 | 2 | 3 | 5 | 7) && (a ^ b ^ r) & 0x10 != 0 {
        f |= 1 << 4;
    }
    if r == 0 {
        f |= 1 << 6;
    }
    if r & sign != 0 {
        f |= 1 << 7;
    }
    if of {
        f |= 1 << 11;
    }
    (r, f)
}

/// Routes the accesses to the local APIC's page to the emulated APIC and
/// everything else to the machine.
struct ApicIo<'a> {
    io: &'a mut dyn IoHandler,
    apic: &'a lapic::Lapic,
}

impl ApicIo<'_> {
    fn apic_offset(&self, addr: u64) -> Option<u64> {
        self.apic
            .page()
            .filter(|p| addr & !0xFFF == *p)
            .map(|_| addr & 0xFFF)
    }
}

impl IoHandler for ApicIo<'_> {
    fn io_in(&mut self, port: u16, size: u8) -> u32 {
        self.io.io_in(port, size)
    }
    fn io_out(&mut self, port: u16, size: u8, value: u32) {
        self.io.io_out(port, size, value)
    }
    fn mmio_read(&mut self, addr: u64, data: &mut [u8]) {
        match self.apic_offset(addr) {
            Some(off) => self.apic.mmio_read(off, data),
            None => self.io.mmio_read(addr, data),
        }
    }
    fn mmio_write(&mut self, addr: u64, data: &[u8]) {
        match self.apic_offset(addr) {
            Some(off) => {
                if let Some(vector) = self.apic.mmio_write(off, data) {
                    self.io.apic_eoi(vector);
                }
            }
            None => self.io.mmio_write(addr, data),
        }
    }
    fn should_stop(&self) -> bool {
        self.io.should_stop()
    }
    fn interrupt_pending(&mut self) -> bool {
        self.io.interrupt_pending()
    }
    fn acknowledge_interrupt(&mut self) -> Option<u8> {
        self.io.acknowledge_interrupt()
    }
    fn wait_for_interrupt(&mut self) {
        self.io.wait_for_interrupt()
    }
    fn apic_eoi(&mut self, vector: u8) {
        self.io.apic_eoi(vector)
    }
}

/// Hyper-V enlightenments, for the guest's clock. Without them Windows reads
/// the ACPI PM timer (an I/O port: one VM exit per read) for every timestamp,
/// hundreds of thousands of times a second with two processors. With the
/// reference TSC page it computes the time from its own TSC, without exits.
/// As KVM's hv-time, plus the frequency MSRs (no calibration) and relaxed
/// timing (no watchdog for a host that is slow to schedule the VM).
mod hyperv {
    pub const MSR_GUEST_OS_ID: u32 = 0x4000_0000;
    pub const MSR_HYPERCALL: u32 = 0x4000_0001;
    pub const MSR_VP_INDEX: u32 = 0x4000_0002;
    pub const MSR_TIME_REF_COUNT: u32 = 0x4000_0020;
    pub const MSR_REFERENCE_TSC: u32 = 0x4000_0021;
    pub const MSR_TSC_FREQUENCY: u32 = 0x4000_0022;
    pub const MSR_APIC_FREQUENCY: u32 = 0x4000_0023;

    /// The hypercall page: no hypercall is offered, each returns
    /// HV_STATUS_INVALID_HYPERCALL_CODE (2) in EDX:EAX / RAX. The same bytes
    /// work in 32- and 64-bit mode: mov eax, 2; xor edx, edx; ret.
    pub const HYPERCALL_PAGE: [u8; 8] = [0xB8, 2, 0, 0, 0, 0x31, 0xD2, 0xC3];

    #[derive(Default)]
    pub struct Partition {
        pub guest_os_id: u64,
        pub hypercall: u64,
        pub reference_tsc: u64,
        /// The reference time (100 ns units of the TSC) when the guest
        /// first asked: its clock counts from there.
        start: Option<u64>,
    }

    impl Partition {
        pub fn base(&mut self, now: u64) -> u64 {
            *self.start.get_or_insert(now)
        }
    }

    /// The TSC frequency, from the host (invariant on every Mac with VT-x).
    pub fn tsc_hz() -> u64 {
        static HZ: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        *HZ.get_or_init(|| {
            let mut v = 0u64;
            let mut len = std::mem::size_of::<u64>();
            let rc = unsafe {
                libc::sysctlbyname(
                    c"machdep.tsc.frequency".as_ptr(),
                    (&mut v as *mut u64).cast(),
                    &mut len,
                    std::ptr::null_mut(),
                    0,
                )
            };
            if rc != 0 || v == 0 { 2_000_000_000 } else { v }
        })
    }

    /// 2^64 x 100 ns per TSC tick: reference time = (tsc * scale) >> 64.
    pub fn scale() -> u64 {
        ((10_000_000u128 << 64) / tsc_hz() as u128) as u64
    }

    /// The reference time of a TSC value, in 100 ns units.
    pub fn ref_time(tsc: u64) -> u64 {
        ((tsc as u128 * scale() as u128) >> 64) as u64
    }

    /// The reference TSC page: sequence (valid when not 0), scale, offset.
    pub fn tsc_page(base: u64) -> [u8; 24] {
        let mut p = [0u8; 24];
        p[0..4].copy_from_slice(&1u32.to_le_bytes());
        p[8..16].copy_from_slice(&scale().to_le_bytes());
        p[16..24].copy_from_slice(&base.wrapping_neg().to_le_bytes());
        p
    }

    /// CPUID leaves 0x40000000 and on.
    pub fn cpuid(leaf: u32, cpus: u32) -> [u32; 4] {
        let sig = |s: &[u8; 4]| u32::from_le_bytes(*s);
        match leaf {
            // Highest leaf, vendor "Microsoft Hv".
            0x4000_0000 => [0x4000_0005, sig(b"Micr"), sig(b"osof"), sig(b"t Hv")],
            // Interface "Hv#1".
            0x4000_0001 => [sig(b"Hv#1"), 0, 0, 0],
            // Version: 10.0.
            0x4000_0002 => [0, 0x000A_0000, 0, 0],
            // Features: time reference count (1), hypercall MSRs (5), VP
            // index (6), reference TSC (9), frequency MSRs (11); EDX: the
            // frequency MSRs are there (8).
            0x4000_0003 => [1 << 1 | 1 << 5 | 1 << 6 | 1 << 9 | 1 << 11, 0, 0, 1 << 8],
            // Recommendations: relaxed timing (5); never notify long spins.
            0x4000_0004 => [1 << 5, 0xFFFF_FFFF, 0, 0],
            // Limits: virtual and logical processors.
            0x4000_0005 => [cpus, cpus, 0, 0],
            _ => [0; 4],
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn reference_time_follows_the_tsc() {
            let hz = tsc_hz();
            // One second of TSC is 10^7 units of 100 ns, within rounding.
            let t = ref_time(hz * 3) - ref_time(hz * 2);
            assert!((9_999_990..=10_000_000).contains(&t), "{t}");
            let page = tsc_page(1234);
            assert_eq!(u32::from_le_bytes(page[0..4].try_into().unwrap()), 1);
            let off = i64::from_le_bytes(page[16..24].try_into().unwrap());
            assert_eq!(off, -1234);
            assert_eq!(&cpuid(0x4000_0001, 2)[0].to_le_bytes(), b"Hv#1");
        }
    }
}

/// A local APIC in software. Hypervisor.framework on Intel emulates none,
/// and Windows 8 and later (whose only HAL is the APIC one) stop at boot
/// without it. One per processor, APIC ID = its index, joined by a [`Bus`]
/// that carries the interprocessor interrupts (fixed, NMI, INIT, startup)
/// and the I/O APIC's messages.
mod lapic {
    use super::KickSlot;
    use crate::devices::ioapic::{ApicMessage, LocalApic};
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};
    use std::time::{Duration, Instant};

    /// Default base of the APIC page (IA32_APIC_BASE).
    pub const BASE: u64 = 0xFEE0_0000;
    /// IA32_APIC_BASE: globally enabled (plus bit 8 on the bootstrap
    /// processor).
    const BASE_MSR_RESET: u64 = BASE | 1 << 11;
    const BSP: u64 = 1 << 8;
    /// The timer counts at this rate before the divider (a 100 MHz bus).
    pub const TIMER_HZ: u64 = 100_000_000;
    const MASKED: u32 = 1 << 16;

    const LVT_TIMER: usize = 0;
    const LVT_THERMAL: usize = 1;
    const LVT_PERF: usize = 2;
    const LVT_LINT0: usize = 3;
    const LVT_LINT1: usize = 4;
    const LVT_ERROR: usize = 5;
    const LVT_CMCI: usize = 6;

    struct State {
        /// APIC ID: the processor's index.
        id: u8,
        base_msr: u64,
        tpr: u32,
        svr: u32,
        ldr: u32,
        dfr: u32,
        irr: [u32; 8],
        isr: [u32; 8],
        tmr: [u32; 8],
        lvt: [u32; 7],
        esr: u32,
        icr: [u32; 2],
        divide: u32,
        initial: u32,
        /// When the current count started from `initial` (armed timer).
        start: Option<Instant>,
        nmi: bool,
        /// An INIT was received: the processor goes to wait for a startup.
        init: bool,
        /// The vector of a startup IPI received while waiting for one.
        sipi: Option<u8>,
        /// The ICR was written: the IPI goes out once the lock is released.
        ipi: bool,
    }

    impl State {
        fn reset(id: u8) -> Self {
            State {
                id,
                base_msr: BASE_MSR_RESET | if id == 0 { BSP } else { 0 },
                tpr: 0,
                svr: 0xFF,
                ldr: 0,
                dfr: 0xFFFF_FFFF,
                irr: [0; 8],
                isr: [0; 8],
                tmr: [0; 8],
                lvt: [MASKED; 7],
                esr: 0,
                icr: [0; 2],
                divide: 0,
                initial: 0,
                start: None,
                nmi: false,
                init: false,
                sipi: None,
                ipi: false,
            }
        }

        /// Whether a message for `dest` reaches this APIC: physical (its ID
        /// or broadcast) or logical (flat or cluster model).
        fn matches(&self, dest: u8, logical: bool) -> bool {
            if dest == 0xFF {
                return true;
            }
            if !logical {
                return dest == self.id;
            }
            let ldr = (self.ldr >> 24) as u8;
            if self.dfr >> 28 == 0xF {
                dest & ldr != 0
            } else {
                dest >> 4 == ldr >> 4 && dest & ldr & 0xF != 0
            }
        }

        fn hw_enabled(&self) -> bool {
            self.base_msr & 1 << 11 != 0
        }

        fn sw_enabled(&self) -> bool {
            self.hw_enabled() && self.svr & 0x100 != 0
        }

        fn highest(bits: &[u32; 8]) -> Option<u8> {
            (0..8).rev().find_map(|i| {
                let w = bits[i];
                (w != 0).then(|| (i as u32 * 32 + 31 - w.leading_zeros()) as u8)
            })
        }

        fn set(bits: &mut [u32; 8], v: u8) {
            bits[v as usize / 32] |= 1 << (v % 32);
        }

        fn clear(bits: &mut [u32; 8], v: u8) {
            bits[v as usize / 32] &= !(1 << (v % 32));
        }

        fn test(bits: &[u32; 8], v: u8) -> bool {
            bits[v as usize / 32] & 1 << (v % 32) != 0
        }

        /// Processor priority: the task priority or the class in service.
        fn ppr(&self) -> u32 {
            let isr = Self::highest(&self.isr).map_or(0, |v| v as u32 & 0xF0);
            if self.tpr & 0xF0 >= isr { self.tpr & 0xFF } else { isr }
        }

        fn accept(&mut self, vector: u8, level: bool) {
            if vector < 16 {
                self.esr |= 1 << 6; // illegal vector received
                return;
            }
            Self::set(&mut self.irr, vector);
            if level {
                Self::set(&mut self.tmr, vector);
            } else {
                Self::clear(&mut self.tmr, vector);
            }
        }

        fn divisor(&self) -> u64 {
            let v = (self.divide & 3) | (self.divide >> 1 & 4);
            if v == 7 { 1 } else { 2 << v }
        }

        fn period(&self) -> Duration {
            // Up to 2^32 counts times 128 in nanoseconds: wider than u64.
            let ticks = self.initial as u128 * self.divisor() as u128;
            Duration::from_nanos((ticks * 1_000_000_000 / TIMER_HZ as u128).max(1) as u64)
        }

        /// Raises the timer interrupt when the count has run out.
        fn poll_timer(&mut self, now: Instant) {
            let Some(start) = self.start else { return };
            let period = self.period();
            if now < start + period {
                return;
            }
            let lvt = self.lvt[LVT_TIMER];
            if lvt & MASKED == 0 && self.sw_enabled() {
                self.accept(lvt as u8, false);
            }
            self.start = if lvt >> 17 & 3 == 1 {
                // Periodic: reload; drop a backlog the guest cannot take.
                let mut next = start + period;
                if now.saturating_duration_since(next) > period * 4 {
                    next = now;
                }
                Some(next)
            } else {
                None
            };
        }

        fn deadline(&self) -> Option<Instant> {
            self.start.map(|s| s + self.period())
        }

        fn current_count(&self, now: Instant) -> u32 {
            let Some(start) = self.start else { return 0 };
            let ns = now.saturating_duration_since(start).as_nanos();
            let ticks = ns * TIMER_HZ as u128 / 1_000_000_000 / self.divisor() as u128;
            (self.initial as u128).saturating_sub(ticks) as u32
        }

        fn read(&self, off: u64, now: Instant) -> u32 {
            match off {
                0x20 => (self.id as u32) << 24,
                0x30 => 0x0005_0014,          // version 0x14, 6 LVT entries
                0x80 => self.tpr,
                0x90 => 0,                    // arbitration priority
                0xA0 => self.ppr(),
                0xD0 => self.ldr,
                0xE0 => self.dfr,
                0xF0 => self.svr,
                0x100..=0x170 => self.isr[(off as usize - 0x100) / 16],
                0x180..=0x1F0 => self.tmr[(off as usize - 0x180) / 16],
                0x200..=0x270 => self.irr[(off as usize - 0x200) / 16],
                0x280 => self.esr,
                0x2F0 => self.lvt[LVT_CMCI],
                0x300 => self.icr[0],
                0x310 => self.icr[1],
                0x320 => self.lvt[LVT_TIMER],
                0x330 => self.lvt[LVT_THERMAL],
                0x340 => self.lvt[LVT_PERF],
                0x350 => self.lvt[LVT_LINT0],
                0x360 => self.lvt[LVT_LINT1],
                0x370 => self.lvt[LVT_ERROR],
                0x380 => self.initial,
                0x390 => self.current_count(now),
                0x3E0 => self.divide,
                _ => 0,
            }
        }

        /// Returns the vector of a level-triggered interrupt that took an
        /// EOI, which the I/O APIC must hear about.
        fn write(&mut self, off: u64, v: u32, now: Instant) -> Option<u8> {
            let lvt_mask = |s: &Self, v: u32| if s.sw_enabled() { v } else { v | MASKED };
            match off {
                0x80 => self.tpr = v & 0xFF,
                0xB0 => {
                    let vector = Self::highest(&self.isr)?;
                    Self::clear(&mut self.isr, vector);
                    if Self::test(&self.tmr, vector) {
                        Self::clear(&mut self.tmr, vector);
                        return Some(vector);
                    }
                }
                0xD0 => self.ldr = v & 0xFF00_0000,
                0xE0 => self.dfr = v | 0x0FFF_FFFF,
                0xF0 => {
                    self.svr = v & 0x13FF;
                    if v & 0x100 == 0 {
                        for l in &mut self.lvt {
                            *l |= MASKED;
                        }
                    }
                }
                0x280 => self.esr = 0,
                0x2F0 => self.lvt[LVT_CMCI] = lvt_mask(self, v & 0x1_07FF),
                0x300 => {
                    self.icr[0] = v & !(1 << 12); // delivered at once
                    self.ipi = true;
                }
                0x310 => self.icr[1] = v & 0xFF00_0000,
                0x320 => self.lvt[LVT_TIMER] = lvt_mask(self, v & 0x7_00FF),
                0x330 => self.lvt[LVT_THERMAL] = lvt_mask(self, v & 0x1_07FF),
                0x340 => self.lvt[LVT_PERF] = lvt_mask(self, v & 0x1_07FF),
                0x350 => self.lvt[LVT_LINT0] = lvt_mask(self, v & 0x1_A7FF),
                0x360 => self.lvt[LVT_LINT1] = lvt_mask(self, v & 0x1_A7FF),
                0x370 => self.lvt[LVT_ERROR] = lvt_mask(self, v & 0x1_00FF),
                0x380 => {
                    self.initial = v;
                    self.start = (v != 0).then_some(now);
                }
                0x3E0 => {
                    // Keep the elapsed count across a divider change.
                    let left = self.current_count(now);
                    self.divide = v & 0xB;
                    if self.start.is_some() {
                        let done = self.initial.saturating_sub(left) as u128 * self.divisor() as u128;
                        self.start = now.checked_sub(Duration::from_nanos(
                            (done * 1_000_000_000 / TIMER_HZ as u128) as u64,
                        ));
                    }
                }
                _ => {}
            }
            None
        }
    }

    pub struct Lapic {
        state: Mutex<State>,
        /// Signalled when an interrupt arrives, for a halted processor.
        wake: Condvar,
        /// Signalled when the timer is programmed, for its watcher thread.
        timer: Condvar,
        kick: Arc<KickSlot>,
        bus: OnceLock<Weak<Bus>>,
    }

    /// The local APICs of all processors: interprocessor interrupts and the
    /// I/O APIC's messages travel here.
    pub struct Bus {
        cpus: Vec<Arc<Lapic>>,
    }

    impl Bus {
        /// One APIC per kick slot, APIC ID = position.
        pub fn new(kicks: &[Arc<KickSlot>]) -> Arc<Bus> {
            let cpus = kicks
                .iter()
                .enumerate()
                .map(|(i, k)| Arc::new(Lapic::new(i as u8, k.clone())))
                .collect();
            let bus = Arc::new(Bus { cpus });
            for c in &bus.cpus {
                let _ = c.bus.set(Arc::downgrade(&bus));
                Lapic::watch_timer(Arc::downgrade(c));
            }
            bus
        }

        pub fn cpu(&self, i: usize) -> Arc<Lapic> {
            self.cpus[i].clone()
        }

        /// The APICs a message for `dest` reaches; lowest priority takes
        /// the first of them (any one is correct).
        fn targets(&self, dest: u8, logical: bool, lowest: bool) -> Vec<&Arc<Lapic>> {
            let mut t: Vec<_> =
                self.cpus.iter().filter(|c| c.lock().matches(dest, logical)).collect();
            if lowest {
                t.truncate(1);
            }
            t
        }
    }

    impl LocalApic for Bus {
        fn deliver(&self, msg: ApicMessage) {
            for c in self.targets(msg.destination, msg.logical, msg.delivery_mode == 1) {
                c.receive(msg.delivery_mode, msg.vector, msg.level_triggered);
            }
        }
    }

    impl Lapic {
        fn new(id: u8, kick: Arc<KickSlot>) -> Self {
            Lapic {
                state: Mutex::new(State::reset(id)),
                wake: Condvar::new(),
                timer: Condvar::new(),
                kick,
                bus: OnceLock::new(),
            }
        }

        fn lock(&self) -> MutexGuard<'_, State> {
            self.state.lock().unwrap_or_else(|e| e.into_inner())
        }

        /// The state after INIT: as at power-on, the APIC ID kept, and a
        /// startup IPI that followed the INIT closely is not lost.
        pub fn reset(&self) {
            let mut s = self.lock();
            let sipi = s.sipi;
            *s = State::reset(s.id);
            s.sipi = sipi;
        }

        pub fn base_msr(&self) -> u64 {
            self.lock().base_msr
        }

        pub fn set_base_msr(&self, v: u64) {
            let mut s = self.lock();
            // Only the global enable and the base; the bootstrap flag stays.
            s.base_msr = v & (0xF_FFFF_F000 | 1 << 11) | s.base_msr & BSP;
        }

        /// The page of the APIC registers, while the APIC is enabled.
        pub fn page(&self) -> Option<u64> {
            let s = self.lock();
            s.hw_enabled().then_some(s.base_msr & 0xF_FFFF_F000)
        }

        /// The APIC is off (as at reset): only the PIC delivers.
        pub fn pic_only(&self) -> bool {
            !self.lock().sw_enabled()
        }

        /// Whether interrupts of the 8259 PIC reach the processor: with the
        /// APIC off (as at reset), or through LINT0 in ExtINT mode (the
        /// "virtual wire" of the firmware and of PIC-only systems).
        pub fn pic_passes(&self) -> bool {
            let s = self.lock();
            if !s.sw_enabled() {
                return true;
            }
            let l = s.lvt[LVT_LINT0];
            l & MASKED == 0 && l >> 8 & 7 == 7
        }

        pub fn mmio_read(&self, off: u64, data: &mut [u8]) {
            let v = self.lock().read(off & 0xFF0, Instant::now());
            let b = (v >> ((off & 3) * 8)).to_le_bytes();
            let n = data.len().min(4);
            data[..n].copy_from_slice(&b[..n]);
        }

        /// Returns the vector of a level-triggered EOI, as `State::write`.
        pub fn mmio_write(&self, off: u64, data: &[u8]) -> Option<u8> {
            let mut b = [0u8; 4];
            let n = data.len().min(4);
            b[..n].copy_from_slice(&data[..n]);
            let off = off & 0xFF0;
            let (eoi, ipi) = {
                let mut s = self.lock();
                let eoi = s.write(off, u32::from_le_bytes(b), Instant::now());
                let ipi = std::mem::take(&mut s.ipi).then_some((s.icr[0], s.icr[1]));
                (eoi, ipi)
            };
            if matches!(off, 0x320 | 0x380 | 0x3E0) {
                self.timer.notify_all();
            }
            if let Some((lo, hi)) = ipi {
                self.send_ipi(lo, hi);
            }
            eoi
        }

        /// The timer counts while the processor runs guest code, which does
        /// not exit for it: a thread per APIC sleeps until the count runs
        /// out and then kicks the processor, whose next entry raises the
        /// interrupt. It ends with the APIC.
        fn watch_timer(apic: Weak<Lapic>) {
            let _ = std::thread::Builder::new()
                .name("cardbox-apic-timer".into())
                .spawn(move || {
                    let idle = Duration::from_millis(100);
                    while let Some(a) = apic.upgrade() {
                        let s = a.lock();
                        let now = Instant::now();
                        match s.deadline() {
                            Some(d) if d <= now => {
                                drop(s);
                                a.kick();
                                // Let the processor take it before looking again.
                                std::thread::sleep(Duration::from_micros(200));
                            }
                            d => {
                                let wait = d.map_or(idle, |d| (d - now).min(idle));
                                let _ = a.timer.wait_timeout(s, wait);
                            }
                        }
                    }
                })
                .map_err(|e| log::warn!("HVF: no APIC timer thread: {e}"));
        }

        /// An interrupt command, sent once this APIC's lock is released (it
        /// may be one of the targets).
        fn send_ipi(&self, lo: u32, hi: u32) {
            let mode = (lo >> 8 & 7) as u8;
            // INIT de-assert (level, de-assert): only old processors cared.
            if mode == 5 && lo & 1 << 15 != 0 && lo & 1 << 14 == 0 {
                return;
            }
            let Some(bus) = self.bus.get().and_then(Weak::upgrade) else {
                return self.receive(mode, lo as u8, false);
            };
            let me = |c: &Arc<Lapic>| std::ptr::eq(c.as_ref(), self);
            let targets: Vec<&Arc<Lapic>> = match lo >> 18 & 3 {
                1 => bus.cpus.iter().filter(|c| me(c)).collect(),
                2 => bus.cpus.iter().collect(),
                3 => bus.cpus.iter().filter(|c| !me(c)).collect(),
                _ => bus.targets((hi >> 24) as u8, lo & 1 << 11 != 0, mode == 1),
            };
            for c in targets {
                c.receive(mode, lo as u8, false);
            }
        }

        /// An interrupt for this processor, by delivery mode.
        fn receive(&self, mode: u8, vector: u8, level: bool) {
            {
                let mut s = self.lock();
                match mode {
                    0 | 1 => s.accept(vector, level),
                    4 => s.nmi = true,
                    5 => s.init = true,
                    6 => s.sipi = Some(vector),
                    _ => return, // SMI ignored; ExtINT comes through the PIC
                }
            }
            self.kick();
        }

        /// An INIT arrived: taken, the processor resets and waits.
        pub fn take_init(&self) -> bool {
            std::mem::take(&mut self.lock().init)
        }

        /// Waits up to `max` for a startup IPI and returns its vector (the
        /// page of the code to start). One received before is dropped: a
        /// startup only counts in the waiting state.
        pub fn wait_sipi(&self, max: Duration) -> Option<u8> {
            let mut s = self.lock();
            if s.sipi.is_none() {
                s = self.wake.wait_timeout(s, max).map_or_else(|e| e.into_inner().0, |r| r.0);
            }
            s.init = false;
            s.sipi.take()
        }

        /// Forgets a startup that arrived while running (it is ignored).
        pub fn clear_sipi(&self) {
            let mut s = self.lock();
            if !s.init {
                s.sipi = None;
            }
        }

        pub fn tpr(&self) -> u32 {
            self.lock().tpr
        }

        pub fn set_tpr(&self, v: u32) {
            self.lock().tpr = v & 0xFF;
        }

        /// The class of the highest requested interrupt, when the task
        /// priority holds it back.
        pub fn blocked_class(&self) -> Option<u8> {
            let s = self.lock();
            let v = State::highest(&s.irr)?;
            (s.sw_enabled() && v as u32 & 0xF0 <= s.tpr & 0xF0).then_some(v >> 4)
        }

        /// CR8 (64-bit mode) is the task priority's class.
        pub fn set_cr8(&self, v: u64) {
            self.lock().tpr = (v as u32 & 0xF) << 4;
        }

        pub fn cr8(&self) -> u64 {
            (self.lock().tpr >> 4) as u64
        }

        /// A pending NMI, taken.
        pub fn take_nmi(&self) -> bool {
            std::mem::take(&mut self.lock().nmi)
        }

        /// The vector to deliver now, if any; `take` moves it in service.
        pub fn pending(&self, take: bool) -> Option<u8> {
            let mut s = self.lock();
            s.poll_timer(Instant::now());
            if !s.sw_enabled() {
                return None;
            }
            let v = State::highest(&s.irr)?;
            if v as u32 & 0xF0 <= s.ppr() & 0xF0 {
                return None;
            }
            if take {
                State::clear(&mut s.irr, v);
                State::set(&mut s.isr, v);
            }
            Some(v)
        }

        /// Something only the run loop can act on: an INIT or an NMI.
        pub fn has_event(&self) -> bool {
            let s = self.lock();
            s.init || s.nmi
        }

        /// Blocks until an INIT or an NMI arrives, or `max` passes.
        pub fn wait_event(&self, max: Duration) {
            let s = self.lock();
            if !(s.init || s.nmi) {
                let _ = self.wake.wait_timeout(s, max);
            }
        }

        /// Blocks a halted processor until an interrupt is requested, the
        /// timer runs out, or `max` passes.
        pub fn wait(&self, max: Duration) {
            let s = self.lock();
            let now = Instant::now();
            let until = s.deadline().map_or(now + max, |d| d.min(now + max));
            let has = State::highest(&s.irr).is_some() || s.nmi || s.init;
            if has || until <= now {
                return;
            }
            let _ = self.wake.wait_timeout(s, until - now);
        }

        fn kick(&self) {
            self.wake.notify_all();
            if self.kick.live.load(Ordering::SeqCst) {
                let id = self.kick.id.load(Ordering::SeqCst);
                unsafe {
                    let _ = super::hv_vcpu_interrupt(&id, 1);
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn priorities_eoi_and_timer() {
            let mut s = State::reset(0);
            let t0 = Instant::now();
            s.write(0xF0, 0x1FF, t0); // software enable
            s.accept(0x41, false);
            s.accept(0x93, true);
            assert_eq!(State::highest(&s.irr), Some(0x93));
            s.write(0x80, 0xA0, t0); // TPR above class 9
            assert!(0x93 & 0xF0 <= s.ppr() & 0xF0);
            s.write(0x80, 0, t0);
            State::clear(&mut s.irr, 0x93);
            State::set(&mut s.isr, 0x93);
            assert_eq!(s.ppr(), 0x90, "in service sets the priority");
            assert_eq!(s.write(0xB0, 0, t0), Some(0x93), "level EOI reported");
            assert_eq!(s.ppr(), 0);
            // One-shot timer, divide by 1: 1000 ticks = 10 us.
            s.write(0x3E0, 0xB, t0);
            s.write(0x320, 0x30, t0);
            s.write(0x380, 1000, t0);
            assert!(s.current_count(t0) == 1000);
            s.poll_timer(t0 + Duration::from_micros(20));
            assert!(State::test(&s.irr, 0x30));
            assert!(s.start.is_none(), "one-shot");
            // The longest count, divided by 128, does not overflow.
            s.write(0x3E0, 0xA, t0);
            s.write(0x380, u32::MAX, t0);
            assert!(s.period() > Duration::from_secs(5000));
            assert_eq!(s.current_count(t0), u32::MAX);
        }

        fn slot() -> Arc<KickSlot> {
            Arc::new(KickSlot {
                id: std::sync::atomic::AtomicU32::new(0),
                live: std::sync::atomic::AtomicBool::new(false),
            })
        }

        #[test]
        fn ipis_between_processors() {
            let bus = Bus::new(&[slot(), slot()]);
            let (bsp, ap) = (bus.cpu(0), bus.cpu(1));
            assert_eq!(bsp.base_msr() & BSP, BSP);
            assert_eq!(ap.base_msr() & BSP, 0);
            let mut id = [0u8; 4];
            ap.mmio_read(0x20, &mut id);
            assert_eq!(id[3], 1, "APIC ID = index");
            for c in [&bsp, &ap] {
                c.mmio_write(0xF0, &0x1FFu32.to_le_bytes()); // software enable
            }
            // Self IPI.
            bsp.mmio_write(0x300, &0x4_0055u32.to_le_bytes());
            assert_eq!(bsp.pending(false), Some(0x55));
            assert_eq!(ap.pending(false), None);
            // Fixed IPI to physical ID 1.
            bsp.mmio_write(0x310, &(1u32 << 24).to_le_bytes());
            bsp.mmio_write(0x300, &0x0066u32.to_le_bytes());
            assert_eq!(ap.pending(false), Some(0x66));
            // INIT then startup at page 0x9A, to all but self.
            bsp.mmio_write(0x300, &0xC_4500u32.to_le_bytes());
            assert!(ap.take_init());
            assert!(!bsp.take_init());
            bsp.mmio_write(0x300, &0xC_069Au32.to_le_bytes());
            assert_eq!(ap.wait_sipi(Duration::from_millis(1)), Some(0x9A));
            // Logical flat: LDR bit 1 on the AP.
            ap.mmio_write(0xD0, &(2u32 << 24).to_le_bytes());
            bsp.mmio_write(0x310, &(2u32 << 24).to_le_bytes());
            bsp.mmio_write(0x300, &0x0877u32.to_le_bytes());
            assert_eq!(ap.pending(true), Some(0x77));
            // The I/O APIC: lowest priority to a logical group reaches one.
            bsp.mmio_write(0xD0, &(2u32 << 24).to_le_bytes());
            bus.deliver(ApicMessage {
                vector: 0x88,
                delivery_mode: 1,
                destination: 2,
                logical: true,
                level_triggered: false,
            });
            let got = [bsp.pending(false), ap.pending(false)];
            assert_eq!(got.iter().filter(|v| **v == Some(0x88)).count(), 1);
        }
    }
}
