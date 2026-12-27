//! Windows Hypervisor Platform backend.
//!
//! `winhvplatform.dll` and `winhvemulation.dll` are loaded at run time so
//! that CardBox still starts (and falls back to the interpreter) on systems
//! where the optional "Windows Hypervisor Platform" feature is missing.
//!
//! * Port I/O: simple IN/OUT are handled inline; string I/O (INS/OUTS) and
//!   MMIO go through the WHP instruction emulator, which decodes the
//!   instruction and walks the guest page tables.
//! * Interrupts: when available the hypervisor emulates the local APIC
//!   (xAPIC mode, which also handles HLT); I/O APIC messages go in with
//!   `WHvRequestInterrupt` and the PIC output as an ExtINT pending event.
//!   Without it the PIC vector is injected through the pending
//!   interruption register. Either way, when the guest cannot take the
//!   PIC interrupt yet an interrupt-window exit is requested.

#![allow(non_upper_case_globals)]

use super::{ApicMessage, ApicSink, CpuExit, IoHandler, Kicker, LocalApic, Vcpu};
use crate::cpu::{BootState, Registers};
use crate::memory::{GuestMemory, Region};
use crate::{Result, VmmError};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use windows::Win32::Foundation::S_OK;
use windows::Win32::System::Hypervisor::*;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{HRESULT, s, w};

type PartitionHandle = WHV_PARTITION_HANDLE;
type Emulator = *mut c_void;

#[allow(non_snake_case)]
struct Api {
    GetCapability:
        unsafe extern "system" fn(WHV_CAPABILITY_CODE, *mut c_void, u32, *mut u32) -> HRESULT,
    CreatePartition: unsafe extern "system" fn(*mut PartitionHandle) -> HRESULT,
    SetupPartition: unsafe extern "system" fn(PartitionHandle) -> HRESULT,
    DeletePartition: unsafe extern "system" fn(PartitionHandle) -> HRESULT,
    SetPartitionProperty: unsafe extern "system" fn(
        PartitionHandle,
        WHV_PARTITION_PROPERTY_CODE,
        *const c_void,
        u32,
    ) -> HRESULT,
    MapGpaRange: unsafe extern "system" fn(
        PartitionHandle,
        *const c_void,
        u64,
        u64,
        WHV_MAP_GPA_RANGE_FLAGS,
    ) -> HRESULT,
    UnmapGpaRange: unsafe extern "system" fn(PartitionHandle, u64, u64) -> HRESULT,
    CreateVirtualProcessor: unsafe extern "system" fn(PartitionHandle, u32, u32) -> HRESULT,
    DeleteVirtualProcessor: unsafe extern "system" fn(PartitionHandle, u32) -> HRESULT,
    RunVirtualProcessor:
        unsafe extern "system" fn(PartitionHandle, u32, *mut c_void, u32) -> HRESULT,
    CancelRunVirtualProcessor: unsafe extern "system" fn(PartitionHandle, u32, u32) -> HRESULT,
    GetVirtualProcessorRegisters: unsafe extern "system" fn(
        PartitionHandle,
        u32,
        *const WHV_REGISTER_NAME,
        u32,
        *mut WHV_REGISTER_VALUE,
    ) -> HRESULT,
    SetVirtualProcessorRegisters: unsafe extern "system" fn(
        PartitionHandle,
        u32,
        *const WHV_REGISTER_NAME,
        u32,
        *const WHV_REGISTER_VALUE,
    ) -> HRESULT,
    TranslateGva: unsafe extern "system" fn(
        PartitionHandle,
        u32,
        u64,
        WHV_TRANSLATE_GVA_FLAGS,
        *mut WHV_TRANSLATE_GVA_RESULT,
        *mut u64,
    ) -> HRESULT,
    RequestInterrupt:
        unsafe extern "system" fn(PartitionHandle, *const WHV_INTERRUPT_CONTROL, u32) -> HRESULT,
    EmulatorCreate:
        unsafe extern "system" fn(*const WHV_EMULATOR_CALLBACKS, *mut Emulator) -> HRESULT,
    EmulatorDestroy: unsafe extern "system" fn(Emulator) -> HRESULT,
    EmulatorTryIo: unsafe extern "system" fn(
        Emulator,
        *const c_void,
        *const WHV_VP_EXIT_CONTEXT,
        *const WHV_X64_IO_PORT_ACCESS_CONTEXT,
        *mut WHV_EMULATOR_STATUS,
    ) -> HRESULT,
    EmulatorTryMmio: unsafe extern "system" fn(
        Emulator,
        *const c_void,
        *const WHV_VP_EXIT_CONTEXT,
        *const WHV_MEMORY_ACCESS_CONTEXT,
        *mut WHV_EMULATOR_STATUS,
    ) -> HRESULT,
    // For saved states; missing on old Windows versions.
    GetLapicState: Option<GetStateFn>,
    SetLapicState: Option<SetStateFn>,
    GetXsaveState: Option<GetStateFn>,
    SetXsaveState: Option<SetStateFn>,
    // Windows 10 1903 and later.
    SuspendPartitionTime: Option<unsafe extern "system" fn(PartitionHandle) -> HRESULT>,
    ResumePartitionTime: Option<unsafe extern "system" fn(PartitionHandle) -> HRESULT>,
}

type GetStateFn =
    unsafe extern "system" fn(PartitionHandle, u32, *mut c_void, u32, *mut u32) -> HRESULT;
type SetStateFn = unsafe extern "system" fn(PartitionHandle, u32, *const c_void, u32) -> HRESULT;

fn api() -> std::result::Result<&'static Api, String> {
    static API: OnceLock<std::result::Result<Api, String>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let hv = LoadLibraryW(w!("winhvplatform.dll")).map_err(|_| {
            "winhvplatform.dll not found: enable the \"Windows Hypervisor Platform\" feature"
                .to_string()
        })?;
        let emu = LoadLibraryW(w!("winhvemulation.dll"))
            .map_err(|_| "winhvemulation.dll not found".to_string())?;
        macro_rules! load {
            ($lib:expr, $name:literal) => {
                std::mem::transmute(
                    GetProcAddress($lib, s!($name)).ok_or_else(|| format!("missing {}", $name))?,
                )
            };
        }
        Ok(Api {
            GetCapability: load!(hv, "WHvGetCapability"),
            CreatePartition: load!(hv, "WHvCreatePartition"),
            SetupPartition: load!(hv, "WHvSetupPartition"),
            DeletePartition: load!(hv, "WHvDeletePartition"),
            SetPartitionProperty: load!(hv, "WHvSetPartitionProperty"),
            MapGpaRange: load!(hv, "WHvMapGpaRange"),
            UnmapGpaRange: load!(hv, "WHvUnmapGpaRange"),
            CreateVirtualProcessor: load!(hv, "WHvCreateVirtualProcessor"),
            DeleteVirtualProcessor: load!(hv, "WHvDeleteVirtualProcessor"),
            RunVirtualProcessor: load!(hv, "WHvRunVirtualProcessor"),
            CancelRunVirtualProcessor: load!(hv, "WHvCancelRunVirtualProcessor"),
            GetVirtualProcessorRegisters: load!(hv, "WHvGetVirtualProcessorRegisters"),
            SetVirtualProcessorRegisters: load!(hv, "WHvSetVirtualProcessorRegisters"),
            TranslateGva: load!(hv, "WHvTranslateGva"),
            RequestInterrupt: load!(hv, "WHvRequestInterrupt"),
            EmulatorCreate: load!(emu, "WHvEmulatorCreateEmulator"),
            EmulatorDestroy: load!(emu, "WHvEmulatorDestroyEmulator"),
            EmulatorTryIo: load!(emu, "WHvEmulatorTryIoEmulation"),
            EmulatorTryMmio: load!(emu, "WHvEmulatorTryMmioEmulation"),
            GetLapicState: GetProcAddress(
                hv,
                s!("WHvGetVirtualProcessorInterruptControllerState2"),
            )
            .map(|f| std::mem::transmute(f)),
            SetLapicState: GetProcAddress(
                hv,
                s!("WHvSetVirtualProcessorInterruptControllerState2"),
            )
            .map(|f| std::mem::transmute(f)),
            GetXsaveState: GetProcAddress(hv, s!("WHvGetVirtualProcessorXsaveState"))
                .map(|f| std::mem::transmute(f)),
            SetXsaveState: GetProcAddress(hv, s!("WHvSetVirtualProcessorXsaveState"))
                .map(|f| std::mem::transmute(f)),
            SuspendPartitionTime: GetProcAddress(hv, s!("WHvSuspendPartitionTime"))
                .map(|f| std::mem::transmute(f)),
            ResumePartitionTime: GetProcAddress(hv, s!("WHvResumePartitionTime"))
                .map(|f| std::mem::transmute(f)),
        })
    })
    .as_ref()
    .map_err(Clone::clone)
}

fn check(what: &str, hr: HRESULT) -> Result<()> {
    if hr.is_ok() {
        Ok(())
    } else {
        Err(VmmError::Backend(format!(
            "{what} failed: {}",
            windows::core::Error::from(hr).message()
        )))
    }
}

/// Checks that WHP is installed and the hypervisor is running.
/// Whether the hypervisor can emulate the local APIC (Windows 10 1803+).
fn local_apic_available(api: &Api) -> bool {
    let mut features: u64 = 0;
    let hr = unsafe {
        (api.GetCapability)(
            WHvCapabilityCodeFeatures,
            &mut features as *mut u64 as *mut c_void,
            8,
            std::ptr::null_mut(),
        )
    };
    hr.is_ok() && features & (1 << 1) != 0 // LocalApicEmulation
}

pub fn probe() -> std::result::Result<(), String> {
    let api = api()?;
    let mut present: u32 = 0;
    let hr = unsafe {
        (api.GetCapability)(
            WHvCapabilityCodeHypervisorPresent,
            &mut present as *mut u32 as *mut c_void,
            4,
            std::ptr::null_mut(),
        )
    };
    if hr.is_err() {
        return Err(format!(
            "WHvGetCapability failed: {}",
            windows::core::Error::from(hr).message()
        ));
    }
    if present == 0 {
        return Err("the hypervisor is not running (enable virtualization in the firmware and Windows features)".into());
    }
    Ok(())
}

/// The partition is deleted on drop; kickers created earlier must not use
/// the handle afterwards, so they check `alive` under the lock.
struct Shared {
    alive: Mutex<bool>,
    partition: PartitionHandle,
    /// Virtual processors not yet deleted: the last one deletes the
    /// partition.
    live_vps: AtomicUsize,
    /// Where each memory region is mapped in the partition.
    mapped: Mutex<Vec<Option<u64>>>,
    mem_generation: AtomicU64,
}

unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

pub struct WhpVcpu {
    api: &'static Api,
    shared: Arc<Shared>,
    /// Virtual processor index (= APIC ID).
    vp: u32,
    /// Processors in the partition.
    count: u32,
    /// CPUID leaves with topology information exit to us.
    cpuid_exits: bool,
    mem: Arc<GuestMemory>,
    emulator: Emulator,
    stats: Stats,
    /// The hypervisor emulates the local APIC (xAPIC mode).
    apic: bool,
    /// An interrupt-window exit said the guest can take an ExtINT now.
    pic_window: bool,
    /// A legacy PIC ExtINT vector acknowledged from the PIC but not yet
    /// deliverable (the guest had interrupts disabled): injected once a
    /// window opens, so it is never lost nor left queued while undeliverable.
    held_ext_int: Option<u8>,
    /// We injected an ExtINT event that the hypervisor may not have delivered
    /// yet (the kicker can cancel the delivering run). While set, the vCPU
    /// polices the queued event every iteration even when no new interrupt is
    /// pending, withdrawing it if the guest has since become uninterruptible.
    event_pending: bool,
    /// Last time `trace_state` logged.
    traced: std::time::Instant,
}

// SAFETY: the emulator handle is only used by the thread running this
// vCPU; WHP partition and VP handles may be used from any thread.
unsafe impl Send for WhpVcpu {}

fn map_region(api: &Api, part: PartitionHandle, r: &Region, gpa: u64) -> Result<()> {
    let mut flags = WHvMapGpaRangeFlagRead.0 | WHvMapGpaRangeFlagExecute.0;
    if !r.read_only {
        flags |= WHvMapGpaRangeFlagWrite.0;
    }
    check("WHvMapGpaRange", unsafe {
        (api.MapGpaRange)(
            part,
            r.host_ptr() as *const c_void,
            gpa,
            r.size,
            WHV_MAP_GPA_RANGE_FLAGS(flags),
        )
    })
}

/// Exit counters, logged at debug level when the vCPU is dropped.
#[derive(Default, Debug)]
struct Stats {
    exits: u64,
    io: u64,
    string_fast: u64,
    string_fast_elements: u64,
    string_emulated: u64,
    mmio: u64,
    halt: u64,
    interrupt_window: u64,
    canceled: u64,
    injected: u64,
    apic_eoi: u64,
}

/// WHP allows only one live partition per process: a second one fails in
/// WHvMapGpaRange with "another partition with the same name already
/// exists". CardBox therefore runs one VM per process, like VirtualBox.
static PARTITION_LIVE: AtomicBool = AtomicBool::new(false);

/// `WHV_REGISTER_VALUE` is 16-byte aligned in C (it holds 128-bit values)
/// and WHP reads it with aligned SSE loads; the Rust binding is only
/// 8-byte aligned, so arrays passed to WHP must be over-aligned. A
/// misaligned array faults inside WHP depending on the stack layout.
#[repr(C, align(16))]
struct Aligned<T>(T);

const PENDING_INT_VALID: u64 = 1;
const RFLAGS_IF: u64 = 1 << 9;

fn reg64(v: u64) -> WHV_REGISTER_VALUE {
    WHV_REGISTER_VALUE { Reg64: v }
}

fn segment(selector: u16, base: u64, code: bool) -> WHV_REGISTER_VALUE {
    WHV_REGISTER_VALUE {
        Segment: WHV_X64_SEGMENT_REGISTER {
            Base: base,
            Limit: 0xFFFF,
            Selector: selector,
            Anonymous: WHV_X64_SEGMENT_REGISTER_0 {
                Attributes: if code { 0x9B } else { 0x93 },
            },
        },
    }
}

/// Context handed to the emulator callbacks.
struct EmuContext<'a> {
    vcpu: &'a WhpVcpu,
    io: &'a mut dyn IoHandler,
}

unsafe extern "system" fn emu_io(
    ctx: *const c_void,
    access: *mut WHV_EMULATOR_IO_ACCESS_INFO,
) -> HRESULT {
    let ctx = unsafe { &mut *(ctx as *mut EmuContext) };
    let a = unsafe { &mut *access };
    let size = a.AccessSize as u8;
    if a.Direction == 0 {
        a.Data = ctx.io.io_in(a.Port, size);
    } else {
        ctx.io.io_out(a.Port, size, a.Data);
    }
    S_OK
}

unsafe extern "system" fn emu_memory(
    ctx: *const c_void,
    access: *mut WHV_EMULATOR_MEMORY_ACCESS_INFO,
) -> HRESULT {
    let ctx = unsafe { &mut *(ctx as *mut EmuContext) };
    let a = unsafe { &mut *access };
    let n = (a.AccessSize as usize).min(8);
    let data = &mut a.Data[..n];
    let mem = &ctx.vcpu.mem;
    if a.Direction == 0 {
        if !mem.read(a.GpaAddress, data) {
            ctx.io.mmio_read(a.GpaAddress, data);
        }
    } else if mem.is_mapped(a.GpaAddress, n) && !mem.is_read_only(a.GpaAddress, n) {
        mem.write(a.GpaAddress, data);
    } else {
        ctx.io.mmio_write(a.GpaAddress, data);
    }
    S_OK
}

unsafe extern "system" fn emu_get_regs(
    ctx: *const c_void,
    names: *const WHV_REGISTER_NAME,
    count: u32,
    values: *mut WHV_REGISTER_VALUE,
) -> HRESULT {
    let ctx = unsafe { &*(ctx as *const EmuContext) };
    unsafe {
        (ctx.vcpu.api.GetVirtualProcessorRegisters)(
            ctx.vcpu.part(),
            ctx.vcpu.vp,
            names,
            count,
            values,
        )
    }
}

unsafe extern "system" fn emu_set_regs(
    ctx: *const c_void,
    names: *const WHV_REGISTER_NAME,
    count: u32,
    values: *const WHV_REGISTER_VALUE,
) -> HRESULT {
    let ctx = unsafe { &*(ctx as *const EmuContext) };
    unsafe {
        (ctx.vcpu.api.SetVirtualProcessorRegisters)(
            ctx.vcpu.part(),
            ctx.vcpu.vp,
            names,
            count,
            values,
        )
    }
}

unsafe extern "system" fn emu_translate(
    ctx: *const c_void,
    gva: u64,
    flags: WHV_TRANSLATE_GVA_FLAGS,
    result: *mut WHV_TRANSLATE_GVA_RESULT_CODE,
    gpa: *mut u64,
) -> HRESULT {
    let ctx = unsafe { &*(ctx as *const EmuContext) };
    let mut r = WHV_TRANSLATE_GVA_RESULT::default();
    let hr = unsafe {
        (ctx.vcpu.api.TranslateGva)(ctx.vcpu.part(), ctx.vcpu.vp, gva, flags, &mut r, gpa)
    };
    if hr.is_ok() {
        unsafe { *result = r.ResultCode };
    }
    hr
}

/// CPUID leaves the guest sees differently from the host. There is no
/// local APIC unless the hypervisor emulates one (`apic`); x2APIC and the
/// TSC deadline timer are always hidden (the xAPIC mode supports neither),
/// as are MONITOR/MWAIT, which WHP does not let guests execute. The CPU
/// reports itself as a single-core package with APIC ID 0.
fn cpuid_overrides(apic: bool) -> [WHV_X64_CPUID_RESULT; 1] {
    // SAFETY: CPUID is always available on x86-64.
    #[allow(unused_unsafe)] // safe since Rust 1.94, unsafe before
    let l1 = unsafe { std::arch::x86_64::__cpuid(1) };
    [WHV_X64_CPUID_RESULT {
        Function: 1,
        Reserved: [0; 3],
        Eax: l1.eax,
        Ebx: (l1.ebx & 0x0000_FFFF) | 1 << 16,
        Ecx: l1.ecx & !(1 << 3 | 1 << 21 | 1 << 24),
        Edx: if apic {
            l1.edx & !(1 << 28)
        } else {
            l1.edx & !(1 << 9 | 1 << 28)
        },
    }]
}

/// The hypervisor's local APIC, reached from device threads.
struct WhpLapic {
    api: &'static Api,
    shared: Arc<Shared>,
}

impl LocalApic for WhpLapic {
    fn deliver(&self, m: ApicMessage) {
        if m.vector < 16 && m.delivery_mode == 0 {
            return; // illegal vector for fixed delivery
        }
        let alive = self.shared.alive.lock().unwrap();
        if !*alive {
            return;
        }
        let control = WHV_INTERRUPT_CONTROL {
            // Type (bits 0-7), DestinationMode (8-11), TriggerMode (12-15).
            _bitfield: m.delivery_mode as u64
                | (m.logical as u64) << 8
                | (m.level_triggered as u64) << 12,
            Destination: m.destination as u32,
            Vector: m.vector as u32,
        };
        let hr = unsafe {
            (self.api.RequestInterrupt)(
                self.shared.partition,
                &control,
                std::mem::size_of::<WHV_INTERRUPT_CONTROL>() as u32,
            )
        };
        if hr != S_OK {
            log::debug!("WHvRequestInterrupt({m:?}) failed: {hr:?}");
        }
    }
}

/// The emulator keeps a pointer to this table, so it must outlive it.
static CALLBACKS: WHV_EMULATOR_CALLBACKS = WHV_EMULATOR_CALLBACKS {
    Size: std::mem::size_of::<WHV_EMULATOR_CALLBACKS>() as u32,
    Reserved: 0,
    WHvEmulatorIoPortCallback: Some(emu_io),
    WHvEmulatorMemoryCallback: Some(emu_memory),
    WHvEmulatorGetVirtualProcessorRegisters: Some(emu_get_regs),
    WHvEmulatorSetVirtualProcessorRegisters: Some(emu_set_regs),
    WHvEmulatorTranslateGvaPage: Some(emu_translate),
};

/// Registers kept in a saved state, in the order they are restored.
const STATE_REGISTERS: &[WHV_REGISTER_NAME] = &[
    WHvX64RegisterApicBase,
    WHvX64RegisterEfer,
    WHvX64RegisterCr0,
    WHvX64RegisterCr2,
    WHvX64RegisterCr3,
    WHvX64RegisterCr4,
    WHvX64RegisterCr8,
    WHvX64RegisterXCr0,
    // Supervisor XSAVE components: XRSTORS faults without them.
    WHvX64RegisterXss,
    WHvX64RegisterXfd,
    WHvX64RegisterXfdErr,
    WHvX64RegisterUCet,
    WHvX64RegisterSCet,
    WHvX64RegisterSsp,
    WHvX64RegisterPl0Ssp,
    WHvX64RegisterPl1Ssp,
    WHvX64RegisterPl2Ssp,
    WHvX64RegisterPl3Ssp,
    WHvX64RegisterInterruptSspTableAddr,
    WHvX64RegisterTscAdjust,
    WHvX64RegisterTsxCtrl,
    WHvX64RegisterUmwaitControl,
    WHvX64RegisterBndcfgs,
    WHvX64RegisterRax,
    WHvX64RegisterRcx,
    WHvX64RegisterRdx,
    WHvX64RegisterRbx,
    WHvX64RegisterRsp,
    WHvX64RegisterRbp,
    WHvX64RegisterRsi,
    WHvX64RegisterRdi,
    WHvX64RegisterR8,
    WHvX64RegisterR9,
    WHvX64RegisterR10,
    WHvX64RegisterR11,
    WHvX64RegisterR12,
    WHvX64RegisterR13,
    WHvX64RegisterR14,
    WHvX64RegisterR15,
    WHvX64RegisterRip,
    WHvX64RegisterRflags,
    WHvX64RegisterEs,
    WHvX64RegisterCs,
    WHvX64RegisterSs,
    WHvX64RegisterDs,
    WHvX64RegisterFs,
    WHvX64RegisterGs,
    WHvX64RegisterLdtr,
    WHvX64RegisterTr,
    WHvX64RegisterIdtr,
    WHvX64RegisterGdtr,
    WHvX64RegisterDr0,
    WHvX64RegisterDr1,
    WHvX64RegisterDr2,
    WHvX64RegisterDr3,
    WHvX64RegisterDr6,
    WHvX64RegisterDr7,
    WHvX64RegisterPat,
    WHvX64RegisterKernelGsBase,
    WHvX64RegisterSysenterCs,
    WHvX64RegisterSysenterEip,
    WHvX64RegisterSysenterEsp,
    WHvX64RegisterStar,
    WHvX64RegisterLstar,
    WHvX64RegisterCstar,
    WHvX64RegisterSfmask,
    WHvX64RegisterTscAux,
    WHvX64RegisterSpecCtrl,
    WHvX64RegisterMsrMtrrDefType,
    WHvX64RegisterMsrMtrrPhysBase0,
    WHvX64RegisterMsrMtrrPhysMask0,
    WHvX64RegisterMsrMtrrPhysBase1,
    WHvX64RegisterMsrMtrrPhysMask1,
    WHvX64RegisterMsrMtrrPhysBase2,
    WHvX64RegisterMsrMtrrPhysMask2,
    WHvX64RegisterMsrMtrrPhysBase3,
    WHvX64RegisterMsrMtrrPhysMask3,
    WHvX64RegisterMsrMtrrPhysBase4,
    WHvX64RegisterMsrMtrrPhysMask4,
    WHvX64RegisterMsrMtrrPhysBase5,
    WHvX64RegisterMsrMtrrPhysMask5,
    WHvX64RegisterMsrMtrrPhysBase6,
    WHvX64RegisterMsrMtrrPhysMask6,
    WHvX64RegisterMsrMtrrPhysBase7,
    WHvX64RegisterMsrMtrrPhysMask7,
    WHvX64RegisterMsrMtrrFix64k00000,
    WHvX64RegisterMsrMtrrFix16k80000,
    WHvX64RegisterMsrMtrrFix16kA0000,
    WHvX64RegisterMsrMtrrFix4kC0000,
    WHvX64RegisterMsrMtrrFix4kC8000,
    WHvX64RegisterMsrMtrrFix4kD0000,
    WHvX64RegisterMsrMtrrFix4kD8000,
    WHvX64RegisterMsrMtrrFix4kE0000,
    WHvX64RegisterMsrMtrrFix4kE8000,
    WHvX64RegisterMsrMtrrFix4kF0000,
    WHvX64RegisterMsrMtrrFix4kF8000,
    WHvX64RegisterFpMmx0,
    WHvX64RegisterFpMmx1,
    WHvX64RegisterFpMmx2,
    WHvX64RegisterFpMmx3,
    WHvX64RegisterFpMmx4,
    WHvX64RegisterFpMmx5,
    WHvX64RegisterFpMmx6,
    WHvX64RegisterFpMmx7,
    WHvX64RegisterFpControlStatus,
    WHvX64RegisterXmmControlStatus,
    WHvX64RegisterXmm0,
    WHvX64RegisterXmm1,
    WHvX64RegisterXmm2,
    WHvX64RegisterXmm3,
    WHvX64RegisterXmm4,
    WHvX64RegisterXmm5,
    WHvX64RegisterXmm6,
    WHvX64RegisterXmm7,
    WHvX64RegisterXmm8,
    WHvX64RegisterXmm9,
    WHvX64RegisterXmm10,
    WHvX64RegisterXmm11,
    WHvX64RegisterXmm12,
    WHvX64RegisterXmm13,
    WHvX64RegisterXmm14,
    WHvX64RegisterXmm15,
    WHvX64RegisterTsc,
    WHvRegisterPendingInterruption,
    WHvRegisterInterruptState,
    WHvRegisterPendingEvent,
    WHvX64RegisterDeliverabilityNotifications,
    WHvRegisterInternalActivityState,
];

/// A `WHV_REGISTER_VALUE` vector with the 16-byte alignment WHP needs.
struct AlignedVec(Vec<Aligned<[WHV_REGISTER_VALUE; 1]>>);

impl AlignedVec {
    fn from(v: Vec<WHV_REGISTER_VALUE>) -> Self {
        AlignedVec(v.into_iter().map(|x| Aligned([x])).collect())
    }

    fn as_slice(&self) -> &[WHV_REGISTER_VALUE] {
        // SAFETY: Aligned<[T; 1]> is repr(C) with one T at offset 0 and a
        // size that is a multiple of 16 = size_of::<T>().
        unsafe { std::slice::from_raw_parts(self.0.as_ptr().cast(), self.0.len()) }
    }
}

/// CPUID leaves that exit so that each processor sees its own topology
/// (and leaf 6, to describe the timer of the local APIC).
const CPUID_EXIT_LEAVES: [u32; 10] = [
    1,
    4,
    6,
    0xB,
    0x1F,
    0x8000_0001,
    0x8000_0008,
    0x8000_001D,
    0x8000_001E,
    0x8000_0026,
];

impl WhpVcpu {
    /// Creates the partition and `count` virtual processors (one without
    /// the hypervisor's local APIC, which multiprocessing needs).
    pub fn create(mem: Arc<GuestMemory>, count: u32) -> Result<Vec<Self>> {
        probe().map_err(VmmError::HwUnavailable)?;
        let api = api().map_err(VmmError::HwUnavailable)?;
        if PARTITION_LIVE.swap(true, Ordering::SeqCst) {
            return Err(VmmError::HwUnavailable(
                "another WHP virtual machine is already running in this process (one per process)"
                    .into(),
            ));
        }
        let r = Self::create_partition(api, mem, count);
        if r.is_err() {
            PARTITION_LIVE.store(false, Ordering::SeqCst);
        }
        r
    }

    fn create_partition(api: &'static Api, mem: Arc<GuestMemory>, count: u32) -> Result<Vec<Self>> {
        let apic = local_apic_available(api) && std::env::var("CARDBOX_APIC").as_deref() != Ok("0");
        log::debug!("WHP local APIC emulation: {apic}");
        let mut count = if apic { count.clamp(1, 64) } else { 1 };
        let mut part = PartitionHandle::default();
        let cpuid_exits;
        unsafe {
            check("WHvCreatePartition", (api.CreatePartition)(&mut part))?;
            let cleanup = |e| {
                let _ = (api.DeletePartition)(part);
                e
            };
            // CPUID exits give each processor its APIC ID and topology.
            // MSR exits come for the ones the hypervisor does not know.
            let extended_exits = |bits: u64| {
                let exits = WHV_EXTENDED_VM_EXITS { AsUINT64: bits };
                (api.SetPartitionProperty)(
                    part,
                    WHvPartitionPropertyCodeExtendedVmExits,
                    &exits as *const _ as *const c_void,
                    8,
                )
                .is_ok()
            };
            const CPUID_EXIT: u64 = 1;
            const MSR_EXIT: u64 = 1 << 1;
            cpuid_exits = (extended_exits(CPUID_EXIT | MSR_EXIT) || extended_exits(CPUID_EXIT))
                && (api.SetPartitionProperty)(
                    part,
                    WHvPartitionPropertyCodeCpuidExitList,
                    CPUID_EXIT_LEAVES.as_ptr() as *const c_void,
                    std::mem::size_of_val(&CPUID_EXIT_LEAVES) as u32,
                )
                .is_ok();
            if !cpuid_exits && count > 1 {
                log::warn!("WHP CPUID exits unavailable: running 1 vCPU instead of {count}");
                count = 1;
            }
            check(
                "WHvSetPartitionProperty",
                (api.SetPartitionProperty)(
                    part,
                    WHvPartitionPropertyCodeProcessorCount,
                    &count as *const u32 as *const c_void,
                    4,
                ),
            )
            .map_err(cleanup)?;
            if apic {
                let mode = WHvX64LocalApicEmulationModeXApic;
                check(
                    "WHvSetPartitionProperty(LocalApicEmulationMode)",
                    (api.SetPartitionProperty)(
                        part,
                        WHvPartitionPropertyCodeLocalApicEmulationMode,
                        &mode as *const _ as *const c_void,
                        4,
                    ),
                )
                .map_err(cleanup)?;
            }
            if !cpuid_exits {
                let cpuid = cpuid_overrides(apic);
                check(
                    "WHvSetPartitionProperty(CpuidResultList)",
                    (api.SetPartitionProperty)(
                        part,
                        WHvPartitionPropertyCodeCpuidResultList,
                        cpuid.as_ptr() as *const c_void,
                        std::mem::size_of_val(&cpuid) as u32,
                    ),
                )
                .map_err(cleanup)?;
            }
            check("WHvSetupPartition", (api.SetupPartition)(part)).map_err(cleanup)?;
            for r in mem.regions() {
                if let Some(gpa) = r.gpa() {
                    map_region(api, part, r, gpa).map_err(cleanup)?;
                }
            }
        }
        let shared = Arc::new(Shared {
            alive: Mutex::new(true),
            partition: part,
            live_vps: AtomicUsize::new(0),
            mapped: Mutex::new(mem.regions().iter().map(|r| r.gpa()).collect()),
            mem_generation: AtomicU64::new(mem.generation()),
        });
        let mut vcpus = Vec::new();
        for vp in 0..count {
            let hr = unsafe { (api.CreateVirtualProcessor)(part, vp, 0) };
            if let Err(e) = check("WHvCreateVirtualProcessor", hr) {
                if vcpus.is_empty() {
                    unsafe {
                        let _ = (api.DeletePartition)(part);
                    }
                }
                return Err(e); // dropping `vcpus` deletes the partition
            }
            shared.live_vps.fetch_add(1, Ordering::SeqCst);
            let mut emulator: Emulator = std::ptr::null_mut();
            let hr = unsafe { (api.EmulatorCreate)(&CALLBACKS, &mut emulator) };
            // Built before checking `hr` so that Drop releases the VP.
            vcpus.push(WhpVcpu {
                api,
                shared: shared.clone(),
                vp,
                count,
                cpuid_exits,
                emulator,
                stats: Stats::default(),
                apic,
                pic_window: false,
                held_ext_int: None,
                event_pending: false,
                traced: std::time::Instant::now(),
                mem: mem.clone(),
            });
            check("WHvEmulatorCreateEmulator", hr)?;
        }
        Ok(vcpus)
    }

    /// The registers of [`STATE_REGISTERS`] this hypervisor can read.
    fn state_registers(&self) -> Vec<WHV_REGISTER_NAME> {
        static SUPPORTED: OnceLock<Vec<WHV_REGISTER_NAME>> = OnceLock::new();
        SUPPORTED
            .get_or_init(|| {
                STATE_REGISTERS
                    .iter()
                    .copied()
                    .filter(|n| {
                        let mut v = Aligned([WHV_REGISTER_VALUE::default()]);
                        let hr = unsafe {
                            (self.api.GetVirtualProcessorRegisters)(
                                self.part(),
                                self.vp,
                                n,
                                1,
                                v.0.as_mut_ptr(),
                            )
                        };
                        if hr.is_err() {
                            log::debug!("WHP: register {:#x} not available for saved states", n.0);
                        }
                        hr.is_ok()
                    })
                    .collect()
            })
            .clone()
    }

    /// Answers a CPUID exit: the hypervisor's result with the leaf-1
    /// masks of [`cpuid_overrides`] and this processor's topology.
    fn handle_cpuid(&mut self, ctx: &WHV_RUN_VP_EXIT_CONTEXT) -> Result<()> {
        let c = unsafe { ctx.Anonymous.CpuidAccess };
        let leaf = c.Rax as u32;
        let mut r = [
            c.DefaultResultRax as u32,
            c.DefaultResultRbx as u32,
            c.DefaultResultRcx as u32,
            c.DefaultResultRdx as u32,
        ];
        if leaf == 1 {
            r[2] &= !(1 << 3 | 1 << 21 | 1 << 24);
            if !self.apic {
                r[3] &= !(1 << 9);
            }
        }
        if leaf == 6 && self.apic {
            // ARAT: the timer of the emulated APIC never stops. Windows 11
            // needs this or an HPET for its clock.
            r[0] |= 1 << 2;
        }
        let amd = crate::cpu::host_is_amd();
        let host = r;
        let r = crate::cpu::cpuid_topology(leaf, c.Rcx as u32, self.vp, self.count, amd, r);
        log::trace!("CPUID {leaf:#x}/{:#x}: {host:x?} -> {r:x?}", c.Rcx as u32);
        let len = (ctx.VpContext._bitfield & 0xF) as u64;
        self.set_regs(
            [
                WHvX64RegisterRax,
                WHvX64RegisterRbx,
                WHvX64RegisterRcx,
                WHvX64RegisterRdx,
                WHvX64RegisterRip,
            ],
            [
                reg64(r[0] as u64),
                reg64(r[1] as u64),
                reg64(r[2] as u64),
                reg64(r[3] as u64),
                reg64(ctx.VpContext.Rip + if len == 0 { 2 } else { len }),
            ],
        )
    }

    /// Answers an access to an MSR the hypervisor does not know: a
    /// general protection fault unless the processor should have it.
    fn handle_msr(&mut self, ctx: &WHV_RUN_VP_EXIT_CONTEXT) -> Result<()> {
        let m = unsafe { ctx.Anonymous.MsrAccess };
        let write = unsafe { m.AccessInfo.AsUINT32 } & 1 != 0;
        let next_rip = ctx.VpContext.Rip + 2; // RDMSR and WRMSR
        match crate::cpu::extra_msr(m.MsrNumber) {
            Some(_) if write => self.set_regs([WHvX64RegisterRip], [reg64(next_rip)]),
            Some(v) => self.set_regs(
                [WHvX64RegisterRip, WHvX64RegisterRax, WHvX64RegisterRdx],
                [reg64(next_rip), reg64(v & 0xFFFF_FFFF), reg64(v >> 32)],
            ),
            None => {
                log::debug!(
                    "unknown MSR {:#x} {} at rip {:#x}",
                    m.MsrNumber,
                    if write { "written" } else { "read" },
                    ctx.VpContext.Rip
                );
                const DELIVER_ERROR_CODE: u64 = 1 << 4;
                const GENERAL_PROTECTION: u64 = 13 << 16;
                let event = 1
                    | (WHvX64PendingException.0 as u64) << 1
                    | DELIVER_ERROR_CODE
                    | GENERAL_PROTECTION;
                self.set_regs([WHvRegisterPendingInterruption], [reg64(event)])
            }
        }
    }

    /// Reads guest memory through the page tables, as far as it is mapped.
    fn read_virtual(&self, gva: u64, len: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for at in (0..len as u64).map(|i| gva.wrapping_add(i)) {
            let (mut r, mut gpa) = (WHV_TRANSLATE_GVA_RESULT::default(), 0);
            let ok = unsafe {
                (self.api.TranslateGva)(
                    self.part(),
                    self.vp,
                    at,
                    WHvTranslateGvaFlagValidateRead,
                    &mut r,
                    &mut gpa,
                )
            }
            .is_ok()
                && r.ResultCode == WHvTranslateGvaResultSuccess;
            if !ok {
                break;
            }
            let mut b = [0];
            self.mem.read(gpa, &mut b);
            out.push(b[0]);
        }
        out
    }

    /// Logs where the processor is, at most every two seconds: to find
    /// out what a guest that seems stuck is doing.
    fn trace_state(&mut self) -> Result<()> {
        if self.traced.elapsed() < std::time::Duration::from_secs(2) {
            return Ok(());
        }
        self.traced = std::time::Instant::now();
        let r = self.registers()?;
        let v = self.get_regs([
            WHvX64RegisterCr0,
            WHvX64RegisterCr2,
            WHvX64RegisterCr3,
            WHvX64RegisterCr4,
            WHvX64RegisterCr8,
        ])?;
        let v = v.map(|v| unsafe { v.Reg64 });
        let code = self.read_virtual(r.rip.wrapping_sub(32), 80);
        let stack: Vec<String> = self
            .read_virtual(r.rsp, 0x1000)
            .chunks_exact(8)
            .enumerate()
            .map(|(i, c)| (8 * i, u64::from_le_bytes(c.try_into().unwrap())))
            .filter(|(_, v)| *v != 0)
            .map(|(at, v)| format!("{at:x}:{v:x}"))
            .collect();
        log::trace!(
            "vCPU {}: {:?}\n{r}\nCR0/2/3/4/8 {v:x?}\ncode from RIP-32 {code:02x?}\nstack {}",
            self.vp,
            self.stats,
            stack.join(" ")
        );
        Ok(())
    }

    fn part(&self) -> PartitionHandle {
        self.shared.partition
    }

    /// Follows movable regions (PCI BARs) the guest has moved; the
    /// mappings belong to the partition, shared by all processors.
    fn sync_memory(&mut self) -> Result<()> {
        let generation = self.mem.generation();
        if generation == self.shared.mem_generation.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut mapped = self.shared.mapped.lock().unwrap();
        for (i, r) in self.mem.regions().iter().enumerate() {
            let now = r.gpa();
            if now == mapped[i] {
                continue;
            }
            if let Some(old) = mapped[i].take() {
                check("WHvUnmapGpaRange", unsafe {
                    (self.api.UnmapGpaRange)(self.part(), old, r.size)
                })?;
            }
            if let Some(gpa) = now {
                map_region(self.api, self.part(), r, gpa)?;
                mapped[i] = Some(gpa);
            }
        }
        self.shared
            .mem_generation
            .store(generation, Ordering::Release);
        Ok(())
    }

    fn get_regs<const N: usize>(
        &self,
        names: [WHV_REGISTER_NAME; N],
    ) -> Result<[WHV_REGISTER_VALUE; N]> {
        let mut vals = Aligned([WHV_REGISTER_VALUE::default(); N]);
        check("WHvGetVirtualProcessorRegisters", unsafe {
            (self.api.GetVirtualProcessorRegisters)(
                self.part(),
                self.vp,
                names.as_ptr(),
                N as u32,
                vals.0.as_mut_ptr(),
            )
        })?;
        Ok(vals.0)
    }

    fn set_regs<const N: usize>(
        &self,
        names: [WHV_REGISTER_NAME; N],
        vals: [WHV_REGISTER_VALUE; N],
    ) -> Result<()> {
        let vals = Aligned(vals);
        check("WHvSetVirtualProcessorRegisters", unsafe {
            (self.api.SetVirtualProcessorRegisters)(
                self.part(),
                self.vp,
                names.as_ptr(),
                N as u32,
                vals.0.as_ptr(),
            )
        })
    }

    /// Delivers a pending PIC interrupt, or asks for an interrupt-window
    /// exit if the guest cannot take it right now.
    fn inject_interrupt(&mut self, io: &mut dyn IoHandler) -> Result<()> {
        if self.apic {
            // Enter whenever there is injection work, a held vector to place, or
            // an outstanding event to police — the last keeps the fast path free
            // of register reads when nothing is in flight.
            if io.interrupt_pending() || self.held_ext_int.is_some() || self.event_pending {
                return self.inject_ext_int(io);
            }
            return Ok(());
        }
        if !io.interrupt_pending() {
            return Ok(());
        }
        let [rflags, state, pending] = self.get_regs([
            WHvX64RegisterRflags,
            WHvRegisterInterruptState,
            WHvRegisterPendingInterruption,
        ])?;
        let (rflags, state, pending) = unsafe { (rflags.Reg64, state.Reg64, pending.Reg64) };
        if pending & PENDING_INT_VALID != 0 {
            return Ok(()); // previous injection not delivered yet
        }
        if rflags & RFLAGS_IF != 0 && state & 1 == 0 {
            if let Some(vector) = io.acknowledge_interrupt() {
                // InterruptionPending=1, type 0 (external), vector in bits 16-31.
                self.stats.injected += 1;
                let value = PENDING_INT_VALID | (vector as u64) << 16;
                self.set_regs(
                    [
                        WHvRegisterPendingInterruption,
                        WHvX64RegisterDeliverabilityNotifications,
                    ],
                    [reg64(value), reg64(0)],
                )?;
            }
        } else {
            // InterruptNotification (bit 1): exit as soon as IF=1 and no shadow.
            self.set_regs([WHvX64RegisterDeliverabilityNotifications], [reg64(1 << 1)])?;
        }
        Ok(())
    }

    /// With the hypervisor's local APIC the legacy PIC output is delivered as an
    /// ExtINT pending event, injected after an interrupt-window exit has
    /// confirmed the guest can take it (the hypervisor checks IF, the interrupt
    /// shadow and TPR); the vCPU is also woken from HLT here. WHP injects the
    /// event on the next VP entry and rejects the run with
    /// `WHvRunVpExitReasonInvalidVpRegisterValue` if that entry cannot take it.
    /// That happens because the kicker can cancel the run that would have
    /// delivered the event, after which the guest may clear IF (for instance to
    /// reprogram the PIC during early boot). So interruptibility (IF set, no
    /// shadow) is read live every iteration, never trusted from the possibly
    /// stale window exit: a fresh injection happens only when the guest can take
    /// it right now, and a queued event that has become undeliverable is
    /// withdrawn and its vector held until a window reopens — the interrupt is
    /// then never lost and the VP never runs with an event it cannot take.
    fn inject_ext_int(&mut self, io: &mut dyn IoHandler) -> Result<()> {
        let reg128 = |low: u64| WHV_REGISTER_VALUE {
            Reg128: WHV_UINT128 {
                Anonymous: WHV_UINT128_0 { Low64: low, High64: 0 },
            },
        };
        let [pending, state, rflags] = self.get_regs([
            WHvRegisterPendingEvent,
            WHvRegisterInterruptState,
            WHvX64RegisterRflags,
        ])?;
        let (pending, state, rflags) = unsafe { (pending.Reg64, state.Reg64, rflags.Reg64) };
        // The guest can take an ExtINT right now only with EFLAGS.IF set and no
        // interrupt shadow. This is read live every time: an interrupt-window
        // exit sets `pic_window`, but by the time we act on it the guest may
        // have run and cleared IF, leaving the window stale.
        let deliverable = rflags & RFLAGS_IF != 0 && state & 1 == 0;

        if pending & 1 != 0 {
            // An event injected earlier is still queued at the *start* of an
            // iteration, so the run that should have delivered it was canceled
            // by the kicker before delivery. If the guest can still take it, let
            // the next entry deliver it; otherwise withdraw it and hold the
            // vector — running with an event the guest cannot take is what WHP
            // rejects with WHvRunVpExitReasonInvalidVpRegisterValue.
            if deliverable {
                return Ok(());
            }
            self.held_ext_int = Some(((pending >> 8) & 0xFF) as u8);
            self.event_pending = false;
            return self.set_regs(
                [
                    WHvRegisterPendingEvent,
                    WHvX64RegisterDeliverabilityNotifications,
                ],
                [reg128(0), reg64(1 << 1)],
            );
        }
        // Any event we injected has been delivered (the queue is empty).
        self.event_pending = false;
        if !io.interrupt_pending() && self.held_ext_int.is_none() {
            return Ok(());
        }

        // We have a vector to deliver. Inject only when an interrupt-window exit
        // has fired (`pic_window`) *and* the guest is interruptible at this very
        // moment: injecting into a stale window (IF cleared since the exit) is
        // exactly the case WHP rejects. Otherwise (re-)arm the window and wait.
        if !std::mem::take(&mut self.pic_window) || !deliverable {
            return self.set_regs([WHvX64RegisterDeliverabilityNotifications], [reg64(1 << 1)]);
        }
        let Some(vector) = self.held_ext_int.take().or_else(|| io.acknowledge_interrupt()) else {
            return Ok(());
        };
        self.stats.injected += 1;
        self.event_pending = true;
        // EventPending (bit 0), EventType ExtInt (bits 1-3), vector (bits 8-15).
        let event = 1 | (WHvX64PendingEventExtInt.0 as u64) << 1 | (vector as u64) << 8;
        let [activity] = self.get_regs([WHvRegisterInternalActivityState])?;
        let activity = unsafe { activity.Reg64 } & !(1 << 1); // HaltSuspend
        self.set_regs(
            [
                WHvRegisterPendingEvent,
                WHvX64RegisterDeliverabilityNotifications,
                WHvRegisterInternalActivityState,
            ],
            [reg128(event), reg64(0), reg64(activity)],
        )
    }

    fn handle_io(&mut self, ctx: &WHV_RUN_VP_EXIT_CONTEXT, io: &mut dyn IoHandler) -> Result<()> {
        let acc = unsafe { ctx.Anonymous.IoPortAccess };
        let info = unsafe { acc.AccessInfo.AsUINT32 };
        if info & (1 << 4) != 0 {
            if self.fast_string_io(ctx, io)? {
                return Ok(());
            }
            self.stats.string_emulated += 1;
            return self.emulate(ctx, io, true);
        }
        let is_write = info & 1 != 0;
        let size = ((info >> 1) & 7) as u8;
        let port = acc.PortNumber;
        let next_rip = ctx.VpContext.Rip + (ctx.VpContext._bitfield & 0x0F) as u64;
        let mask = crate::devices::size_mask(size) as u64;
        if is_write {
            io.io_out(port, size, (acc.Rax & mask) as u32);
            self.set_regs([WHvX64RegisterRip], [reg64(next_rip)])
        } else {
            let v = io.io_in(port, size) as u64 & mask;
            let rax = (acc.Rax & !mask) | v;
            self.set_regs(
                [WHvX64RegisterRip, WHvX64RegisterRax],
                [reg64(next_rip), reg64(rax)],
            )
        }
    }

    /// INS/OUTS (usually with REP) done in bulk: one exit moves up to
    /// `STRING_IO_CHUNK` bytes instead of one element, which is what makes
    /// PIO disk and CD-ROM transfers usable. Returns false for the rare
    /// forms left to the instruction emulator (DF=1, segment overrides,
    /// elements crossing a page, non-RAM targets).
    fn fast_string_io(
        &mut self,
        ctx: &WHV_RUN_VP_EXIT_CONTEXT,
        io: &mut dyn IoHandler,
    ) -> Result<bool> {
        const STRING_IO_CHUNK: u64 = 64 * 1024;
        let acc = unsafe { ctx.Anonymous.IoPortAccess };
        let info = unsafe { acc.AccessInfo.AsUINT32 };
        let is_out = info & 1 != 0;
        let size = ((info >> 1) & 7) as u64;
        let rep = info & (1 << 5) != 0;
        if !matches!(size, 1 | 2 | 4) || ctx.VpContext.Rflags & (1 << 10) != 0 {
            return Ok(false);
        }
        let attrs = unsafe { ctx.VpContext.Cs.Anonymous.Attributes };
        let long = attrs & (1 << 13) != 0;
        let mut addr32 = !long && attrs & (1 << 14) != 0;
        let mut addr64 = long;
        for &b in &acc.InstructionBytes[..(acc.InstructionByteCount as usize).min(16)] {
            match b {
                0x67 => {
                    if long {
                        addr64 = false;
                        addr32 = true;
                    } else {
                        addr32 = !addr32;
                    }
                }
                0x66 | 0xF2 | 0xF3 | 0x3E => {}
                0x40..=0x4F if long => {}
                0x26 | 0x2E | 0x36 | 0x64 | 0x65 => return Ok(false),
                _ => break,
            }
        }
        let mask: u64 = if addr64 {
            u64::MAX
        } else if addr32 {
            0xFFFF_FFFF
        } else {
            0xFFFF
        };
        let next_rip = ctx.VpContext.Rip + (ctx.VpContext._bitfield & 0x0F) as u64;
        let total = if rep { acc.Rcx & mask } else { 1 };
        if total == 0 {
            self.set_regs([WHvX64RegisterRip], [reg64(next_rip)])?;
            return Ok(true);
        }
        let (seg, reg) = if is_out {
            (acc.Ds, acc.Rsi)
        } else {
            (acc.Es, acc.Rdi)
        };
        let base = if long { 0 } else { seg.Base };
        let flags = WHV_TRANSLATE_GVA_FLAGS(
            WHvTranslateGvaFlagPrivilegeExempt.0
                | if is_out {
                    WHvTranslateGvaFlagValidateRead.0
                } else {
                    WHvTranslateGvaFlagValidateWrite.0
                },
        );
        let port = acc.PortNumber;
        let budget = total.min(STRING_IO_CHUNK / size);
        let mut offset = reg & mask;
        let mut done = 0u64;
        let mut buf = Vec::new();
        while done < budget {
            let mut linear = base.wrapping_add(offset);
            if !long {
                linear &= 0xFFFF_FFFF;
            }
            let in_page = (4096 - (linear & 0xFFF)) / size;
            let n = (budget - done).min(in_page);
            // Stop at an element crossing a page or at the end of a 16/32-bit
            // segment offset range; the emulator handles those.
            if n == 0 || (mask != u64::MAX && offset + n * size - 1 > mask) {
                break;
            }
            let mut r = WHV_TRANSLATE_GVA_RESULT::default();
            let mut gpa = 0u64;
            let hr = unsafe {
                (self.api.TranslateGva)(self.part(), self.vp, linear, flags, &mut r, &mut gpa)
            };
            let bytes = (n * size) as usize;
            if hr.is_err()
                || r.ResultCode != WHvTranslateGvaResultSuccess
                || !self.mem.is_mapped(gpa, bytes)
            {
                break;
            }
            buf.resize(bytes, 0);
            if is_out {
                self.mem.read(gpa, &mut buf);
                io.io_out_bulk(port, size as u8, &buf);
            } else {
                io.io_in_bulk(port, size as u8, &mut buf);
                self.mem.write(gpa, &buf);
            }
            done += n;
            offset = (offset + n * size) & mask;
        }
        if done == 0 {
            return Ok(false);
        }
        let new_reg = (reg & !mask) | offset;
        let remaining = total - done;
        let rip = if remaining == 0 {
            next_rip
        } else {
            ctx.VpContext.Rip
        };
        let rcx = if rep {
            (acc.Rcx & !mask) | remaining
        } else {
            acc.Rcx
        };
        self.stats.string_fast += 1;
        self.stats.string_fast_elements += done;
        let index = if is_out {
            WHvX64RegisterRsi
        } else {
            WHvX64RegisterRdi
        };
        self.set_regs(
            [index, WHvX64RegisterRcx, WHvX64RegisterRip],
            [reg64(new_reg), reg64(rcx), reg64(rip)],
        )?;
        Ok(true)
    }

    /// Runs the WHP instruction emulator for a string I/O or MMIO exit.
    fn emulate(
        &mut self,
        ctx: &WHV_RUN_VP_EXIT_CONTEXT,
        io: &mut dyn IoHandler,
        is_io: bool,
    ) -> Result<()> {
        let mut status = WHV_EMULATOR_STATUS::default();
        let api = self.api;
        let emulator = self.emulator;
        let mut ectx = EmuContext { vcpu: self, io };
        let cptr = &mut ectx as *mut EmuContext as *const c_void;
        let hr = unsafe {
            if is_io {
                (api.EmulatorTryIo)(
                    emulator,
                    cptr,
                    &ctx.VpContext,
                    &ctx.Anonymous.IoPortAccess,
                    &mut status,
                )
            } else {
                (api.EmulatorTryMmio)(
                    emulator,
                    cptr,
                    &ctx.VpContext,
                    &ctx.Anonymous.MemoryAccess,
                    &mut status,
                )
            }
        };
        check("instruction emulation", hr)?;
        let st = unsafe { status.AsUINT32 };
        if st & 1 == 0 {
            let what = if is_io {
                "string I/O".to_string()
            } else {
                let m = unsafe { ctx.Anonymous.MemoryAccess };
                format!(
                    "memory access at {:#x} (gva {:#x}, info {:#x}, bytes {:02x?})",
                    m.Gpa,
                    m.Gva,
                    unsafe { m.AccessInfo.AsUINT32 },
                    &m.InstructionBytes[..m.InstructionByteCount as usize]
                )
            };
            return Err(VmmError::Backend(format!(
                "cannot emulate {what} at rip {:#x} (status {st:#x})",
                ctx.VpContext.Rip
            )));
        }
        Ok(())
    }
}

impl Vcpu for WhpVcpu {
    fn backend_name(&self) -> &'static str {
        "whp"
    }

    fn set_boot_state(&mut self, s: &BootState) -> Result<()> {
        let names = [
            WHvX64RegisterCs,
            WHvX64RegisterDs,
            WHvX64RegisterEs,
            WHvX64RegisterSs,
            WHvX64RegisterFs,
            WHvX64RegisterGs,
            WHvX64RegisterRip,
            WHvX64RegisterRsp,
            WHvX64RegisterRdx,
            WHvX64RegisterRflags,
        ];
        let seg = |sel: u16| segment(sel, (sel as u64) << 4, false);
        let vals = [
            segment(s.cs, s.cs_base as u64, true),
            seg(s.ds),
            seg(s.es),
            seg(s.ss),
            seg(0),
            seg(0),
            reg64(s.ip as u64),
            reg64(s.sp as u64),
            reg64(s.dx as u64),
            reg64(0x2),
        ];
        self.set_regs(names, vals)
    }

    fn run(&mut self, io: &mut dyn IoHandler) -> Result<CpuExit> {
        loop {
            if io.should_stop() {
                return Ok(CpuExit::StopRequested);
            }
            self.sync_memory()?;
            self.inject_interrupt(io)?;
            let mut exit = Aligned(WHV_RUN_VP_EXIT_CONTEXT::default());
            let ctx = &mut exit.0;
            check("WHvRunVirtualProcessor", unsafe {
                (self.api.RunVirtualProcessor)(
                    self.part(),
                    self.vp,
                    ctx as *mut _ as *mut c_void,
                    std::mem::size_of::<WHV_RUN_VP_EXIT_CONTEXT>() as u32,
                )
            })?;
            self.stats.exits += 1;
            match ctx.ExitReason {
                WHvRunVpExitReasonX64IoPortAccess => {
                    self.stats.io += 1;
                    self.handle_io(ctx, io)?
                }
                WHvRunVpExitReasonMemoryAccess => {
                    self.stats.mmio += 1;
                    self.emulate(ctx, io, false)?
                }
                WHvRunVpExitReasonX64Halt => {
                    self.stats.halt += 1;
                    if ctx.VpContext.Rflags & RFLAGS_IF == 0 {
                        return Ok(CpuExit::Halted);
                    }
                    io.wait_for_interrupt();
                }
                WHvRunVpExitReasonX64ApicEoi => {
                    self.stats.apic_eoi += 1;
                    io.apic_eoi(unsafe { ctx.Anonymous.ApicEoi.InterruptVector } as u8);
                }
                WHvRunVpExitReasonX64InterruptWindow => {
                    self.stats.interrupt_window += 1;
                    self.pic_window = true;
                }
                WHvRunVpExitReasonX64Cpuid if self.cpuid_exits => self.handle_cpuid(ctx)?,
                WHvRunVpExitReasonX64MsrAccess => self.handle_msr(ctx)?,
                WHvRunVpExitReasonCanceled => {
                    self.stats.canceled += 1;
                    if log::log_enabled!(log::Level::Trace) {
                        self.trace_state()?;
                    }
                }
                WHvRunVpExitReasonUnrecoverableException => return Ok(CpuExit::Shutdown),
                other => {
                    return Err(VmmError::Backend(format!(
                        "unhandled exit reason {:#x} at rip {:#x}",
                        other.0, ctx.VpContext.Rip
                    )));
                }
            }
        }
    }

    fn registers(&mut self) -> Result<Registers> {
        let v = self.get_regs([
            WHvX64RegisterRax,
            WHvX64RegisterRbx,
            WHvX64RegisterRcx,
            WHvX64RegisterRdx,
            WHvX64RegisterRsi,
            WHvX64RegisterRdi,
            WHvX64RegisterRsp,
            WHvX64RegisterRbp,
            WHvX64RegisterRip,
            WHvX64RegisterRflags,
            WHvX64RegisterCs,
            WHvX64RegisterDs,
            WHvX64RegisterEs,
            WHvX64RegisterSs,
        ])?;
        unsafe {
            Ok(Registers {
                rax: v[0].Reg64,
                rbx: v[1].Reg64,
                rcx: v[2].Reg64,
                rdx: v[3].Reg64,
                rsi: v[4].Reg64,
                rdi: v[5].Reg64,
                rsp: v[6].Reg64,
                rbp: v[7].Reg64,
                rip: v[8].Reg64,
                rflags: v[9].Reg64,
                cs: v[10].Segment.Selector,
                ds: v[11].Segment.Selector,
                es: v[12].Segment.Selector,
                ss: v[13].Segment.Selector,
            })
        }
    }

    /// The time of the whole partition, so the counters of its processors
    /// stay aligned: once for all of them.
    fn pause_clock(&mut self) {
        if let (0, Some(f)) = (self.vp, self.api.SuspendPartitionTime) {
            if let Err(e) = check("WHvSuspendPartitionTime", unsafe { f(self.part()) }) {
                log::debug!("{e}");
            }
        }
    }

    fn resume_clock(&mut self) {
        if let (0, Some(f)) = (self.vp, self.api.ResumePartitionTime) {
            if let Err(e) = check("WHvResumePartitionTime", unsafe { f(self.part()) }) {
                log::debug!("{e}");
            }
        }
    }

    fn save_state(&mut self) -> Result<Vec<u8>> {
        let names = self.state_registers();
        let mut vals = vec![WHV_REGISTER_VALUE::default(); names.len()];
        check("WHvGetVirtualProcessorRegisters", unsafe {
            (self.api.GetVirtualProcessorRegisters)(
                self.part(),
                self.vp,
                names.as_ptr(),
                names.len() as u32,
                vals.as_mut_ptr(),
            )
        })?;
        let mut w = crate::state::StateWriter::new();
        let regs: Vec<(i32, [u8; 16])> = names
            .iter()
            .zip(&vals)
            .map(|(n, v)| {
                (n.0, unsafe {
                    std::mem::transmute::<WHV_REGISTER_VALUE, [u8; 16]>(*v)
                })
            })
            .collect();
        w.put(&regs);
        let blob = |f: Option<GetStateFn>, what: &str| -> Result<Vec<u8>> {
            let Some(f) = f else {
                return Ok(Vec::new());
            };
            let mut buf = vec![0u8; 64 * 1024];
            let mut written = 0u32;
            check(what, unsafe {
                f(
                    self.part(),
                    self.vp,
                    buf.as_mut_ptr().cast(),
                    buf.len() as u32,
                    &mut written,
                )
            })?;
            buf.truncate(written as usize);
            Ok(buf)
        };
        let lapic = if self.apic {
            blob(
                self.api.GetLapicState,
                "WHvGetVirtualProcessorInterruptControllerState2",
            )?
        } else {
            Vec::new()
        };
        if self.apic && lapic.is_empty() {
            return Err(VmmError::State(
                "this Windows version cannot save the local APIC state".into(),
            ));
        }
        w.put(&lapic);
        w.put(&blob(
            self.api.GetXsaveState,
            "WHvGetVirtualProcessorXsaveState",
        )?);
        w.put(&self.pic_window);
        Ok(w.into_bytes())
    }

    fn load_state(&mut self, data: &[u8]) -> Result<()> {
        let mut r = crate::state::StateReader::new(data);
        let regs: Vec<(i32, [u8; 16])> = r.get()?;
        let names: Vec<WHV_REGISTER_NAME> =
            regs.iter().map(|(n, _)| WHV_REGISTER_NAME(*n)).collect();
        let vals: Vec<WHV_REGISTER_VALUE> = regs
            .iter()
            .map(|(_, b)| unsafe { std::mem::transmute::<[u8; 16], WHV_REGISTER_VALUE>(*b) })
            .collect();
        let vals = AlignedVec::from(vals);
        let set = |names: &[WHV_REGISTER_NAME], vals: &[WHV_REGISTER_VALUE]| unsafe {
            (self.api.SetVirtualProcessorRegisters)(
                self.part(),
                self.vp,
                names.as_ptr(),
                names.len() as u32,
                vals.as_ptr(),
            )
        };
        if set(&names, vals.as_slice()).is_err() {
            // One by one: some registers can be read but not written.
            let mut refused = Vec::new();
            for (i, n) in names.iter().enumerate() {
                if set(std::slice::from_ref(n), &vals.as_slice()[i..i + 1]).is_err() {
                    refused.push(n.0);
                }
            }
            log::debug!("WHP: registers not restored: {refused:x?}");
        }
        let lapic: Vec<u8> = r.get()?;
        if !lapic.is_empty() {
            let f = self.api.SetLapicState.ok_or_else(|| {
                VmmError::State("this Windows version cannot restore the local APIC".into())
            })?;
            check("WHvSetVirtualProcessorInterruptControllerState2", unsafe {
                f(
                    self.part(),
                    self.vp,
                    lapic.as_ptr().cast(),
                    lapic.len() as u32,
                )
            })?;
        }
        let xsave: Vec<u8> = r.get()?;
        if !xsave.is_empty() {
            if let Some(f) = self.api.SetXsaveState {
                check("WHvSetVirtualProcessorXsaveState", unsafe {
                    f(
                        self.part(),
                        self.vp,
                        xsave.as_ptr().cast(),
                        xsave.len() as u32,
                    )
                })?;
            }
        }
        self.pic_window = r.get()?;
        Ok(())
    }

    fn kicker(&self) -> Kicker {
        let shared = self.shared.clone();
        let api = self.api;
        let vp = self.vp;
        Arc::new(move || {
            let alive = shared.alive.lock().unwrap();
            if *alive {
                unsafe {
                    let _ = (api.CancelRunVirtualProcessor)(shared.partition, vp, 0);
                }
            }
        })
    }

    fn apic_sink(&self) -> Option<ApicSink> {
        self.apic.then(|| {
            Arc::new(WhpLapic {
                api: self.api,
                shared: self.shared.clone(),
            }) as ApicSink
        })
    }
}

impl Drop for WhpVcpu {
    fn drop(&mut self) {
        log::debug!("WHP exit statistics: {:?}", self.stats);
        if let Ok(r) = self.get_regs([
            WHvX64RegisterRip,
            WHvX64RegisterRflags,
            WHvRegisterInternalActivityState,
            WHvRegisterPendingEvent,
            WHvX64RegisterCr8,
        ]) {
            let v: Vec<String> = r
                .iter()
                .map(|x| format!("{:#x}", unsafe { x.Reg64 }))
                .collect();
            log::debug!("final vCPU state rip/rflags/activity/event/cr8: {v:?}");
        }
        let mut alive = self.shared.alive.lock().unwrap();
        unsafe {
            if !self.emulator.is_null() {
                let _ = (self.api.EmulatorDestroy)(self.emulator);
            }
            let _ = (self.api.DeleteVirtualProcessor)(self.part(), self.vp);
        }
        if self.shared.live_vps.fetch_sub(1, Ordering::SeqCst) == 1 {
            *alive = false;
            unsafe {
                let _ = (self.api.DeletePartition)(self.part());
            }
            PARTITION_LIVE.store(false, Ordering::SeqCst);
        }
    }
}
