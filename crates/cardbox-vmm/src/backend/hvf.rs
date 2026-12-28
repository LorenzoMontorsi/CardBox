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

const VMCS_EXIT_REASON: u32 = 0x4402;
const VMCS_EXIT_INSTRUCTION_LENGTH: u32 = 0x440C;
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
const EXIT_RDMSR: u64 = 31;
const EXIT_WRMSR: u64 = 32;
const EXIT_EPT_VIOLATION: u64 = 48;
const EXIT_EPT_MISCONFIG: u64 = 49;
const EXIT_WBINVD: u64 = 54;
const EXIT_XSETBV: u64 = 55;

// Interruptibility-state blocking bits.
const INT_BLOCK_STI: u64 = 1 << 0;
const INT_BLOCK_MOVSS: u64 = 1 << 1;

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
    /// Where each region is mapped, guarded for the movable BARs.
    mapped: Mutex<Vec<Option<u64>>>,
    mem_generation: AtomicU64,
}

static VM_LIVE: AtomicBool = AtomicBool::new(false);

impl Vm {
    fn map_region(r: &Region, gpa: u64) -> Result<()> {
        // TODO: honour r.read_only once the EPT-mapping quirk is understood;
        // for now map read/write/execute so the mapping takes effect.
        let flags = HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC;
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
    /// 0 for the single PIC-only processor.
    index: u32,
    /// The Hypervisor.framework vCPU id, created lazily on the run thread.
    id: Option<HvVcpuid>,
    kick: Arc<KickSlot>,
    /// Boot state stored by `set_boot_state`, applied on the run thread.
    boot: Option<BootState>,
    stats: Stats,
    /// Diagnostic port-I/O histogram, filled only when CB_HVF_IOHIST is set.
    io_hist: std::collections::HashMap<u16, u64>,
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
        if count > 1 {
            log::warn!("HVF backend runs 1 vCPU (PIC only) instead of {count}");
        }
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
            mapped: Mutex::new(mem.regions().iter().map(|r| r.gpa()).collect()),
            mem_generation: AtomicU64::new(mem.generation()),
            mem: mem.clone(),
        });
        Ok(vec![HvfVcpu {
            vm,
            mem,
            index: 0,
            id: None,
            kick: Arc::new(KickSlot {
                id: AtomicU32::new(0),
                live: AtomicBool::new(false),
            }),
            boot: None,
            stats: Stats::default(),
            io_hist: std::collections::HashMap::new(),
        }])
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
        // Map guest memory now, on the run thread, after the vCPU exists.
        for r in self.mem.regions() {
            if let Some(gpa) = r.gpa() {
                Vm::map_region(r, gpa)?;
            }
        }
        self.setup_vmcs()?;
        let boot = self.boot.take().unwrap_or_else(BootState::reset);
        self.apply_boot_state(&boot)?;
        self.kick.id.store(id, Ordering::SeqCst);
        self.kick.live.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn setup_vmcs(&self) -> Result<()> {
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
        self.vmwrite(
            VMCS_PRI_PROC_BASED_CTLS,
            add(
                proc1,
                read_cap(HV_VMX_CAP_PROCBASED)?,
                CPU_HLT_EXITING | CPU_UNCOND_IO_EXITING | CPU_ACTIVATE_SECONDARY,
            ),
        )?;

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
        self.vmwrite(VMCS_EXCEPTION_BITMAP, 0)?;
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
        Ok(())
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
                    _ => {
                        return Err(VmmError::Backend(format!(
                            "HVF: unsupported MMIO opcode 0f {op2:#x} at rip {rip:#x} gpa {gpa:#x}"
                        )))
                    }
                }
            } else {
                match op {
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
        if !io.interrupt_pending() {
            return Ok(());
        }
        if self.interruptible()? {
            if let Some(vector) = io.acknowledge_interrupt() {
                self.vmwrite(VMCS_ENTRY_INTR_INFO, ext_int_entry(vector))?;
                self.stats.injected += 1;
            }
            self.set_intr_window(false)
        } else {
            self.set_intr_window(true)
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
        // SAFETY: CPUID is always available on x86-64.
        #[allow(unused_unsafe)]
        let host = unsafe { std::arch::x86_64::__cpuid_count(leaf, subleaf) };
        let mut r = [host.eax, host.ebx, host.ecx, host.edx];
        if leaf == 1 {
            // Hide x2APIC, TSC deadline, MONITOR/MWAIT and the local APIC
            // (PIC only).
            r[2] &= !(1 << 3 | 1 << 21 | 1 << 24);
            r[3] &= !(1 << 9);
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
        r = crate::cpu::cpuid_topology(leaf, subleaf, self.index, 1, amd, r);
        self.set_reg(HV_X86_RAX, r[0] as u64)?;
        self.set_reg(HV_X86_RBX, r[1] as u64)?;
        self.set_reg(HV_X86_RCX, r[2] as u64)?;
        self.set_reg(HV_X86_RDX, r[3] as u64)?;
        self.stats.cpuid += 1;
        self.advance_rip()
    }

    fn handle_rdmsr(&mut self) -> Result<()> {
        let msr = self.reg(HV_X86_RCX)? as u32;
        self.stats.msr += 1;
        if msr == 0xC000_0080 {
            // IA32_EFER, trapped (not native).
            let efer = self.vmread(VMCS_GUEST_IA32_EFER)?;
            self.set_reg(HV_X86_RAX, efer & 0xFFFF_FFFF)?;
            self.set_reg(HV_X86_RDX, efer >> 32)?;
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
        // Unknown MSR writes are ignored (see handle_rdmsr).
        let _ = value;
        self.advance_rip()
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
        if !self.io_hist.is_empty() || std::env::var_os("CB_HVF_IOHIST").is_some() {
            *self.io_hist.entry(port).or_insert(0) += 1;
        }
        if string {
            return self.handle_string_io(io, size, is_in, rep, port);
        }
        let mask = crate::devices::size_mask(size) as u64;
        let trace = std::env::var_os("CB_HVF_IOTRACE").is_some()
            && (300_000..300_400).contains(&self.stats.io);
        if is_in {
            let v = io.io_in(port, size) as u64 & mask;
            if trace {
                log::debug!("IO in  {port:#06x}/{size} = {v:#x}");
            }
            let rax = self.reg(HV_X86_RAX)?;
            self.set_reg(HV_X86_RAX, (rax & !mask) | v)?;
        } else {
            let rax = self.reg(HV_X86_RAX)?;
            let v = rax & mask;
            if trace {
                log::debug!("IO out {port:#06x}/{size} = {v:#x}");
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
        while count > 0 {
            // `base + index` is the linear address; translate it through the
            // guest page tables (identity when paging is off) so the transfer
            // lands at the right guest-physical page.
            let addr = base.wrapping_add(index);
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
            self.vm.sync_memory()?;
            self.inject_interrupt(io)?;
            // The guest may have turned on long mode since the last entry
            // (CR0.PG is not trapped), so keep the "IA-32e mode guest" entry
            // control in step with the saved EFER.LMA or entry fails.
            self.sync_entry_long_mode()?;

            let rc = unsafe { hv_vcpu_run(self.id()) };
            if rc != HV_SUCCESS {
                return Err(VmmError::Backend(format!("hv_vcpu_run failed: {rc:#x}")));
            }
            self.stats.exits += 1;
            let reason = self.vmread(VMCS_EXIT_REASON)? & 0xFFFF;
            match reason {
                EXIT_IO => self.handle_io(io)?,
                EXIT_HLT => {
                    self.stats.halt += 1;
                    if self.reg(HV_X86_RFLAGS)? & RFLAGS_IF == 0 {
                        return Ok(CpuExit::Halted);
                    }
                    self.advance_rip()?;
                    io.wait_for_interrupt();
                }
                EXIT_CPUID => self.handle_cpuid()?,
                EXIT_RDMSR => self.handle_rdmsr()?,
                EXIT_WRMSR => self.handle_wrmsr()?,
                EXIT_INTR_WINDOW => self.set_intr_window(false)?,
                EXIT_EXT_INTR => {} // a host interrupt: re-enter the guest
                EXIT_TRIPLE_FAULT => return Ok(CpuExit::Shutdown),
                EXIT_EPT_VIOLATION | EXIT_EPT_MISCONFIG => {
                    let gpa = self.vmread(VMCS_GUEST_PHYSICAL_ADDRESS)?;
                    let rip = self.reg(HV_X86_RIP).unwrap_or(0);
                    if self.mem.is_mapped(gpa, 1) {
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
                    self.emulate_mmio(gpa, io)?;
                }
                EXIT_EXCEPTION => {
                    return Err(VmmError::Backend(format!(
                        "HVF: unexpected exception exit at rip {:#x}",
                        self.reg(HV_X86_RIP).unwrap_or(0)
                    )));
                }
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
                    let g = |f: u32| self.vmread(f).unwrap_or(0);
                    let seg = |s: u32, b: u32, l: u32, a: u32| {
                        format!("sel={:#06x} base={:#x} lim={:#x} ar={:#x}", g(s), g(b), g(l), g(a))
                    };
                    let dump = format!(
                        "VM-entry fail (invalid guest state) rip={:#x} qual={:#x}\n \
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
                    );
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

    fn registers(&mut self) -> Result<Registers> {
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

    fn kicker(&self) -> Kicker {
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
